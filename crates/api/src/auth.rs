use std::time::Duration;

use axum::extract::rejection::{FormRejection, QueryRejection};
use axum::extract::{Form, FromRequest, Json, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{AppendHeaders, IntoResponse, Redirect, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fantasma_auth::{Email, Mail, Token};
use fantasma_store::Session;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use utoipa::{IntoParams, ToSchema};

use crate::pages::{continue_to, escape, page};
use crate::{AppState, Problem};

pub const MAGIC_LINK_TTL: Duration = Duration::from_mins(15);
/// One link per address per minute keeps a stranger from flooding an inbox.
pub const MAGIC_LINK_COOLDOWN: Duration = Duration::from_mins(1);
pub const SESSION_TTL: Duration = Duration::from_hours(30 * 24);
/// `__Host-` binds the cookie to this exact origin: Secure, no Domain, Path `/`.
pub const SESSION_COOKIE: &str = "__Host-session";
/// Set beside a new session for [`FRESH_SIGN_IN`]: while it lasts, a session the replica does not
/// show yet is looked up on the primary.
pub const FRESH_COOKIE: &str = "__Host-fresh";
/// Far longer than the [`REPLICA_WAIT`](fantasma_store::REPLICA_WAIT) a sign-in gives up after.
pub const FRESH_SIGN_IN: Duration = Duration::from_mins(5);

/// How recently the user must have signed in to change how they sign in or to delete the account,
/// so a session left open on a shared computer, or a stolen cookie, is not enough.
pub const RECENT_SIGN_IN: Duration = Duration::from_mins(10);
pub const NO_STORE: HeaderValue = HeaderValue::from_static("no-store");
/// Where sign-in may hand the browser back to: an authorization request it interrupted,
/// or the account page.
const RETURN_PREFIX: &str = "/oauth/authorize?";
pub const ACCOUNT_PAGE: &str = "/account";
pub const MAX_RETURN_LEN: usize = 4096;

#[derive(Debug, Deserialize, ToSchema)]
pub struct SignInRequest {
    /// Where to send the sign-in link. The account is created on first sign-in.
    #[schema(example = "mario.rossi@example.it")]
    email: String,
    /// Where to go after signing in: an authorization request starting with `/oauth/authorize?`,
    /// or `/account`.
    #[serde(default)]
    return_to: Option<String>,
}

#[derive(Debug, Deserialize, IntoParams, ToSchema)]
#[into_params(parameter_in = Query)]
pub struct MagicLink {
    /// The single-use token from the emailed link.
    token: String,
}

pub fn unavailable(error: &impl std::fmt::Display) -> Problem {
    tracing::error!(%error, "identity provider unavailable");
    Problem::new(StatusCode::SERVICE_UNAVAILABLE)
}

fn invalid_link() -> Problem {
    Problem::new(StatusCode::BAD_REQUEST)
        .with_detail("this sign-in link is invalid, used or expired")
}

pub fn is_return_to(path: &str) -> bool {
    path == ACCOUNT_PAGE
        || (path.starts_with(RETURN_PREFIX)
            && path.len() <= MAX_RETURN_LEN
            && !path.bytes().any(|byte| byte.is_ascii_control()))
}

/// The forms that sign in, by emailed link or by passkey, and come back to `return_to` afterwards.
/// Serve it with [`page_with_passkeys`](crate::pages::page_with_passkeys).
pub fn sign_in_form(heading: &str, return_to: &str) -> String {
    format!(
        "<h1>{}</h1>\n\
         <form method=\"post\" action=\"/auth/email\">\n\
         <label>Email <input type=\"email\" name=\"email\" autocomplete=\"email\" required></label>\n\
         <input type=\"hidden\" name=\"return_to\" value=\"{return_to}\">\n\
         <button type=\"submit\">Email me a sign-in link</button>\n</form>\n\
         <div data-passkey hidden>\n\
         <p>Or use a passkey you added to your account.</p>\n\
         <button type=\"button\" id=\"passkey-sign-in\" data-return-to=\"{return_to}\">Sign in with a passkey</button>\n\
         <p id=\"passkey-status\" role=\"status\"></p>\n</div>",
        escape(heading),
        return_to = escape(return_to)
    )
}

/// Whether a request came from our own pages. Browsers send `Origin` with every form POST;
/// requests without one are not from a browser, so they carry no ambient cookie to abuse.
pub fn same_origin(state: &AppState, headers: &HeaderMap) -> bool {
    headers.get(header::ORIGIN).is_none_or(|origin| {
        origin.as_bytes() == state.public_url.origin().ascii_serialization().as_bytes()
    })
}

/// Ties a form to the browser's session, to what it does and to what it acts on, so another
/// site can neither forge it nor replay it for something else. The session token is secret.
pub fn form_token(session: &Token, purpose: &str, subject: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"fantasma ");
    digest.update(purpose);
    digest.update(b"\0");
    digest.update(session.encode());
    digest.update(b"\0");
    digest.update(subject);
    URL_SAFE_NO_PAD.encode(digest.finalize())
}

/// Compares a submitted form token with the expected one in constant time.
pub fn same_token(expected: &str, submitted: &str) -> bool {
    expected.len() == submitted.len()
        && expected
            .bytes()
            .zip(submitted.bytes())
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            == 0
}

pub fn is_form(headers: &HeaderMap) -> bool {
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
            .with_detail("return_to must be an authorization request or /account"));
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
/// The page names the address, so someone handed another person's link sees whose it is
/// before signing in to an account that is not theirs.
#[utoipa::path(
    get,
    path = "/auth/email/verify",
    tag = "auth",
    params(MagicLink),
    responses(
        (status = 200, description = "A page that confirms the sign-in", content_type = "text/html"),
        (status = 400, description = "The link is malformed, used or expired", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn confirm_magic_link(
    State(state): State<AppState>,
    query: Result<Query<MagicLink>, QueryRejection>,
) -> Result<Response, Problem> {
    let token = query
        .ok()
        .and_then(|Query(link)| Token::parse(&link.token))
        .ok_or_else(invalid_link)?;
    let email = state
        .db
        .magic_link_email(&token.hash())
        .await
        .map_err(|error| unavailable(&error))?
        .ok_or_else(invalid_link)?;
    let form = format!(
        "<h1>Sign in as {}</h1>\n\
         <p>If this is not your address, close this page: someone may be trying to sign you in \
         to their account.</p>\n\
         <form method=\"post\" action=\"/auth/email/verify\">\n\
         <input type=\"hidden\" name=\"token\" value=\"{}\">\n\
         <button type=\"submit\">Sign in to Fantasma</button>\n</form>",
        escape(&email),
        token.encode()
    );
    Ok(page(StatusCode::OK, "Sign in to Fantasma", &form))
}

/// The button of the sign-in link's page: signs in and opens a session. A link works once.
#[utoipa::path(
    post,
    path = "/auth/email/verify",
    operation_id = "sign_in_with_magic_link",
    tag = "auth",
    request_body(content = MagicLink, content_type = "application/x-www-form-urlencoded"),
    responses(
        (status = 200, description = "Signed in; the session cookie is set and the page resumes the authorization request", content_type = "text/html", headers(("set-cookie" = String, description = "The session, and a cookie marking it new for five minutes"))),
        (status = 303, description = "Signed in with nothing to resume; the session cookie is set and the browser goes to /account", headers(("set-cookie" = String, description = "The session, and a cookie marking it new for five minutes"))),
        (status = 400, description = "The link is invalid, used or expired", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "The form was posted from another site", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn sign_in(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<MagicLink>, FormRejection>,
) -> Result<Response, Problem> {
    if !same_origin(&state, &headers) {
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
    let cookies = session_cookies(&session)?;
    let destination = sign_in.return_to.filter(|path| is_return_to(path));
    Ok(match destination.as_deref() {
        None | Some(ACCOUNT_PAGE) => (
            cookies,
            [(header::CACHE_CONTROL, NO_STORE)],
            Redirect::to(ACCOUNT_PAGE),
        )
            .into_response(),
        Some(request) => (cookies, continue_to(request)).into_response(),
    })
}

/// Ends this browser's session. Sessions on other devices stay.
#[utoipa::path(
    post,
    path = "/auth/logout",
    tag = "auth",
    responses(
        (status = 204, description = "Signed out; the session cookie is cleared"),
        (status = 303, description = "Form posts: signed out, and the browser goes to /account"),
        (status = 403, description = "The form was posted from another site", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "The sign-out could not be confirmed; retry", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn sign_out(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    if !same_origin(&state, &headers) {
        return Err(Problem::new(StatusCode::FORBIDDEN).with_detail("cross-origin sign-out"));
    }
    if let Some(session) = session_token(&headers) {
        state
            .db
            .end_session(&session.hash())
            .await
            .map_err(|error| unavailable(&error))?;
    }
    Ok(signed_out(&headers))
}

/// Ends every session of the signed-in account, on every device: what to do when a device is
/// lost or a session may have leaked. Passkeys and connected apps stay.
#[utoipa::path(
    post,
    path = "/auth/logout/all",
    tag = "auth",
    responses(
        (status = 204, description = "Every session of the account has ended; this browser's cookie is cleared"),
        (status = 303, description = "Form posts: signed out everywhere, and the browser goes to /account"),
        (status = 403, description = "The form was posted from another site", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "The sign-out could not be confirmed; retry", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn sign_out_everywhere(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    if !same_origin(&state, &headers) {
        return Err(Problem::new(StatusCode::FORBIDDEN).with_detail("cross-origin sign-out"));
    }
    if let (Some(current), Some(token)) =
        (session(&state, &headers).await?, session_token(&headers))
    {
        state
            .db
            .end_all_sessions(current.account.id, &token.hash())
            .await
            .map_err(|error| unavailable(&error))?;
    }
    Ok(signed_out(&headers))
}

fn signed_out(headers: &HeaderMap) -> Response {
    let clear = cleared_session_cookie();
    if is_form(headers) {
        return ([(header::SET_COOKIE, clear)], Redirect::to(ACCOUNT_PAGE)).into_response();
    }
    (StatusCode::NO_CONTENT, [(header::SET_COOKIE, clear)]).into_response()
}

/// The `Set-Cookie` value that makes the browser forget its session.
pub fn cleared_session_cookie() -> HeaderValue {
    HeaderValue::from_static("__Host-session=; Path=/; Max-Age=0; Secure; HttpOnly; SameSite=Lax")
}

/// The `Set-Cookie` headers that hand a new session to the browser, and mark it fresh.
pub fn session_cookies(
    session: &Token,
) -> Result<AppendHeaders<[(HeaderName, HeaderValue); 2]>, Problem> {
    let cookie = |name: &str, value: &str, max_age: Duration| {
        HeaderValue::from_str(&format!(
            "{name}={value}; Path=/; Max-Age={}; Secure; HttpOnly; SameSite=Lax",
            max_age.as_secs()
        ))
        .map_err(|error| unavailable(&error))
    };
    Ok(AppendHeaders([
        (
            header::SET_COOKIE,
            cookie(SESSION_COOKIE, &session.encode(), SESSION_TTL)?,
        ),
        (
            header::SET_COOKIE,
            cookie(FRESH_COOKIE, "1", FRESH_SIGN_IN)?,
        ),
    ]))
}

/// Whether `session` signed in within [`RECENT_SIGN_IN`].
pub fn is_recent(session: &Session) -> bool {
    session.age <= RECENT_SIGN_IN
}

/// The browser's session, if its cookie names a live one.
pub async fn session(state: &AppState, headers: &HeaderMap) -> Result<Option<Session>, Problem> {
    let Some(token) = session_token(headers) else {
        return Ok(None);
    };
    let found = if cookie(headers, FRESH_COOKIE).is_some() {
        state.db.fresh_session(&token.hash()).await
    } else {
        state.db.session(&token.hash()).await
    };
    found.map_err(|error| unavailable(&error))
}

pub fn session_token(headers: &HeaderMap) -> Option<Token> {
    cookie(headers, SESSION_COOKIE).and_then(Token::parse)
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(found, _)| *found == name)
        .map(|(_, value)| value)
}
