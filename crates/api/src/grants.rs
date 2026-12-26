use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use fantasma_store::Grant;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::auth::{NO_STORE, session, unavailable};
use crate::{AppState, Problem};

pub const PAGE: i64 = 50;

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct GrantsQuery {
    /// The `next` value from the previous page.
    #[param(value_type = Option<String>, format = "uuid")]
    after: Option<Uuid>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct GrantView {
    #[schema(value_type = String, format = "uuid")]
    client_id: Uuid,
    client_name: String,
    scopes: Vec<String>,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    granted_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    updated_at: OffsetDateTime,
}

impl From<Grant> for GrantView {
    fn from(grant: Grant) -> Self {
        Self {
            client_id: grant.client_id,
            client_name: grant.client_name,
            scopes: grant.scopes,
            granted_at: grant.created_at,
            updated_at: grant.updated_at,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct GrantsPage {
    grants: Vec<GrantView>,
    /// Pass as `after` for the next page; absent on the last one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    next: Option<Uuid>,
}

async fn signed_in(state: &AppState, headers: &HeaderMap) -> Result<Uuid, Problem> {
    Ok(session(state, headers)
        .await?
        .ok_or_else(|| Problem::new(StatusCode::UNAUTHORIZED))?
        .account
        .id)
}

/// The applications the signed-in user has allowed, and what each may do.
#[utoipa::path(
    get,
    path = "/account/grants",
    operation_id = "list_grants",
    tag = "auth",
    params(GrantsQuery),
    responses(
        (status = 200, description = "A page of grants, ordered by client", body = GrantsPage),
        (status = 400, description = "`after` is not a client id", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid session", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<GrantsQuery>, QueryRejection>,
) -> Result<Response, Problem> {
    let Query(query) = query.map_err(|rejection| {
        Problem::new(StatusCode::BAD_REQUEST).with_detail(rejection.body_text())
    })?;
    let account_id = signed_in(&state, &headers).await?;
    let grants = state
        .db
        .grants(account_id, query.after, PAGE)
        .await
        .map_err(|error| unavailable(&error))?;
    let next = (grants.len() == usize::try_from(PAGE).unwrap_or(usize::MAX))
        .then(|| grants.last().map(|grant| grant.client_id))
        .flatten();
    Ok((
        [(header::CACHE_CONTROL, NO_STORE)],
        Json(GrantsPage {
            grants: grants.into_iter().map(GrantView::from).collect(),
            next,
        }),
    )
        .into_response())
}

/// Withdraws an application's access: its grant, refresh tokens and pending codes. Access tokens
/// it already holds lapse within 15 minutes. The next sign-in through it asks for consent again.
#[utoipa::path(
    delete,
    path = "/account/grants/{client_id}",
    operation_id = "revoke_grant",
    tag = "auth",
    params(("client_id" = String, Path, format = "uuid", description = "The application to cut off")),
    responses(
        (status = 204, description = "Access withdrawn"),
        (status = 401, description = "No valid session", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "The user has not allowed this application", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(client_id): Path<String>,
) -> Result<StatusCode, Problem> {
    let account_id = signed_in(&state, &headers).await?;
    let client_id = Uuid::parse_str(&client_id).map_err(|_| Problem::new(StatusCode::NOT_FOUND))?;
    let revoked = state
        .db
        .revoke_grant(account_id, client_id)
        .await
        .map_err(|error| unavailable(&error))?;
    if revoked {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(Problem::new(StatusCode::NOT_FOUND))
    }
}
