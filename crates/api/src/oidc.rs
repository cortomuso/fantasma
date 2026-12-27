use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::FormRejection;
use axum::extract::{Form, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use fantasma_auth::{Token, pkce, redirect};
use fantasma_store::{Client, CodeGrant, Gone, Session};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use url::Url;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::auth::{
    MAX_RETURN_LEN, form_token, same_origin, same_token, session, session_token, sign_in_form,
    unavailable,
};
use crate::pages::{continue_to, escape, page, page_with_passkeys};
use crate::tokens::{AccessClaims, allows_refresh, verify_access_token};
use crate::{AppState, Problem, cached, scopes};

pub const CODE_TTL: Duration = Duration::from_mins(1);
/// Our marker on an authorization request resumed after a forced sign-in: only a session opened
/// after this instant (unix microseconds, by the database clock) satisfies it.
const SIGNED_IN_AFTER: &str = "fantasma_signed_in_after";
/// Added to a request the user did not allow, for the authorize endpoint to tell the client.
const DENIED: &str = "fantasma_denied";

/// Discovery and keys change rarely; caches may hold them briefly and revalidate by `ETag`.
const METADATA_CACHE_CONTROL: HeaderValue = HeaderValue::from_static("public, max-age=300");
const NO_STORE: HeaderValue = HeaderValue::from_static("no-store");

/// The discovery document for `issuer`, which is also every token's `iss` and the access tokens' `aud`.
pub fn discovery(issuer: &str) -> serde_json::Value {
    serde_json::json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/oauth/authorize"),
        "token_endpoint": format!("{issuer}/oauth/token"),
        "userinfo_endpoint": format!("{issuer}/oauth/userinfo"),
        "jwks_uri": format!("{issuer}/.well-known/jwks.json"),
        "revocation_endpoint": format!("{issuer}/oauth/revoke"),
        "introspection_endpoint": format!("{issuer}/oauth/introspect"),
        "registration_endpoint": format!("{issuer}/oauth/register"),
        "scopes_supported": scopes::names().collect::<Vec<_>>(),
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["ES256"],
        "token_endpoint_auth_methods_supported": ["none", "client_secret_basic", "client_secret_post"],
        "revocation_endpoint_auth_methods_supported": ["none", "client_secret_basic", "client_secret_post"],
        "introspection_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post"],
        "code_challenge_methods_supported": ["S256"],
        "prompt_values_supported": ["none", "login", "consent"],
        "claims_supported": ["iss", "sub", "aud", "exp", "iat", "auth_time", "nonce", "email", "email_verified"],
        "authorization_response_iss_parameter_supported": true,
    })
}

/// The sign-in endpoints of this server and what they support, for an OAuth library to read.
#[utoipa::path(
    get,
    path = "/.well-known/openid-configuration",
    operation_id = "openid_configuration",
    tag = "oidc",
    responses(
        (status = 200, description = "OpenID Connect discovery", content_type = "application/json"),
        (status = 304, description = "The cached document is current")
    )
)]
pub async fn configuration(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (body, etag) = &*state.discovery;
    cached(&headers, body.clone(), etag, METADATA_CACHE_CONTROL)
}

/// The public keys that check this server's tokens.
#[utoipa::path(
    get,
    path = "/.well-known/jwks.json",
    tag = "oidc",
    responses(
        (status = 200, description = "The public keys that verify tokens, including the next key before it signs", content_type = "application/json"),
        (status = 304, description = "The cached document is current")
    )
)]
pub async fn jwks(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let keyring = state.keys.current();
    cached(
        &headers,
        keyring.jwks.clone(),
        &keyring.etag,
        METADATA_CACHE_CONTROL,
    )
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AuthorizeParams {
    /// Must be `code`.
    response_type: Option<String>,
    client_id: Option<String>,
    /// Must match one of the client's registered URIs exactly.
    redirect_uri: Option<String>,
    /// Space-separated names from the scope catalog in discovery's `scopes_supported`.
    scope: Option<String>,
    state: Option<String>,
    /// The S256 PKCE challenge; required for every client.
    code_challenge: Option<String>,
    /// Must be `S256`.
    code_challenge_method: Option<String>,
    nonce: Option<String>,
    /// `none` fails rather than asking the user anything; `login` asks for a fresh sign-in;
    /// `consent` asks for consent even when it was given before.
    prompt: Option<String>,
    /// Seconds since sign-in past which the user must sign in again.
    max_age: Option<u64>,
    #[serde(rename = "fantasma_signed_in_after")]
    #[param(ignore)]
    signed_in_after: Option<i64>,
    #[serde(rename = "fantasma_denied")]
    #[param(ignore)]
    denied: Option<String>,
}

/// Where errors go once the redirect URI is trusted (RFC 6749 §4.1.2.1), with RFC 9207's `iss`.
struct Callback {
    redirect_uri: Url,
    state: Option<String>,
    issuer: Arc<str>,
}

impl Callback {
    fn send(&self, params: &[(&str, &str)]) -> Response {
        let mut url = self.redirect_uri.clone();
        {
            let mut query = url.query_pairs_mut();
            for (key, value) in params {
                query.append_pair(key, value);
            }
            if let Some(state) = &self.state {
                query.append_pair("state", state);
            }
            query.append_pair("iss", &self.issuer);
        }
        (
            [(header::CACHE_CONTROL, NO_STORE)],
            Redirect::to(url.as_str()),
        )
            .into_response()
    }

    fn error(&self, error: &str, description: &str) -> Response {
        self.send(&[("error", error), ("error_description", description)])
    }
}

/// Problems the user sees because the client cannot be trusted with a redirect.
fn refuse(message: &str) -> Response {
    page(
        StatusCode::BAD_REQUEST,
        "Cannot sign in",
        &format!("<p>{}</p>", escape(message)),
    )
}

fn unregistered() -> Response {
    refuse("The application is not registered.")
}

fn micros(at: OffsetDateTime) -> i64 {
    i64::try_from(at.unix_timestamp_nanos() / 1000).unwrap_or(i64::MAX)
}

/// The authorization request `raw` without the parameters that are `spent`, and with `added`.
fn resume(raw: &str, spent: impl Fn(&str, &str) -> bool, added: Option<(&str, String)>) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.extend_pairs(
        url::form_urlencoded::parse(raw.as_bytes()).filter(|(name, value)| !spent(name, value)),
    );
    query.extend_pairs(added);
    format!("/oauth/authorize?{}", query.finish())
}

/// The request to come back to once signed in. `prompt=login` and `max_age` have done their job by
/// then; in their place, a session already open now must not count as the new sign-in.
fn resume_after_sign_in(raw: &str, current: Option<&Session>) -> String {
    resume(
        raw,
        |name, value| {
            matches!(name, "max_age" | SIGNED_IN_AFTER) || (name == "prompt" && value == "login")
        },
        current.map(|current| {
            let now = current.authenticated_at + current.age;
            (SIGNED_IN_AFTER, micros(now).to_string())
        }),
    )
}

fn login_page(application: &str, return_to: &str) -> Response {
    let heading = format!("Sign in to continue to {application}");
    page_with_passkeys(
        StatusCode::OK,
        "Sign in to Fantasma",
        &sign_in_form(&heading, return_to),
    )
}

/// An authorization request that passed every check that does not depend on the user.
struct AuthorizeRequest {
    params: AuthorizeParams,
    client: Client,
    callback: Callback,
    code_challenge: String,
    scopes: Vec<&'static str>,
}

impl AuthorizeRequest {
    /// Checks `raw` the same way wherever it arrives, so the consent form cannot smuggle in
    /// anything the authorize endpoint would refuse. The error is the response to send.
    async fn parse(state: &AppState, raw: &str) -> Result<Self, Response> {
        // Repeated parameters are an error (RFC 6749 §3.1); the deserializer refuses duplicate fields.
        let Ok(params) = serde_urlencoded::from_str::<AuthorizeParams>(raw) else {
            return Err(refuse("The authorization request is malformed."));
        };
        let Some(client_id) = params
            .client_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
        else {
            return Err(unregistered());
        };
        let Some(client) = state
            .db
            .client(client_id)
            .await
            .map_err(|error| unavailable(&error).into_response())?
        else {
            return Err(unregistered());
        };
        let Some(redirect_uri) = params
            .redirect_uri
            .as_deref()
            .filter(|uri| {
                client
                    .redirect_uris
                    .iter()
                    .any(|registered| redirect::matches(registered, uri))
            })
            .and_then(|uri| Url::parse(uri).ok())
        else {
            return Err(refuse(
                "The application asked to return somewhere it did not register.",
            ));
        };
        let callback = Callback {
            redirect_uri,
            state: params.state.clone(),
            issuer: state.issuer.clone(),
        };
        if params.response_type.as_deref() != Some("code") {
            return Err(callback.error(
                "unsupported_response_type",
                "only the code flow is supported",
            ));
        }
        let Some(code_challenge) = params.code_challenge.clone().filter(|challenge| {
            params.code_challenge_method.as_deref() == Some("S256")
                && pkce::is_s256_challenge(challenge)
        }) else {
            return Err(callback.error("invalid_request", "PKCE with S256 is required"));
        };
        let Some(mut scopes) = scopes::parse(params.scope.as_deref()) else {
            return Err(callback.error("invalid_scope", "a requested scope is not supported"));
        };
        // A long-lived grant needs the user in front of the screen (OIDC Core §11), and an
        // application that can use it, or consent would promise what never comes.
        if params.prompt.as_deref() == Some("none") || !allows_refresh(&client) {
            scopes.retain(|scope| *scope != "offline_access");
        }
        if !matches!(
            params.prompt.as_deref(),
            None | Some("none" | "login" | "consent")
        ) {
            return Err(callback.error("invalid_request", "prompt must be none, login or consent"));
        }
        Ok(Self {
            params,
            client,
            callback,
            code_challenge,
            scopes,
        })
    }

    /// What to call the application. Anyone can register one under any name, so those go by the
    /// website the code is sent to, useless to them unless it is theirs, or by `device_app`.
    fn known_as<'a>(&'a self, device_app: &'a str) -> &'a str {
        if !self.client.self_registered {
            return &self.client.name;
        }
        Some(&self.callback.redirect_uri)
            .filter(|uri| uri.scheme() == "https")
            .and_then(Url::host_str)
            .unwrap_or(device_app)
    }

    fn prompt(&self, value: &str) -> bool {
        self.params.prompt.as_deref() == Some(value)
    }

    /// Whether `session` is a sign-in this request accepts. Checked again when consent arrives,
    /// since the consent page may have sat open past `max_age`.
    fn accepts(&self, session: &Session) -> bool {
        !self.prompt("login")
            && self
                .params
                .max_age
                .is_none_or(|max_age| session.age <= Duration::from_secs(max_age))
            && self
                .params
                .signed_in_after
                .is_none_or(|after| micros(session.authenticated_at) > after)
    }

    /// Asks for the sign-in the request `raw` needs, which `current`, the session open now, is not.
    fn ask_to_sign_in(&self, raw: &str, current: Option<&Session>) -> Response {
        if self.prompt("none") {
            return self
                .callback
                .error("login_required", "the user is not signed in");
        }
        let return_to = resume_after_sign_in(raw, current);
        if return_to.len() > MAX_RETURN_LEN {
            return self
                .callback
                .error("invalid_request", "the authorization request is too long");
        }
        login_page(self.known_as("an app on this device"), &return_to)
    }

    async fn issue_code(
        &self,
        state: &AppState,
        session: &Session,
    ) -> Result<Result<Response, Gone>, Problem> {
        let code = Token::generate();
        let grant = CodeGrant {
            client_id: self.client.id,
            account_id: session.account.id,
            // Kept exactly as registered, for the token request to repeat byte for byte.
            redirect_uri: self.params.redirect_uri.clone().unwrap_or_default(),
            scope: self.scopes.join(" "),
            code_challenge: self.code_challenge.clone(),
            nonce: self.params.nonce.clone(),
            auth_time: session.authenticated_at,
        };
        let created = state
            .db
            .create_authorization_code(&code.hash(), &grant, CODE_TTL)
            .await
            .map_err(|error| unavailable(&error))?;
        Ok(created.map(|()| self.callback.send(&[("code", &code.encode())])))
    }
}

/// A consent form answers one authorization request, for one browser.
fn consent_token(session: &Token, raw: &str) -> String {
    form_token(session, "consent", raw)
}

fn consent_page(request: &AuthorizeRequest, raw: &str, token: &str) -> Response {
    let mut wants = String::new();
    for name in &request.scopes {
        if let Some(scope) = scopes::find(name) {
            let _ = writeln!(wants, "<li>{}</li>", escape(scope.description));
        }
    }
    let unverified = if request.client.self_registered {
        format!(
            "<p>It calls itself \u{201c}{}\u{201d}, but Fantasma has not verified it. \
             Allow it only if you trust it.</p>\n",
            escape(&request.client.name)
        )
    } else {
        String::new()
    };
    let body = format!(
        "<h1>{application} wants to use your Fantasma account</h1>\n{unverified}\
         <p>It will be able to:</p>\n<ul>\n{wants}</ul>\n\
         <p>You will be sent back to {host}. You can withdraw this at any time.</p>\n\
         <form method=\"post\" action=\"/oauth/consent\">\n\
         <input type=\"hidden\" name=\"request\" value=\"{raw}\">\n\
         <input type=\"hidden\" name=\"token\" value=\"{token}\">\n\
         <button type=\"submit\" name=\"decision\" value=\"allow\">Allow</button>\n\
         <button type=\"submit\" name=\"decision\" value=\"deny\">Deny</button>\n</form>",
        application = escape(request.known_as("An app on this device")),
        host = escape(
            request
                .callback
                .redirect_uri
                .host_str()
                .unwrap_or("the application")
        ),
        raw = escape(raw),
        token = escape(token),
    );
    page(StatusCode::OK, "Allow access", &body)
}

/// Where an app sends the browser to sign a person in. The person signs in, allows the app if they
/// have not before, and goes back to it with a code.
#[utoipa::path(
    get,
    path = "/oauth/authorize",
    tag = "oidc",
    params(AuthorizeParams),
    responses(
        (status = 200, description = "A page to sign in, which resumes this request afterwards, or to consent to the requested scopes", content_type = "text/html"),
        (status = 303, description = "Back to the client with `code`, `state` and `iss`, or with `error`"),
        (status = 400, description = "Unknown client or unregistered redirect URI; nothing is sent to the client", content_type = "text/html")
    )
)]
pub async fn authorize(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Response, Problem> {
    let raw = raw.unwrap_or_default();
    let request = match AuthorizeRequest::parse(&state, &raw).await {
        Ok(request) => request,
        Err(response) => return Ok(response),
    };
    if request.params.denied.is_some() {
        return Ok(request
            .callback
            .error("access_denied", "the user did not allow access"));
    }

    let current = session(&state, &headers).await?;
    let usable = current.as_ref().filter(|session| request.accepts(session));
    let Some(session) = usable else {
        return Ok(request.ask_to_sign_in(&raw, current.as_ref()));
    };

    let granted = state
        .db
        .granted_scopes(session.account.id, request.client.id)
        .await
        .map_err(|error| unavailable(&error))?
        .unwrap_or_default();
    let covered = request
        .scopes
        .iter()
        .all(|scope| granted.iter().any(|granted| granted == scope));
    if !covered || request.prompt("consent") {
        if request.prompt("none") {
            return Ok(request
                .callback
                .error("consent_required", "the user has not allowed this yet"));
        }
        let token = session_token(&headers)
            .map(|session| consent_token(&session, &raw))
            .unwrap_or_default();
        return Ok(consent_page(&request, &raw, &token));
    }
    Ok(match request.issue_code(&state, session).await? {
        Ok(response) => response,
        Err(Gone::Client) => unregistered(),
        Err(Gone::Account) => request.ask_to_sign_in(&raw, None),
    })
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ConsentForm {
    /// The authorization request's query string, as the consent page carried it.
    request: String,
    /// `allow` or `deny`.
    decision: String,
    /// The anti-forgery token the consent page carried.
    token: String,
}

/// The Allow and Deny buttons of the consent page.
#[utoipa::path(
    post,
    path = "/oauth/consent",
    tag = "oidc",
    request_body(content = ConsentForm, content_type = "application/x-www-form-urlencoded"),
    responses(
        (status = 200, description = "A page that resumes the authorization request, which goes back to the client with a code if allowed, `access_denied` if not", content_type = "text/html"),
        (status = 400, description = "The authorization request is invalid", content_type = "text/html"),
        (status = 403, description = "Posted from another site or without this browser's session", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn consent(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<ConsentForm>, FormRejection>,
) -> Result<Response, Problem> {
    let forbidden = || {
        Problem::new(StatusCode::FORBIDDEN)
            .with_detail("consent must come from this browser's consent page")
    };
    if !same_origin(&state, &headers) {
        return Err(forbidden());
    }
    let Ok(Form(form)) = form else {
        return Ok(refuse("The consent form is malformed."));
    };
    let request = match AuthorizeRequest::parse(&state, &form.request).await {
        Ok(request) => request,
        Err(response) => return Ok(response),
    };
    let token = session_token(&headers).ok_or_else(forbidden)?;
    let expected = consent_token(&token, &form.request);
    if !same_token(&expected, &form.token) {
        return Err(forbidden());
    }
    let session = session(&state, &headers).await?.ok_or_else(forbidden)?;
    if !request.accepts(&session) {
        // Back through authorize, which asks for the sign-in the request needs.
        return Ok(continue_to(&format!("/oauth/authorize?{}", form.request)));
    }
    match form.decision.as_str() {
        "allow" => {
            let scopes: Vec<String> = request
                .scopes
                .iter()
                .map(|scope| (*scope).to_owned())
                .collect();
            let saved = state
                .db
                .save_grant(session.account.id, request.client.id, &scopes)
                .await
                .map_err(|error| unavailable(&error))?;
            match saved {
                Ok(()) => Ok(continue_to(&resume(
                    &form.request,
                    |name, _| name == "prompt",
                    None,
                ))),
                Err(Gone::Client) => Ok(unregistered()),
                Err(Gone::Account) => Err(forbidden()),
            }
        }
        "deny" => Ok(continue_to(&resume(
            &form.request,
            |_, _| false,
            Some((DENIED, "true".to_owned())),
        ))),
        _ => Ok(refuse("The consent form is malformed.")),
    }
}

/// RFC 6750 §3: a bearer challenge, with the error code when a token was presented.
fn challenge(error: Option<&'static str>) -> Response {
    let value = error.map_or(HeaderValue::from_static("Bearer"), |error| {
        HeaderValue::from_str(&format!("Bearer error=\"{error}\""))
            .unwrap_or(HeaderValue::from_static("Bearer"))
    });
    let status = if error == Some("insufficient_scope") {
        StatusCode::FORBIDDEN
    } else {
        StatusCode::UNAUTHORIZED
    };
    (status, [(header::WWW_AUTHENTICATE, value)]).into_response()
}

/// Verifies a bearer access token issued here, not yet expired and carrying `scope`.
pub fn access_claims(
    state: &AppState,
    headers: &HeaderMap,
    scope: &str,
) -> Result<AccessClaims, Response> {
    let Some(token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token.trim())
    else {
        return Err(challenge(None));
    };
    let claims =
        verify_access_token(state, token).ok_or_else(|| challenge(Some("invalid_token")))?;
    if !claims.scope.split(' ').any(|granted| granted == scope) {
        return Err(challenge(Some("insufficient_scope")));
    }
    Ok(claims)
}

/// The account a bearer access token speaks for, when it carries `scope`. Each request counts
/// against the token's client's rate limit.
pub fn bearer_account(
    state: &AppState,
    headers: &HeaderMap,
    scope: &str,
) -> Result<Uuid, Response> {
    let claims = access_claims(state, headers, scope)?;
    if let Ok(client_id) = Uuid::parse_str(&claims.client_id)
        && let Err(retry) = state.limits.check_client(client_id)
    {
        return Err(retry.into_response());
    }
    Uuid::parse_str(&claims.sub).map_err(|_| challenge(Some("invalid_token")))
}

#[derive(Debug, Serialize, ToSchema)]
pub struct UserInfo {
    sub: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    email_verified: Option<bool>,
}

/// What the GET answers. The standard requires both.
#[utoipa::path(
    post,
    path = "/oauth/userinfo",
    operation_id = "read_userinfo_by_post",
    tag = "oidc",
    security(("bearer" = [])),
    responses(
        (status = 200, description = "Claims about the signed-in user, as the token's scopes allow", body = UserInfo),
        (status = 401, description = "Missing, invalid or expired access token"),
        (status = 403, description = "The token lacks the openid scope")
    )
)]
pub async fn userinfo_by_post(state: State<AppState>, headers: HeaderMap) -> Response {
    userinfo(state, headers).await
}

/// Who signed in: the account's id and, with the `email` scope, its address.
#[utoipa::path(
    get,
    path = "/oauth/userinfo",
    operation_id = "read_userinfo",
    tag = "oidc",
    security(("bearer" = [])),
    responses(
        (status = 200, description = "Claims about the signed-in user, as the token's scopes allow", body = UserInfo),
        (status = 401, description = "Missing, invalid or expired access token"),
        (status = 403, description = "The token lacks the openid scope")
    )
)]
pub async fn userinfo(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let claims = match access_claims(&state, &headers, "openid") {
        Ok(claims) => claims,
        Err(response) => return response,
    };
    if let Ok(client_id) = Uuid::parse_str(&claims.client_id)
        && let Err(retry) = state.limits.check_client(client_id)
    {
        return retry.into_response();
    }
    let account = match Uuid::parse_str(&claims.sub) {
        Ok(id) => state.db.account(id).await,
        Err(_) => Ok(None),
    };
    let account = match account {
        Ok(Some(account)) => account,
        Ok(None) => return challenge(Some("invalid_token")),
        Err(error) => return unavailable(&error).into_response(),
    };
    let email = claims.scope.split(' ').any(|scope| scope == "email");
    (
        [(header::CACHE_CONTROL, NO_STORE)],
        axum::Json(UserInfo {
            sub: claims.sub,
            email: email.then_some(account.email),
            email_verified: email.then_some(true),
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_points_at_the_issuer() {
        let document = discovery("https://id.example");
        assert_eq!(document["issuer"], "https://id.example");
        assert_eq!(
            document["jwks_uri"],
            "https://id.example/.well-known/jwks.json"
        );
        assert_eq!(
            document["code_challenge_methods_supported"],
            serde_json::json!(["S256"])
        );
    }
}
