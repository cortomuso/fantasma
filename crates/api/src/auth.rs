use std::time::Duration;

use axum::extract::rejection::{FormRejection, JsonRejection, QueryRejection};
use axum::extract::{Form, Json, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use fantasma_auth::{Email, Mail, Token};
use fantasma_store::Account;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::{AppState, Problem};

pub const MAGIC_LINK_TTL: Duration = Duration::from_mins(15);
/// One link per address per minute keeps a stranger from flooding an inbox.
pub const MAGIC_LINK_COOLDOWN: Duration = Duration::from_mins(1);
pub const SESSION_TTL: Duration = Duration::from_hours(30 * 24);
/// `__Host-` binds the cookie to this exact origin: Secure, no Domain, Path `/`.
pub const SESSION_COOKIE: &str = "__Host-session";

const NO_STORE: HeaderValue = HeaderValue::from_static("no-store");

#[derive(Debug, Deserialize, ToSchema)]
pub struct SignInRequest {
    /// Where to send the sign-in link. The account is created on first sign-in.
    #[schema(example = "mario.rossi@example.it")]
    email: String,
}

#[derive(Debug, Deserialize, IntoParams, ToSchema)]
#[into_params(parameter_in = Query)]
pub struct MagicLink {
    /// The single-use token from the emailed link.
    token: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AccountView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    email: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
}

impl From<Account> for AccountView {
    fn from(account: Account) -> Self {
        Self {
            id: account.id,
            email: account.email,
            created_at: account.created_at,
        }
    }
}

fn unavailable(error: &impl std::fmt::Display) -> Problem {
    tracing::error!(%error, "sign-in unavailable");
    Problem::new(StatusCode::SERVICE_UNAVAILABLE)
}

fn invalid_link() -> Problem {
    Problem::new(StatusCode::BAD_REQUEST)
        .with_detail("this sign-in link is invalid, used or expired")
}

#[utoipa::path(
    post,
    path = "/auth/email",
    tag = "auth",
    request_body = SignInRequest,
    responses(
        (status = 202, description = "If the address is valid, a sign-in link is on its way"),
        (status = 422, description = "Not an email address", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "Email delivery is unavailable", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn send_magic_link(
    State(state): State<AppState>,
    request: Result<Json<SignInRequest>, JsonRejection>,
) -> Result<StatusCode, Problem> {
    let Json(request) = request
        .map_err(|rejection| Problem::new(rejection.status()).with_detail(rejection.body_text()))?;
    let email: Email = request
        .email
        .parse()
        .map_err(|error: fantasma_auth::InvalidEmail| {
            Problem::new(StatusCode::UNPROCESSABLE_ENTITY).with_detail(error.to_string())
        })?;
    let token = Token::generate();
    let hash = token.hash();
    let issued = state
        .db
        .issue_magic_link(&hash, email.as_str(), MAGIC_LINK_TTL, MAGIC_LINK_COOLDOWN)
        .await
        .map_err(|error| unavailable(&error))?;
    if !issued {
        return Ok(StatusCode::ACCEPTED);
    }
    let mut link = state
        .public_url
        .join("auth/email/verify")
        .map_err(|error| unavailable(&error))?;
    link.query_pairs_mut().append_pair("token", &token.encode());
    // Give up on the relay before the request timeout drops this future, so the revoke still runs.
    let sent = tokio::time::timeout(
        state.mail_timeout,
        state
            .mailer
            .send(Mail::magic_link(email, &link, MAGIC_LINK_TTL)),
    )
    .await;
    let failure = match sent {
        Ok(Ok(())) => return Ok(StatusCode::ACCEPTED),
        Ok(Err(error)) => error.to_string(),
        Err(elapsed) => format!("the SMTP relay did not answer: {elapsed}"),
    };
    // Free the address for an immediate retry; the link never reached anyone.
    let _ = state.db.revoke_magic_link(&hash).await;
    Err(unavailable(&failure))
}

/// Shows a sign-in button. Mail scanners fetch links to inspect them, so only the POST signs in.
#[utoipa::path(
    get,
    path = "/auth/email/verify",
    tag = "auth",
    params(MagicLink),
    responses(
        (status = 200, description = "A page that confirms the sign-in", content_type = "text/html"),
        (status = 400, description = "The link is malformed", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn confirm_magic_link(
    query: Result<Query<MagicLink>, QueryRejection>,
) -> Result<Response, Problem> {
    let token = query
        .ok()
        .and_then(|Query(link)| Token::parse(&link.token))
        .ok_or_else(invalid_link)?;
    let page = format!(
        r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Sign in to Fantasma</title>
<form method="post" action="/auth/email/verify">
<input type="hidden" name="token" value="{}">
<button type="submit">Sign in to Fantasma</button>
</form>
"#,
        token.encode()
    );
    Ok((
        [
            (header::CACHE_CONTROL, NO_STORE),
            // The token is in this page's URL; keep it out of Referer headers sent elsewhere.
            // Not `no-referrer`: under it browsers send `Origin: null` with the form post.
            (
                header::REFERRER_POLICY,
                HeaderValue::from_static("same-origin"),
            ),
            (
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(
                    "default-src 'none'; form-action 'self'; frame-ancestors 'none'",
                ),
            ),
        ],
        Html(page),
    )
        .into_response())
}

#[utoipa::path(
    post,
    path = "/auth/email/verify",
    tag = "auth",
    request_body(content = MagicLink, content_type = "application/x-www-form-urlencoded"),
    responses(
        (status = 303, description = "Signed in; the session cookie is set", headers(("set-cookie" = String, description = "The session"))),
        (status = 400, description = "The link is invalid, used or expired", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "The form was posted from another site", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn sign_in(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<MagicLink>, FormRejection>,
) -> Result<Response, Problem> {
    if let Some(origin) = headers.get(header::ORIGIN)
        && origin.as_bytes() != state.public_url.origin().ascii_serialization().as_bytes()
    {
        return Err(Problem::new(StatusCode::FORBIDDEN).with_detail("cross-origin sign-in"));
    }
    let link = form
        .ok()
        .and_then(|Form(link)| Token::parse(&link.token))
        .ok_or_else(invalid_link)?;
    let session = Token::generate();
    state
        .db
        .sign_in_with_magic_link(&link.hash(), &session.hash(), SESSION_TTL)
        .await
        .map_err(|error| unavailable(&error))?
        .ok_or_else(invalid_link)?;
    let cookie = format!(
        "{SESSION_COOKIE}={}; Path=/; Max-Age={}; Secure; HttpOnly; SameSite=Lax",
        session.encode(),
        SESSION_TTL.as_secs()
    );
    let cookie = HeaderValue::from_str(&cookie).map_err(|error| unavailable(&error))?;
    Ok((
        [
            (header::SET_COOKIE, cookie),
            (header::CACHE_CONTROL, NO_STORE),
        ],
        Redirect::to("/account"),
    )
        .into_response())
}

#[utoipa::path(
    get,
    path = "/account",
    tag = "auth",
    responses(
        (status = 200, description = "The signed-in account", body = AccountView),
        (status = 401, description = "No valid session", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn account(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    let session = session_token(&headers).ok_or_else(unauthorized)?;
    let account = state
        .db
        .session_account(&session.hash())
        .await
        .map_err(|error| unavailable(&error))?
        .ok_or_else(unauthorized)?;
    Ok((
        [(header::CACHE_CONTROL, NO_STORE)],
        Json(AccountView::from(account)),
    )
        .into_response())
}

#[utoipa::path(
    post,
    path = "/auth/logout",
    tag = "auth",
    responses((status = 204, description = "Signed out; the session cookie is cleared"))
)]
pub async fn sign_out(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    if let Some(session) = session_token(&headers) {
        state
            .db
            .end_session(&session.hash())
            .await
            .map_err(|error| unavailable(&error))?;
    }
    let clear = format!("{SESSION_COOKIE}=; Path=/; Max-Age=0; Secure; HttpOnly; SameSite=Lax");
    let clear = HeaderValue::from_str(&clear).map_err(|error| unavailable(&error))?;
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, clear)]).into_response())
}

fn unauthorized() -> Problem {
    Problem::new(StatusCode::UNAUTHORIZED)
}

fn session_token(headers: &HeaderMap) -> Option<Token> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == SESSION_COOKIE)
        .and_then(|(_, value)| Token::parse(value))
}
