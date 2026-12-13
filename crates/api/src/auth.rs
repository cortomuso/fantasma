use std::time::Duration;

use axum::extract::rejection::{FormRejection, QueryRejection};
use axum::extract::{Form, FromRequest, Json, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use fantasma_auth::{Email, Mail, Token};
use fantasma_store::{Account, Session};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::pages::{escape, page};
use crate::{AppState, Problem};

pub const MAGIC_LINK_TTL: Duration = Duration::from_mins(15);
/// One link per address per minute keeps a stranger from flooding an inbox.
pub const MAGIC_LINK_COOLDOWN: Duration = Duration::from_mins(1);
pub const SESSION_TTL: Duration = Duration::from_hours(30 * 24);
/// `__Host-` binds the cookie to this exact origin: Secure, no Domain, Path `/`.
pub const SESSION_COOKIE: &str = "__Host-session";

const NO_STORE: HeaderValue = HeaderValue::from_static("no-store");
/// The only place sign-in may hand the browser back to: an authorization request it interrupted.
const RETURN_PREFIX: &str = "/oauth/authorize?";
pub const MAX_RETURN_LEN: usize = 4096;

#[derive(Debug, Deserialize, ToSchema)]
pub struct SignInRequest {
    /// Where to send the sign-in link. The account is created on first sign-in.
    #[schema(example = "mario.rossi@example.it")]
    email: String,
    /// The authorization request to resume after signing in; must start with `/oauth/authorize?`.
    #[serde(default)]
    return_to: Option<String>,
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

pub fn unavailable(error: &impl std::fmt::Display) -> Problem {
    tracing::error!(%error, "identity provider unavailable");
    Problem::new(StatusCode::SERVICE_UNAVAILABLE)
}

fn invalid_link() -> Problem {
    Problem::new(StatusCode::BAD_REQUEST)
        .with_detail("this sign-in link is invalid, used or expired")
}

fn is_return_to(path: &str) -> bool {
    path.starts_with(RETURN_PREFIX)
        && path.len() <= MAX_RETURN_LEN
        && !path.bytes().any(|byte| byte.is_ascii_control())
}

fn is_form(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/x-www-form-urlencoded"))
}

/// JSON clients get 202; the login page's form gets a page to read while the mail travels.
#[utoipa::path(
    post,
    path = "/auth/email",
    tag = "auth",
    request_body(content(
        (SignInRequest = "application/json"),
        (SignInRequest = "application/x-www-form-urlencoded")
    )),
    responses(
        (status = 200, description = "Form posts: a page saying the link is on its way", content_type = "text/html"),
        (status = 202, description = "If the address is valid, a sign-in link is on its way"),
        (status = 429, description = "Form posts: a link went to this address within the last minute", content_type = "text/html"),
        (status = 422, description = "Not an email address, or not a place to return to", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "Email delivery is unavailable", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn send_magic_link(State(state): State<AppState>, request: Request) -> Response {
    if !is_form(request.headers()) {
        return match request_magic_link(&state, request, false).await {
            Ok(Sent::Issued | Sent::CoolingDown) => StatusCode::ACCEPTED.into_response(),
            Err(problem) => problem.into_response(),
        };
    }
    match request_magic_link(&state, request, true).await {
        Ok(Sent::Issued) => page(
            StatusCode::OK,
            "Check your inbox",
            "<p>If the address is right, a sign-in link is on its way. Open it on any device to continue.</p>",
        ),
        // Saying so beats letting the user follow the earlier link, which resumes an earlier request.
        Ok(Sent::CoolingDown) => {
            let mut response = page(
                StatusCode::TOO_MANY_REQUESTS,
                "Check your inbox",
                "<p>A sign-in link went to this address less than a minute ago. \
                 Wait a minute and start again from the application to get a fresh one.</p>",
            );
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from(MAGIC_LINK_COOLDOWN.as_secs()),
            );
            response
        }
        Err(problem) => page(
            StatusCode::from_u16(problem.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            "Cannot send a sign-in link",
            &format!(
                "<p>{}</p>\n<p>Go back and try again.</p>",
                escape(problem.detail.as_deref().unwrap_or(problem.title))
            ),
        ),
    }
}

enum Sent {
    Issued,
    /// A link went to the address within the cooldown, so none was sent now.
    CoolingDown,
}

async fn request_magic_link(
    state: &AppState,
    request: Request,
    from_form: bool,
) -> Result<Sent, Problem> {
    let rejected = |status: StatusCode, body: String| Problem::new(status).with_detail(body);
    let request = if from_form {
        Form::<SignInRequest>::from_request(request, state)
            .await
            .map(|Form(request)| request)
            .map_err(|rejection| rejected(rejection.status(), rejection.body_text()))?
    } else {
        Json::<SignInRequest>::from_request(request, state)
            .await
            .map(|Json(request)| request)
            .map_err(|rejection| rejected(rejection.status(), rejection.body_text()))?
    };
    let email: Email = request
        .email
        .parse()
        .map_err(|error: fantasma_auth::InvalidEmail| {
            Problem::new(StatusCode::UNPROCESSABLE_ENTITY).with_detail(error.to_string())
        })?;
    let return_to = request.return_to.filter(|path| !path.is_empty());
    if return_to.as_deref().is_some_and(|path| !is_return_to(path)) {
        return Err(Problem::new(StatusCode::UNPROCESSABLE_ENTITY)
            .with_detail("return_to must be an authorization request"));
    }
    let token = Token::generate();
    let hash = token.hash();
    let issued = state
        .db
        .issue_magic_link(
            &hash,
            email.as_str(),
            return_to.as_deref(),
            MAGIC_LINK_TTL,
            MAGIC_LINK_COOLDOWN,
        )
        .await
        .map_err(|error| unavailable(&error))?;
    if !issued {
        return Ok(Sent::CoolingDown);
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
        Ok(Ok(())) => return Ok(Sent::Issued),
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
    let form = format!(
        "<form method=\"post\" action=\"/auth/email/verify\">\n\
         <input type=\"hidden\" name=\"token\" value=\"{}\">\n\
         <button type=\"submit\">Sign in to Fantasma</button>\n</form>",
        token.encode()
    );
    Ok(page(StatusCode::OK, "Sign in to Fantasma", &form))
}

#[utoipa::path(
    post,
    path = "/auth/email/verify",
    tag = "auth",
    request_body(content = MagicLink, content_type = "application/x-www-form-urlencoded"),
    responses(
        (status = 303, description = "Signed in; the session cookie is set and the browser resumes the authorization request, or goes to /account", headers(("set-cookie" = String, description = "The session"))),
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
    let sign_in = state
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
    let destination = sign_in
        .return_to
        .filter(|path| is_return_to(path))
        .unwrap_or_else(|| "/account".to_owned());
    Ok((
        [
            (header::SET_COOKIE, cookie),
            (header::CACHE_CONTROL, NO_STORE),
        ],
        Redirect::to(&destination),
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
    let session = session(&state, &headers)
        .await?
        .ok_or_else(|| Problem::new(StatusCode::UNAUTHORIZED))?;
    Ok((
        [(header::CACHE_CONTROL, NO_STORE)],
        Json(AccountView::from(session.account)),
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

/// The browser's session, if its cookie names a live one.
pub async fn session(state: &AppState, headers: &HeaderMap) -> Result<Option<Session>, Problem> {
    let Some(token) = session_token(headers) else {
        return Ok(None);
    };
    state
        .db
        .session(&token.hash())
        .await
        .map_err(|error| unavailable(&error))
}

pub fn session_token(headers: &HeaderMap) -> Option<Token> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == SESSION_COOKIE)
        .and_then(|(_, value)| Token::parse(value))
}
