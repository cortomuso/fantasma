use std::time::Duration;

use axum::extract::rejection::FormRejection;
use axum::extract::{Form, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use fantasma_auth::{RefreshToken, SigningKey, Token, jwt, pkce};
use fantasma_store::{Client, Redemption, RefreshGrant, RefreshLifetime, Rotation};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::keys::Keyring;
use crate::limits::RetryAfter;
use crate::{AppState, scopes};

pub const ACCESS_TOKEN_TTL: Duration = Duration::from_mins(15);
pub const ID_TOKEN_TTL: Duration = Duration::from_mins(15);
/// A refresh token not rotated for this long lapses; each rotation restarts the clock.
pub const REFRESH_IDLE: Duration = Duration::from_hours(30 * 24);
/// A family lasts this long from sign-in however often it rotates; a season, roughly.
pub const REFRESH_ABSOLUTE: Duration = Duration::from_hours(365 * 24);

const NO_STORE: HeaderValue = HeaderValue::from_static("no-store");

#[derive(Debug, Deserialize, ToSchema)]
pub struct TokenRequest {
    /// `authorization_code`, `refresh_token`, or `client_credentials` for registry writers.
    grant_type: Option<String>,
    code: Option<String>,
    redirect_uri: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
    /// With `refresh_token`: a subset of the original scopes, to narrow this access token. With
    /// `client_credentials`: `registry:write` or nothing.
    scope: Option<String>,
    /// For public clients and `client_secret_post`.
    client_id: Option<String>,
    /// For `client_secret_post`.
    client_secret: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TokenResponse {
    access_token: String,
    token_type: &'static str,
    expires_in: u64,
    scope: String,
    /// With `offline_access`. Single use: each refresh returns its successor.
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id_token: Option<String>,
}

/// RFC 6749 §5.2 error responses.
#[derive(Debug, Serialize, ToSchema)]
pub struct OAuthError {
    #[serde(skip)]
    status: StatusCode,
    error: &'static str,
    error_description: &'static str,
    #[serde(skip)]
    retry_after: Option<RetryAfter>,
}

impl OAuthError {
    fn new(status: StatusCode, error: &'static str, error_description: &'static str) -> Self {
        Self {
            status,
            error,
            error_description,
            retry_after: None,
        }
    }

    fn slow_down(retry_after: RetryAfter) -> Self {
        Self {
            retry_after: Some(retry_after),
            ..Self::new(
                StatusCode::TOO_MANY_REQUESTS,
                "slow_down",
                "this client is making too many requests",
            )
        }
    }

    fn bad_request(error: &'static str, error_description: &'static str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, error, error_description)
    }

    fn invalid_grant() -> Self {
        Self::bad_request(
            "invalid_grant",
            "the grant is invalid, used, expired or not issued to this client",
        )
    }

    fn invalid_client() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "client authentication failed",
        )
    }

    fn not_a_form() -> Self {
        Self::bad_request("invalid_request", "the request must be a form")
    }

    fn unavailable(error: &impl std::fmt::Display) -> Self {
        tracing::error!(%error, "token endpoint unavailable");
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "try again shortly",
        )
    }
}

impl IntoResponse for OAuthError {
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
                HeaderValue::from_static("Basic realm=\"fantasma\""),
            );
        }
        if let Some(retry_after) = self.retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, retry_after.header());
        }
        response
    }
}

/// `client_secret_basic` credentials, form-decoded as RFC 6749 §2.3.1 requires.
fn basic_credentials(headers: &HeaderMap) -> Option<Result<(String, String), OAuthError>> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, encoded) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decode = |part: &str| {
        url::form_urlencoded::parse(part.as_bytes())
            .next()
            .map(|(decoded, _)| decoded.into_owned())
            .unwrap_or_default()
    };
    Some(
        STANDARD
            .decode(encoded.trim())
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|pair| {
                pair.split_once(':')
                    .map(|(id, secret)| (decode(id), decode(secret)))
            })
            .ok_or_else(OAuthError::invalid_client),
    )
}

/// Identifies the caller: public clients by `client_id` alone, confidential ones by their secret.
async fn authenticate_client(
    state: &AppState,
    headers: &HeaderMap,
    form_id: Option<&str>,
    form_secret: Option<&str>,
) -> Result<Client, OAuthError> {
    let (client_id, secret, method) = match basic_credentials(headers) {
        Some(credentials) => {
            if form_secret.is_some() {
                return Err(OAuthError::bad_request(
                    "invalid_request",
                    "use one client authentication method",
                ));
            }
            let (id, secret) = credentials?;
            (Some(id), Some(secret), "client_secret_basic")
        }
        None => (
            form_id.map(str::to_owned),
            form_secret.map(str::to_owned),
            if form_secret.is_some() {
                "client_secret_post"
            } else {
                "none"
            },
        ),
    };
    let client_id = client_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(OAuthError::invalid_client)?;
    let client = state
        .db
        .client(client_id)
        .await
        .map_err(|error| OAuthError::unavailable(&error))?
        .ok_or_else(OAuthError::invalid_client)?;
    // A client authenticates only the way it registered (RFC 7591 §2).
    let authenticated = method == client.token_endpoint_auth_method
        && match (&client.secret_hash, secret) {
            (None, None) => true,
            (Some(expected), Some(secret)) => Token::parse(&secret).is_some_and(|secret| {
                // Both sides are hashes of 256-bit secrets, but compare without an early exit anyway.
                let actual = secret.hash();
                expected.len() == actual.len()
                    && expected
                        .iter()
                        .zip(actual)
                        .fold(0, |diff, (a, b)| diff | (a ^ b))
                        == 0
            }),
            _ => false,
        };
    if !authenticated || form_id.is_some_and(|id| id != client.id.to_string()) {
        return Err(OAuthError::invalid_client());
    }
    state
        .limits
        .check_client(client.id)
        .map_err(OAuthError::slow_down)?;
    Ok(client)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AccessClaims {
    pub iss: String,
    pub sub: String,
    pub aud: String,
    pub client_id: String,
    pub scope: String,
    pub iat: i64,
    pub exp: i64,
    pub jti: String,
    pub auth_time: i64,
}

impl jwt::Claims for AccessClaims {
    const TYP: &'static str = jwt::ACCESS_TOKEN;
}

/// A `client_credentials` token: the client acting for itself, with no user behind it.
#[derive(Debug, Serialize, Deserialize)]
pub struct ClientClaims {
    pub iss: String,
    /// The client.
    pub sub: Uuid,
    pub aud: String,
    pub scope: ClientScope,
    pub iat: i64,
    pub exp: i64,
}

impl jwt::Claims for ClientClaims {
    const TYP: &'static str = jwt::CLIENT_TOKEN;
}

/// What a client token allows. No user can grant it, so it stays out of the consent catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientScope {
    #[serde(rename = "registry:write")]
    RegistryWrite,
}

impl ClientScope {
    const fn name(self) -> &'static str {
        match self {
            Self::RegistryWrite => "registry:write",
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct IdClaims {
    iss: String,
    sub: String,
    aud: String,
    iat: i64,
    exp: i64,
    auth_time: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    nonce: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    email_verified: Option<bool>,
}

impl jwt::Claims for IdClaims {
    const TYP: &'static str = jwt::ID_TOKEN;
}

fn seconds(duration: Duration) -> i64 {
    i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
}

/// Whether a correctly signed token was issued here, for here, and is not yet expired.
fn current(state: &AppState, iss: &str, aud: &str, exp: i64) -> bool {
    *iss == *state.issuer
        && *aud == *state.issuer
        && exp > OffsetDateTime::now_utc().unix_timestamp()
}

/// An access token issued here to act for a user, correctly signed and not yet expired.
pub fn verify_access_token(state: &AppState, token: &str) -> Option<AccessClaims> {
    let keyring = state.keys.current();
    let claims: AccessClaims = jwt::verify(token, |kid| keyring.verifying(kid)).ok()?;
    current(state, &claims.iss, &claims.aud, claims.exp).then_some(claims)
}

/// A client token issued here, correctly signed and not yet expired.
pub fn verify_client_token(state: &AppState, token: &str) -> Option<ClientClaims> {
    let keyring = state.keys.current();
    let claims: ClientClaims = jwt::verify(token, |kid| keyring.verifying(kid)).ok()?;
    current(state, &claims.iss, &claims.aud, claims.exp).then_some(claims)
}

/// The key to sign with, fetched before a code or refresh token is spent: once one is, minting
/// must not fail, or the client loses a grant it can no longer redeem.
fn signing_key(keyring: &Keyring, now: OffsetDateTime) -> Result<&SigningKey, OAuthError> {
    keyring
        .signing(now)
        .ok_or_else(|| OAuthError::unavailable(&"no active signing key"))
}

/// What a token response is minted from, whichever grant produced it.
struct Issue<'a> {
    key: &'a SigningKey,
    now: OffsetDateTime,
    client: &'a Client,
    account_id: Uuid,
    email: &'a str,
    scope: String,
    auth_time: OffsetDateTime,
    nonce: Option<String>,
    refresh_token: Option<RefreshToken>,
}

fn issue(state: &AppState, issue: Issue<'_>) -> Response {
    let key = issue.key;
    let iat = issue.now.unix_timestamp();
    let auth_time = issue.auth_time.unix_timestamp();
    let sub = issue.account_id.to_string();
    let has = |wanted: &str| issue.scope.split(' ').any(|scope| scope == wanted);
    let access_token = jwt::sign(
        key,
        &AccessClaims {
            iss: state.issuer.to_string(),
            sub: sub.clone(),
            aud: state.issuer.to_string(),
            client_id: issue.client.id.to_string(),
            scope: issue.scope.clone(),
            iat,
            exp: iat + seconds(ACCESS_TOKEN_TTL),
            jti: Token::generate().encode(),
            auth_time,
        },
    );
    let id_token = has("openid").then(|| {
        let email = has("email");
        jwt::sign(
            key,
            &IdClaims {
                iss: state.issuer.to_string(),
                sub,
                aud: issue.client.id.to_string(),
                iat,
                exp: iat + seconds(ID_TOKEN_TTL),
                auth_time,
                nonce: issue.nonce.clone(),
                email: email.then(|| issue.email.to_owned()),
                email_verified: email.then_some(true),
            },
        )
    });
    token_response(TokenResponse {
        access_token,
        token_type: "Bearer",
        expires_in: ACCESS_TOKEN_TTL.as_secs(),
        scope: issue.scope,
        refresh_token: issue.refresh_token.as_ref().map(RefreshToken::encode),
        id_token,
    })
}

fn token_response(body: TokenResponse) -> Response {
    (
        [
            (header::CACHE_CONTROL, NO_STORE),
            (header::PRAGMA, HeaderValue::from_static("no-cache")),
        ],
        axum::Json(body),
    )
        .into_response()
}

const LIFETIME: RefreshLifetime = RefreshLifetime {
    idle: REFRESH_IDLE,
    absolute: REFRESH_ABSOLUTE,
};

#[utoipa::path(
    post,
    path = "/oauth/token",
    tag = "oidc",
    request_body(content = TokenRequest, content_type = "application/x-www-form-urlencoded"),
    responses(
        (status = 200, description = "Tokens for the code, the refresh token or the client itself", body = TokenResponse),
        (status = 400, description = "The request or the grant is invalid", body = OAuthError),
        (status = 401, description = "Client authentication failed", body = OAuthError),
        (status = 503, description = "No signing key is available yet", body = OAuthError)
    )
)]
pub async fn token(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<TokenRequest>, FormRejection>,
) -> Result<Response, OAuthError> {
    let Ok(Form(request)) = form else {
        return Err(OAuthError::not_a_form());
    };
    let client = authenticate_client(
        &state,
        &headers,
        request.client_id.as_deref(),
        request.client_secret.as_deref(),
    )
    .await?;
    match request.grant_type.as_deref() {
        Some("authorization_code") => exchange_code(&state, &client, request).await,
        Some("refresh_token") if allows_refresh(&client) => refresh(&state, &client, request).await,
        Some("refresh_token") => Err(OAuthError::bad_request(
            "unauthorized_client",
            "the client did not register the refresh_token grant",
        )),
        Some("client_credentials") if client.registry_writer && client.secret_hash.is_some() => {
            client_credentials(&state, &client, &request)
        }
        Some("client_credentials") => Err(OAuthError::bad_request(
            "unauthorized_client",
            "only clients the operator made registry writers may use client_credentials",
        )),
        _ => Err(OAuthError::bad_request(
            "unsupported_grant_type",
            "use authorization_code, refresh_token or client_credentials",
        )),
    }
}

/// RFC 6749 §4.4: a short-lived token for the client itself, never refreshable.
fn client_credentials(
    state: &AppState,
    client: &Client,
    request: &TokenRequest,
) -> Result<Response, OAuthError> {
    let scope = ClientScope::RegistryWrite;
    let requested = request.scope.as_deref().unwrap_or_default();
    if !requested
        .split_ascii_whitespace()
        .all(|name| name == scope.name())
    {
        return Err(OAuthError::bad_request(
            "invalid_scope",
            "client tokens carry registry:write and nothing else",
        ));
    }
    let keyring = state.keys.current();
    let now = OffsetDateTime::now_utc();
    let key = signing_key(&keyring, now)?;
    let iat = now.unix_timestamp();
    let access_token = jwt::sign(
        key,
        &ClientClaims {
            iss: state.issuer.to_string(),
            sub: client.id,
            aud: state.issuer.to_string(),
            scope,
            iat,
            exp: iat + seconds(ACCESS_TOKEN_TTL),
        },
    );
    Ok(token_response(TokenResponse {
        access_token,
        token_type: "Bearer",
        expires_in: ACCESS_TOKEN_TTL.as_secs(),
        scope: scope.name().to_owned(),
        refresh_token: None,
        id_token: None,
    }))
}

fn allows_refresh(client: &Client) -> bool {
    client
        .grant_types
        .iter()
        .any(|grant| grant == "refresh_token")
}

async fn exchange_code(
    state: &AppState,
    client: &Client,
    request: TokenRequest,
) -> Result<Response, OAuthError> {
    let code = request
        .code
        .as_deref()
        .and_then(Token::parse)
        .ok_or_else(OAuthError::invalid_grant)?;
    let keyring = state.keys.current();
    let now = OffsetDateTime::now_utc();
    let key = signing_key(&keyring, now)?;
    let code_hash = code.hash();
    // Redeeming burns the code whether or not the checks below pass.
    let redemption = state
        .db
        .redeem_authorization_code(&code_hash)
        .await
        .map_err(|error| OAuthError::unavailable(&error))?;
    let redeemed = match redemption {
        Redemption::Redeemed(redeemed) => redeemed,
        Redemption::Replayed => {
            tracing::warn!(client_id = %client.id, "authorization code replayed; refresh family revoked");
            return Err(OAuthError::invalid_grant());
        }
        Redemption::Invalid => return Err(OAuthError::invalid_grant()),
    };
    let grant = redeemed.grant;
    let verified = grant.client_id == client.id
        && request.redirect_uri.as_deref() == Some(grant.redirect_uri.as_str())
        && request
            .code_verifier
            .as_deref()
            .is_some_and(|verifier| pkce::verify_s256(verifier, &grant.code_challenge));
    if !verified {
        return Err(OAuthError::invalid_grant());
    }
    let refresh_token = if grant
        .scope
        .split(' ')
        .any(|scope| scope == "offline_access")
        && allows_refresh(client)
    {
        let token = RefreshToken::first();
        let family = RefreshGrant {
            client_id: client.id,
            account_id: grant.account_id,
            scope: grant.scope.clone(),
            auth_time: grant.auth_time,
        };
        let created = state
            .db
            .create_refresh_family(
                &code_hash,
                Uuid::from_bytes(token.family()),
                &token.hash(),
                &family,
                &LIFETIME,
            )
            .await
            .map_err(|error| OAuthError::unavailable(&error))?;
        if !created {
            return Err(OAuthError::invalid_grant());
        }
        Some(token)
    } else {
        None
    };
    Ok(issue(
        state,
        Issue {
            key,
            now,
            client,
            account_id: grant.account_id,
            email: &redeemed.email,
            scope: grant.scope,
            auth_time: grant.auth_time,
            nonce: grant.nonce,
            refresh_token,
        },
    ))
}

async fn refresh(
    state: &AppState,
    client: &Client,
    request: TokenRequest,
) -> Result<Response, OAuthError> {
    let presented = request
        .refresh_token
        .as_deref()
        .and_then(RefreshToken::parse)
        .ok_or_else(OAuthError::invalid_grant)?;
    let family = Uuid::from_bytes(presented.family());
    let invalid_scope =
        || OAuthError::bad_request("invalid_scope", "scopes can only narrow on refresh");
    // An empty scope is the same as none: the token keeps the family's grant (RFC 6749 §6).
    let narrowed = scopes::parse(request.scope.as_deref())
        .ok_or_else(invalid_scope)?
        .join(" ");
    let narrowed = Some(narrowed).filter(|narrowed| !narrowed.is_empty());
    let keyring = state.keys.current();
    let now = OffsetDateTime::now_utc();
    let key = signing_key(&keyring, now)?;
    let next = RefreshToken::next(presented.family());
    let rotation = state
        .db
        .rotate_refresh_token(
            family,
            &presented.hash(),
            &next.hash(),
            client.id,
            narrowed.as_deref(),
            REFRESH_IDLE,
        )
        .await
        .map_err(|error| OAuthError::unavailable(&error))?;
    let (grant, email) = match rotation {
        Rotation::Rotated { grant, email } => (grant, email),
        Rotation::Replayed => {
            tracing::warn!(client_id = %client.id, "refresh token replayed; family revoked");
            return Err(OAuthError::invalid_grant());
        }
        Rotation::Invalid => return Err(OAuthError::invalid_grant()),
        Rotation::Widened => return Err(invalid_scope()),
    };
    let scope = narrowed.unwrap_or(grant.scope);
    Ok(issue(
        state,
        Issue {
            key,
            now,
            client,
            account_id: grant.account_id,
            email: &email,
            scope,
            auth_time: grant.auth_time,
            nonce: None,
            refresh_token: Some(next),
        },
    ))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct TokenQuery {
    token: Option<String>,
    /// `access_token` or `refresh_token`.
    #[expect(
        dead_code,
        reason = "the two token shapes never overlap, so the hint is never needed"
    )]
    token_type_hint: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
}

/// RFC 7009. Revoking a refresh token ends its whole family, even when the token is a stale
/// generation: holding one means the family leaked, as with replay detection on refresh. Access
/// tokens are self-contained and live 15 minutes, so they cannot be revoked; the response says so.
#[utoipa::path(
    post,
    path = "/oauth/revoke",
    tag = "oidc",
    request_body(content = TokenQuery, content_type = "application/x-www-form-urlencoded"),
    responses(
        (status = 200, description = "The token no longer works, or never did"),
        (status = 400, description = "An access token, which cannot be revoked", body = OAuthError),
        (status = 401, description = "Client authentication failed", body = OAuthError)
    )
)]
pub async fn revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<TokenQuery>, FormRejection>,
) -> Result<Response, OAuthError> {
    let Ok(Form(request)) = form else {
        return Err(OAuthError::not_a_form());
    };
    let client = authenticate_client(
        &state,
        &headers,
        request.client_id.as_deref(),
        request.client_secret.as_deref(),
    )
    .await?;
    let token = request.token.as_deref().unwrap_or_default();
    if let Some(refresh) = RefreshToken::parse(token) {
        state
            .db
            .revoke_refresh_family(Uuid::from_bytes(refresh.family()), client.id)
            .await
            .map_err(|error| OAuthError::unavailable(&error))?;
    } else if verify_access_token(&state, token).is_some() {
        return Err(OAuthError::bad_request(
            "unsupported_token_type",
            "access tokens expire on their own within 15 minutes",
        ));
    }
    Ok(([(header::CACHE_CONTROL, NO_STORE)], StatusCode::OK).into_response())
}

#[derive(Debug, Default, Serialize, ToSchema)]
pub struct Introspection {
    active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sub: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exp: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    iat: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    iss: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    aud: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    jti: Option<String>,
}

/// RFC 7662, for resource servers: confidential clients only. Any of them may introspect access
/// tokens; a refresh token is active only to the client it was issued to.
#[utoipa::path(
    post,
    path = "/oauth/introspect",
    tag = "oidc",
    request_body(content = TokenQuery, content_type = "application/x-www-form-urlencoded"),
    responses(
        (status = 200, description = "Whether the token is active, and its claims if so", body = Introspection),
        (status = 401, description = "The caller is not an authenticated confidential client", body = OAuthError)
    )
)]
pub async fn introspect(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<TokenQuery>, FormRejection>,
) -> Result<Response, OAuthError> {
    let Ok(Form(request)) = form else {
        return Err(OAuthError::not_a_form());
    };
    let client = authenticate_client(
        &state,
        &headers,
        request.client_id.as_deref(),
        request.client_secret.as_deref(),
    )
    .await?;
    if client.secret_hash.is_none() {
        return Err(OAuthError::invalid_client());
    }
    let token = request.token.as_deref().unwrap_or_default();
    let introspection = if let Some(claims) = verify_access_token(&state, token) {
        Introspection {
            active: true,
            scope: Some(claims.scope),
            client_id: Some(claims.client_id),
            sub: Some(claims.sub),
            token_type: Some("Bearer"),
            exp: Some(claims.exp),
            iat: Some(claims.iat),
            auth_time: Some(claims.auth_time),
            iss: Some(claims.iss),
            aud: Some(claims.aud),
            jti: Some(claims.jti),
        }
    } else if let Some(refresh) = RefreshToken::parse(token) {
        state
            .db
            .active_refresh_token(Uuid::from_bytes(refresh.family()), &refresh.hash())
            .await
            .map_err(|error| OAuthError::unavailable(&error))?
            .filter(|active| active.grant.client_id == client.id)
            .map(|active| Introspection {
                active: true,
                scope: Some(active.grant.scope),
                client_id: Some(active.grant.client_id.to_string()),
                sub: Some(active.grant.account_id.to_string()),
                token_type: Some("refresh_token"),
                exp: Some(active.expires_at.unix_timestamp()),
                iat: Some(active.rotated_at.unix_timestamp()),
                auth_time: Some(active.grant.auth_time.unix_timestamp()),
                iss: Some(state.issuer.to_string()),
                ..Introspection::default()
            })
            .unwrap_or_default()
    } else {
        Introspection::default()
    };
    Ok((
        [(header::CACHE_CONTROL, NO_STORE)],
        axum::Json(introspection),
    )
        .into_response())
}
