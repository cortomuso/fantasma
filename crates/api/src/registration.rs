use axum::extract::rejection::JsonRejection;
use axum::extract::{Json, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use fantasma_auth::Token;
use fantasma_auth::redirect::{self, ApplicationType};
use fantasma_store::{Client, ClientMetadata};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;

const NO_STORE: HeaderValue = HeaderValue::from_static("no-store");
const MAX_REDIRECT_URIS: usize = 10;
const MAX_NAME_CHARS: usize = 100;
const GRANT_TYPES: &[&str] = &["authorization_code", "refresh_token"];

/// RFC 7591 §2 client metadata. Fields Fantasma does not use are ignored.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RegistrationRequest {
    /// Shown to users on the consent screen.
    #[schema(example = "Fanta App")]
    client_name: Option<String>,
    /// Up to 10 exact URIs. Web apps use https or a loopback IP literal; native apps may also use
    /// a reverse-domain private-use scheme such as `com.example.app:/oauth`.
    redirect_uris: Option<Vec<String>>,
    /// `web` (the default) or `native`.
    application_type: Option<String>,
    /// `none` for public clients; `client_secret_basic` (the default for web apps) or
    /// `client_secret_post` for confidential ones. Native apps are always public.
    token_endpoint_auth_method: Option<String>,
    /// `authorization_code` (required, the default) and optionally `refresh_token`.
    grant_types: Option<Vec<String>>,
    /// Only `code`.
    response_types: Option<Vec<String>>,
    /// On update, must name the client being updated.
    client_id: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RegistrationResponse {
    #[schema(value_type = String, format = "uuid")]
    client_id: Uuid,
    /// Issued once, at registration; only its hash is kept.
    #[serde(skip_serializing_if = "Option::is_none")]
    client_secret: Option<String>,
    client_id_issued_at: i64,
    /// Secrets do not expire.
    #[serde(skip_serializing_if = "Option::is_none")]
    client_secret_expires_at: Option<i64>,
    client_name: String,
    redirect_uris: Vec<String>,
    application_type: String,
    token_endpoint_auth_method: String,
    grant_types: Vec<String>,
    response_types: [&'static str; 1],
    /// RFC 7592: the bearer token that reads, updates and deletes this registration. Issued once.
    #[serde(skip_serializing_if = "Option::is_none")]
    registration_access_token: Option<String>,
    registration_client_uri: String,
}

impl RegistrationResponse {
    fn new(state: &AppState, client: Client) -> Self {
        Self {
            client_id: client.id,
            client_secret: None,
            client_id_issued_at: client.created_at.unix_timestamp(),
            client_secret_expires_at: client.secret_hash.as_ref().map(|_| 0),
            client_name: client.name,
            redirect_uris: client.redirect_uris,
            application_type: client.application_type,
            token_endpoint_auth_method: client.token_endpoint_auth_method,
            grant_types: client.grant_types,
            response_types: ["code"],
            registration_access_token: None,
            registration_client_uri: format!("{}/oauth/register/{}", state.issuer, client.id),
        }
    }
}

/// RFC 7591 §3.2.2 error responses.
#[derive(Debug, Serialize, ToSchema)]
pub struct RegistrationError {
    #[serde(skip)]
    status: StatusCode,
    error: &'static str,
    error_description: &'static str,
}

impl RegistrationError {
    fn metadata(error_description: &'static str) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            error: "invalid_client_metadata",
            error_description,
        }
    }

    fn redirect_uri(error_description: &'static str) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            error: "invalid_redirect_uri",
            error_description,
        }
    }

    /// RFC 7592 §2: an unknown client and a wrong token look the same.
    fn invalid_token() -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            error: "invalid_token",
            error_description: "the registration access token is missing or wrong",
        }
    }

    fn unavailable(error: &impl std::fmt::Display) -> Self {
        tracing::error!(%error, "client registration unavailable");
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            error: "temporarily_unavailable",
            error_description: "try again shortly",
        }
    }
}

impl IntoResponse for RegistrationError {
    fn into_response(self) -> Response {
        let mut response = (
            self.status,
            [(header::CACHE_CONTROL, NO_STORE)],
            axum::Json(&self),
        )
            .into_response();
        if self.status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer error=\"invalid_token\""),
            );
        }
        response
    }
}

/// Applies RFC 7591's defaults and Fantasma's rules, yielding metadata safe to store.
fn validate(request: RegistrationRequest) -> Result<ClientMetadata, RegistrationError> {
    let name = request
        .client_name
        .as_deref()
        .map(str::trim)
        .unwrap_or_default();
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(RegistrationError::metadata(
            "client_name is required: 1 to 100 printable characters",
        ));
    }
    let application_type = match request.application_type.as_deref() {
        None => ApplicationType::Web,
        Some(value) => ApplicationType::parse(value)
            .ok_or_else(|| RegistrationError::metadata("application_type must be web or native"))?,
    };
    let redirect_uris = request.redirect_uris.unwrap_or_default();
    if redirect_uris.is_empty() || redirect_uris.len() > MAX_REDIRECT_URIS {
        return Err(RegistrationError::redirect_uri(
            "register between 1 and 10 redirect_uris",
        ));
    }
    for uri in &redirect_uris {
        redirect::validate(uri, application_type).map_err(RegistrationError::redirect_uri)?;
    }
    let default_method = match application_type {
        ApplicationType::Web => "client_secret_basic",
        ApplicationType::Native => "none",
    };
    let method = request
        .token_endpoint_auth_method
        .unwrap_or_else(|| default_method.to_owned());
    if !matches!(
        method.as_str(),
        "none" | "client_secret_basic" | "client_secret_post"
    ) {
        return Err(RegistrationError::metadata(
            "token_endpoint_auth_method must be none, client_secret_basic or client_secret_post",
        ));
    }
    if application_type == ApplicationType::Native && method != "none" {
        return Err(RegistrationError::metadata(
            "native apps cannot keep a secret: use token_endpoint_auth_method none",
        ));
    }
    let mut grant_types: Vec<String> = Vec::new();
    for grant in request
        .grant_types
        .unwrap_or_else(|| vec!["authorization_code".to_owned()])
    {
        if !GRANT_TYPES.contains(&grant.as_str()) {
            return Err(RegistrationError::metadata(
                "grant_types may contain only authorization_code and refresh_token",
            ));
        }
        if !grant_types.contains(&grant) {
            grant_types.push(grant);
        }
    }
    if !grant_types
        .iter()
        .any(|grant| grant == "authorization_code")
    {
        return Err(RegistrationError::metadata(
            "grant_types must include authorization_code",
        ));
    }
    if request
        .response_types
        .is_some_and(|types| types.iter().any(|kind| kind != "code") || types.is_empty())
    {
        return Err(RegistrationError::metadata(
            "response_types must be [\"code\"]",
        ));
    }
    Ok(ClientMetadata {
        name: name.to_owned(),
        redirect_uris,
        application_type: application_type.as_str().to_owned(),
        token_endpoint_auth_method: method,
        grant_types,
    })
}

fn json_body(
    request: Result<Json<RegistrationRequest>, JsonRejection>,
) -> Result<RegistrationRequest, RegistrationError> {
    request.map(|Json(request)| request).map_err(|_| {
        RegistrationError::metadata("the body must be a JSON object of client metadata")
    })
}

/// Registers an application (RFC 7591). Open to anyone: users still consent to every client.
#[utoipa::path(
    post,
    path = "/oauth/register",
    operation_id = "register_client",
    tag = "oidc",
    request_body = RegistrationRequest,
    responses(
        (status = 201, description = "Registered; the secret and registration access token appear only here", body = RegistrationResponse),
        (status = 400, description = "Invalid metadata or redirect URI", body = RegistrationError)
    )
)]
pub async fn register(
    State(state): State<AppState>,
    request: Result<Json<RegistrationRequest>, JsonRejection>,
) -> Result<Response, RegistrationError> {
    let metadata = validate(json_body(request)?)?;
    let secret = (metadata.token_endpoint_auth_method != "none").then(Token::generate);
    let registration = Token::generate();
    let client = state
        .db
        .register_client(
            &metadata,
            secret.as_ref().map(Token::hash).as_ref(),
            &registration.hash(),
        )
        .await
        .map_err(|error| RegistrationError::unavailable(&error))?;
    let mut response = RegistrationResponse::new(&state, client);
    response.client_secret = secret.map(|secret| secret.encode());
    response.registration_access_token = Some(registration.encode());
    Ok((
        StatusCode::CREATED,
        [(header::CACHE_CONTROL, NO_STORE)],
        Json(response),
    )
        .into_response())
}

/// The client id from the path and the hash of the bearer registration access token.
fn credentials(
    client_id: &str,
    headers: &HeaderMap,
) -> Result<(Uuid, [u8; 32]), RegistrationError> {
    let id = Uuid::parse_str(client_id).map_err(|_| RegistrationError::invalid_token())?;
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .and_then(|(_, token)| Token::parse(token.trim()))
        .ok_or_else(RegistrationError::invalid_token)?;
    Ok((id, token.hash()))
}

/// The metadata of an application, for whoever registered it.
#[utoipa::path(
    get,
    path = "/oauth/register/{client_id}",
    operation_id = "read_client",
    tag = "oidc",
    params(("client_id" = String, Path, format = "uuid")),
    security(("registration_access_token" = [])),
    responses(
        (status = 200, description = "The client's current metadata", body = RegistrationResponse),
        (status = 401, description = "Unknown client or wrong registration access token", body = RegistrationError)
    )
)]
pub async fn read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(client_id): Path<String>,
) -> Result<Response, RegistrationError> {
    let (id, token) = credentials(&client_id, &headers)?;
    let client = state
        .db
        .registered_client(id, &token)
        .await
        .map_err(|error| RegistrationError::unavailable(&error))?
        .ok_or_else(RegistrationError::invalid_token)?;
    Ok((
        [(header::CACHE_CONTROL, NO_STORE)],
        Json(RegistrationResponse::new(&state, client)),
    )
        .into_response())
}

/// Replaces the client's metadata (RFC 7592 §2.2). A public client stays public and a
/// confidential one keeps its secret.
#[utoipa::path(
    put,
    path = "/oauth/register/{client_id}",
    operation_id = "update_client",
    tag = "oidc",
    params(("client_id" = String, Path, format = "uuid")),
    security(("registration_access_token" = [])),
    request_body = RegistrationRequest,
    responses(
        (status = 200, description = "The updated metadata", body = RegistrationResponse),
        (status = 400, description = "Invalid metadata, or a switch between public and confidential", body = RegistrationError),
        (status = 401, description = "Unknown client or wrong registration access token", body = RegistrationError)
    )
)]
pub async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(client_id): Path<String>,
    request: Result<Json<RegistrationRequest>, JsonRejection>,
) -> Result<Response, RegistrationError> {
    let (id, token) = credentials(&client_id, &headers)?;
    let current = state
        .db
        .registered_client(id, &token)
        .await
        .map_err(|error| RegistrationError::unavailable(&error))?
        .ok_or_else(RegistrationError::invalid_token)?;
    let request = json_body(request)?;
    if request
        .client_id
        .as_deref()
        .is_some_and(|named| named != id.to_string())
    {
        return Err(RegistrationError::metadata(
            "client_id in the body names another client",
        ));
    }
    let metadata = validate(request)?;
    if (metadata.token_endpoint_auth_method == "none") != current.secret_hash.is_none() {
        return Err(RegistrationError::metadata(
            "a client cannot switch between public and confidential; register a new one",
        ));
    }
    let client = state
        .db
        .update_client(id, &token, &metadata)
        .await
        .map_err(|error| RegistrationError::unavailable(&error))?
        .ok_or_else(RegistrationError::invalid_token)?;
    Ok((
        [(header::CACHE_CONTROL, NO_STORE)],
        Json(RegistrationResponse::new(&state, client)),
    )
        .into_response())
}

/// Deletes the client and with it every grant, code and refresh token it holds.
#[utoipa::path(
    delete,
    path = "/oauth/register/{client_id}",
    operation_id = "delete_client",
    tag = "oidc",
    params(("client_id" = String, Path, format = "uuid")),
    security(("registration_access_token" = [])),
    responses(
        (status = 204, description = "Deleted"),
        (status = 401, description = "Unknown client or wrong registration access token", body = RegistrationError)
    )
)]
pub async fn delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(client_id): Path<String>,
) -> Result<StatusCode, RegistrationError> {
    let (id, token) = credentials(&client_id, &headers)?;
    let deleted = state
        .db
        .delete_client(id, &token)
        .await
        .map_err(|error| RegistrationError::unavailable(&error))?;
    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(RegistrationError::invalid_token())
    }
}
