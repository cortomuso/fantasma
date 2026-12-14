use std::fmt::Write as _;

use axum::extract::rejection::{FormRejection, QueryRejection};
use axum::extract::{Form, Json, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use fantasma_auth::Token;
use fantasma_store::{Account, Grant, Session};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::auth::{
    ACCOUNT_PAGE, NO_STORE, form_token, same_origin, same_token, session, session_token,
    sign_in_form, unavailable,
};
use crate::grants::PAGE;
use crate::pages::{escape, page};
use crate::{AppState, Problem, scopes};

/// What a withdraw button acts on; its token is bound to this and the client.
const WITHDRAW: &str = "withdraw";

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

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AccountQuery {
    /// Pages only: the client id the previous page of connected apps ended at.
    #[param(value_type = Option<String>, format = "uuid")]
    after: Option<Uuid>,
}

/// Browsers ask for HTML first; API clients ask for JSON or anything.
fn wants_html(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/html"))
}

/// The signed-in account as JSON, or for browsers a page to manage it.
#[utoipa::path(
    get,
    path = "/account",
    tag = "auth",
    params(AccountQuery),
    responses(
        (status = 200, description = "The signed-in account; browsers asking for `text/html` get a page listing connected apps, or a sign-in form when signed out", content(
            (AccountView = "application/json"),
            (String = "text/html")
        )),
        (status = 400, description = "`after` is not a client id", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid session", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn account(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<AccountQuery>, QueryRejection>,
) -> Result<Response, Problem> {
    let Query(query) = query.map_err(|rejection| {
        Problem::new(StatusCode::BAD_REQUEST).with_detail(rejection.body_text())
    })?;
    let current = session(&state, &headers).await?;
    if !wants_html(&headers) {
        let session = current.ok_or_else(|| Problem::new(StatusCode::UNAUTHORIZED))?;
        return Ok((
            [(header::CACHE_CONTROL, NO_STORE)],
            Json(AccountView::from(session.account)),
        )
            .into_response());
    }
    let (Some(session), Some(token)) = (current, session_token(&headers)) else {
        return Ok(page(
            StatusCode::OK,
            "Sign in to Fantasma",
            &sign_in_form("Sign in to Fantasma", ACCOUNT_PAGE),
        ));
    };
    let grants = state
        .db
        .grants(session.account.id, query.after, PAGE)
        .await
        .map_err(|error| unavailable(&error))?;
    Ok(account_page(&session, &token, &grants))
}

fn account_page(session: &Session, token: &Token, grants: &[Grant]) -> Response {
    let mut body = format!(
        "<h1>Your Fantasma account</h1>\n\
         <p>Signed in as {}.</p>\n\
         <form method=\"post\" action=\"/auth/logout\">\n\
         <button type=\"submit\">Sign out</button>\n</form>\n\
         <h2>Connected apps</h2>\n",
        escape(&session.account.email)
    );
    if grants.is_empty() {
        body.push_str("<p>No application can use your account.</p>\n");
    } else {
        body.push_str("<ul>\n");
        for grant in grants {
            let allowed: Vec<&str> = grant
                .scopes
                .iter()
                .filter_map(|name| scopes::find(name))
                .map(|scope| scope.description)
                .collect();
            let client_id = grant.client_id.to_string();
            let _ = write!(
                body,
                "<li>\n<h3>{name}</h3>\n<p>Allowed since {since}: {allowed}.</p>\n\
                 <form method=\"post\" action=\"/account/apps/withdraw\">\n\
                 <input type=\"hidden\" name=\"client_id\" value=\"{client_id}\">\n\
                 <input type=\"hidden\" name=\"token\" value=\"{token}\">\n\
                 <button type=\"submit\">Withdraw access</button>\n</form>\n</li>\n",
                name = escape(&grant.client_name),
                since = grant.created_at.date(),
                allowed = escape(&allowed.join(", ")),
                token = form_token(token, WITHDRAW, &client_id),
            );
        }
        body.push_str("</ul>\n");
    }
    if grants.len() == usize::try_from(PAGE).unwrap_or(usize::MAX)
        && let Some(last) = grants.last()
    {
        let _ = writeln!(
            body,
            "<p><a href=\"/account?after={}\">More apps</a></p>",
            last.client_id
        );
    }
    page(StatusCode::OK, "Your Fantasma account", &body)
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct WithdrawForm {
    /// The application to cut off.
    #[schema(format = "uuid")]
    client_id: String,
    /// The anti-forgery token the account page carried.
    token: String,
}

/// The account page's withdraw button: what `DELETE /account/grants/{client_id}` does, for a form.
#[utoipa::path(
    post,
    path = "/account/apps/withdraw",
    tag = "auth",
    request_body(content = WithdrawForm, content_type = "application/x-www-form-urlencoded"),
    responses(
        (status = 303, description = "Access withdrawn, or there was none; back to /account"),
        (status = 403, description = "Posted from another site or without this browser's session", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn withdraw(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<WithdrawForm>, FormRejection>,
) -> Result<Response, Problem> {
    let forbidden = || {
        Problem::new(StatusCode::FORBIDDEN)
            .with_detail("withdrawals must come from this browser's account page")
    };
    if !same_origin(&state, &headers) {
        return Err(forbidden());
    }
    let Ok(Form(form)) = form else {
        return Err(forbidden());
    };
    let token = session_token(&headers).ok_or_else(forbidden)?;
    if !same_token(&form_token(&token, WITHDRAW, &form.client_id), &form.token) {
        return Err(forbidden());
    }
    let session = session(&state, &headers).await?.ok_or_else(forbidden)?;
    if let Ok(client_id) = Uuid::parse_str(&form.client_id) {
        state
            .db
            .revoke_grant(session.account.id, client_id)
            .await
            .map_err(|error| unavailable(&error))?;
    }
    Ok((
        [(header::CACHE_CONTROL, NO_STORE)],
        Redirect::to(ACCOUNT_PAGE),
    )
        .into_response())
}
