use std::time::Duration;

use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use fantasma_auth::{Token, pkce};
use fantasma_store::{Client, CodeGrant, Session};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use url::Url;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::auth::{MAX_RETURN_LEN, session, unavailable};
use crate::pages::{escape, page};
use crate::tokens::{AccessClaims, verify_access_token};
use crate::{AppState, Problem, cached};

pub const CODE_TTL: Duration = Duration::from_mins(1);
/// Our marker on an authorization request resumed after a forced sign-in: only a session opened
/// after this instant (unix microseconds, by the database clock) satisfies it.
const SIGNED_IN_AFTER: &str = "fantasma_signed_in_after";

/// `offline_access` asks for a refresh token alongside the access token.
pub const SCOPES: &[&str] = &["openid", "email", "offline_access"];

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
        "scopes_supported": SCOPES,
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["ES256"],
        "token_endpoint_auth_methods_supported": ["none", "client_secret_basic", "client_secret_post"],
        "revocation_endpoint_auth_methods_supported": ["none", "client_secret_basic", "client_secret_post"],
        "introspection_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post"],
        "code_challenge_methods_supported": ["S256"],
        "prompt_values_supported": ["none", "login"],
        "claims_supported": ["iss", "sub", "aud", "exp", "iat", "auth_time", "nonce", "email", "email_verified"],
        "authorization_response_iss_parameter_supported": true,
    })
}

#[utoipa::path(
    get,
    path = "/.well-known/openid-configuration",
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

pub(crate) fn scopes(requested: Option<&str>) -> Option<Vec<&'static str>> {
    let mut granted = Vec::new();
    for scope in requested.unwrap_or_default().split_ascii_whitespace() {
        let known = SCOPES.iter().find(|known| **known == scope)?;
        if !granted.contains(known) {
            granted.push(*known);
        }
    }
    Some(granted)
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AuthorizeParams {
    /// Must be `code`.
    response_type: Option<String>,
    client_id: Option<String>,
    /// Must match one of the client's registered URIs exactly.
    redirect_uri: Option<String>,
    /// Space-separated, from `openid` and `email`.
    scope: Option<String>,
    state: Option<String>,
    /// The S256 PKCE challenge; required for every client.
    code_challenge: Option<String>,
    /// Must be `S256`.
    code_challenge_method: Option<String>,
    nonce: Option<String>,
    /// `none` fails rather than asking the user to sign in; `login` asks for a fresh sign-in.
    prompt: Option<String>,
    /// Seconds since sign-in past which the user must sign in again.
    max_age: Option<u64>,
    #[serde(rename = "fantasma_signed_in_after")]
    #[param(ignore)]
    signed_in_after: Option<i64>,
}

/// Where errors go once the redirect URI is trusted (RFC 6749 §4.1.2.1), with RFC 9207's `iss`.
struct Callback<'a> {
    redirect_uri: Url,
    state: Option<&'a str>,
    issuer: &'a str,
}

impl Callback<'_> {
    fn send(&self, params: &[(&str, &str)]) -> Response {
        let mut url = self.redirect_uri.clone();
        {
            let mut query = url.query_pairs_mut();
            for (key, value) in params {
                query.append_pair(key, value);
            }
            if let Some(state) = self.state {
                query.append_pair("state", state);
            }
            query.append_pair("iss", self.issuer);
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

fn micros(at: OffsetDateTime) -> i64 {
    i64::try_from(at.unix_timestamp_nanos() / 1000).unwrap_or(i64::MAX)
}

/// The request to come back to once signed in. `prompt` and `max_age` have done their job by then;
/// in their place, a session already open now must not count as the new sign-in.
fn resume_after_sign_in(raw: &str, current: Option<&Session>) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for (name, value) in url::form_urlencoded::parse(raw.as_bytes()) {
        if !matches!(&*name, "prompt" | "max_age" | SIGNED_IN_AFTER) {
            query.append_pair(&name, &value);
        }
    }
    if let Some(current) = current {
        let now = current.authenticated_at + current.age;
        query.append_pair(SIGNED_IN_AFTER, &micros(now).to_string());
    }
    format!("/oauth/authorize?{}", query.finish())
}

fn login_page(client: &Client, return_to: &str) -> Response {
    let body = format!(
        "<h1>Sign in to continue to {}</h1>\n\
         <form method=\"post\" action=\"/auth/email\">\n\
         <label>Email <input type=\"email\" name=\"email\" autocomplete=\"email\" required></label>\n\
         <input type=\"hidden\" name=\"return_to\" value=\"{}\">\n\
         <button type=\"submit\">Email me a sign-in link</button>\n</form>",
        escape(&client.name),
        escape(return_to)
    );
    page(StatusCode::OK, "Sign in to Fantasma", &body)
}

#[utoipa::path(
    get,
    path = "/oauth/authorize",
    tag = "oidc",
    params(AuthorizeParams),
    responses(
        (status = 200, description = "No usable session: a page to sign in, which resumes this request afterwards", content_type = "text/html"),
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
    // Repeated parameters are an error (RFC 6749 §3.1); the deserializer refuses duplicate fields.
    let Ok(params) = serde_urlencoded::from_str::<AuthorizeParams>(&raw) else {
        return Ok(refuse("The authorization request is malformed."));
    };
    let Some(client_id) = params
        .client_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
    else {
        return Ok(refuse("The application is not registered."));
    };
    let Some(client) = state
        .db
        .client(client_id)
        .await
        .map_err(|error| unavailable(&error))?
    else {
        return Ok(refuse("The application is not registered."));
    };
    let Some(redirect_uri) = params
        .redirect_uri
        .as_deref()
        .filter(|uri| {
            client
                .redirect_uris
                .iter()
                .any(|registered| registered == uri)
        })
        .and_then(|uri| Url::parse(uri).ok())
    else {
        return Ok(refuse(
            "The application asked to return somewhere it did not register.",
        ));
    };
    let callback = Callback {
        redirect_uri,
        state: params.state.as_deref(),
        issuer: &state.issuer,
    };

    if params.response_type.as_deref() != Some("code") {
        return Ok(callback.error(
            "unsupported_response_type",
            "only the code flow is supported",
        ));
    }
    let Some(code_challenge) = params.code_challenge.as_deref().filter(|challenge| {
        params.code_challenge_method.as_deref() == Some("S256")
            && pkce::is_s256_challenge(challenge)
    }) else {
        return Ok(callback.error("invalid_request", "PKCE with S256 is required"));
    };
    let Some(mut scopes) = scopes(params.scope.as_deref()) else {
        return Ok(callback.error("invalid_scope", "a requested scope is not supported"));
    };
    // A long-lived grant needs the user in front of the screen (OIDC Core §11).
    if params.prompt.as_deref() == Some("none") {
        scopes.retain(|scope| *scope != "offline_access");
    }
    let force_login = match params.prompt.as_deref() {
        None | Some("none") => false,
        Some("login") => true,
        Some(_) => return Ok(callback.error("invalid_request", "prompt must be none or login")),
    };
    let max_age = params.max_age.map(Duration::from_secs);

    let current = session(&state, &headers).await?;
    let usable = current.as_ref().filter(|session| {
        !force_login
            && max_age.is_none_or(|max_age| session.age <= max_age)
            && params
                .signed_in_after
                .is_none_or(|after| micros(session.authenticated_at) > after)
    });
    let Some(session) = usable else {
        if params.prompt.as_deref() == Some("none") {
            return Ok(callback.error("login_required", "the user is not signed in"));
        }
        let return_to = resume_after_sign_in(&raw, current.as_ref());
        if return_to.len() > MAX_RETURN_LEN {
            return Ok(callback.error("invalid_request", "the authorization request is too long"));
        }
        return Ok(login_page(&client, &return_to));
    };

    let code = Token::generate();
    let grant = CodeGrant {
        client_id: client.id,
        account_id: session.account.id,
        // Kept exactly as registered, for the token request to repeat byte for byte.
        redirect_uri: params.redirect_uri.unwrap_or_default(),
        scope: scopes.join(" "),
        code_challenge: code_challenge.to_owned(),
        nonce: params.nonce,
        auth_time: session.authenticated_at,
    };
    state
        .db
        .create_authorization_code(&code.hash(), &grant, CODE_TTL)
        .await
        .map_err(|error| unavailable(&error))?;
    Ok(callback.send(&[("code", &code.encode())]))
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

/// Verifies a bearer access token issued here and not yet expired.
pub fn access_claims(state: &AppState, headers: &HeaderMap) -> Result<AccessClaims, Response> {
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
    if !claims.scope.split(' ').any(|scope| scope == "openid") {
        return Err(challenge(Some("insufficient_scope")));
    }
    Ok(claims)
}

#[derive(Debug, Serialize, ToSchema)]
pub struct UserInfo {
    sub: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    email_verified: Option<bool>,
}

#[utoipa::path(
    method(get, post),
    path = "/oauth/userinfo",
    tag = "oidc",
    security(("bearer" = [])),
    responses(
        (status = 200, description = "Claims about the signed-in user, as the token's scopes allow", body = UserInfo),
        (status = 401, description = "Missing, invalid or expired access token"),
        (status = 403, description = "The token lacks the openid scope")
    )
)]
pub async fn userinfo(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let claims = match access_claims(&state, &headers) {
        Ok(claims) => claims,
        Err(response) => return response,
    };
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
    fn grants_only_known_scopes_once() {
        assert_eq!(scopes(None), Some(vec![]));
        assert_eq!(
            scopes(Some("openid  email openid")),
            Some(vec!["openid", "email"])
        );
        assert_eq!(scopes(Some("openid admin")), None);
    }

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
