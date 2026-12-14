use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use fantasma_store::{ExternalId, InvalidExternalId, Mapping};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::unavailable;
use crate::oidc::{bearer, challenge};
use crate::tokens::{ClientClaims, verify_client_token};
use crate::{AppState, Problem};

#[derive(Debug, Deserialize, ToSchema)]
pub struct NewMapping {
    /// The registry player the external id names.
    #[schema(value_type = String, format = "uuid")]
    player_id: Uuid,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MappingView {
    #[schema(example = "sportmonks")]
    namespace: String,
    #[schema(example = "123")]
    id: String,
    #[schema(value_type = String, format = "uuid")]
    player_id: Uuid,
}

impl MappingView {
    fn new(external_id: &ExternalId, player_id: Uuid) -> Self {
        Self {
            namespace: external_id.namespace().to_string(),
            id: external_id.id().to_owned(),
            player_id,
        }
    }
}

fn external_id(path: Result<Path<String>, PathRejection>) -> Result<ExternalId, Problem> {
    let bad_request = |detail: String| Problem::new(StatusCode::BAD_REQUEST).with_detail(detail);
    let Path(raw) = path.map_err(|rejection| bad_request(rejection.body_text()))?;
    raw.parse()
        .map_err(|error: InvalidExternalId| bad_request(error.to_string()))
}

/// The client a bearer client token speaks for. Tokens that act for a user never verify as one.
fn registry_writer(state: &AppState, headers: &HeaderMap) -> Result<ClientClaims, Response> {
    let token = bearer(headers).ok_or_else(|| challenge(None))?;
    let claims =
        verify_client_token(state, token).ok_or_else(|| challenge(Some("invalid_token")))?;
    state
        .limits
        .check_client(claims.sub)
        .map_err(IntoResponse::into_response)?;
    Ok(claims)
}

#[utoipa::path(
    get,
    path = "/v1/external-ids/{external_id}",
    operation_id = "read_external_id",
    tag = "registry",
    params(("external_id" = String, Path, description = "`namespace:id`, split at the first colon", example = "sportmonks:123")),
    responses(
        (status = 200, description = "The registry player the provider id names", body = MappingView),
        (status = 400, description = "Not a valid `namespace:id`", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "The id names no registry player", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn read(
    State(state): State<AppState>,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<MappingView>, Problem> {
    let external_id = external_id(path)?;
    let player_id = state
        .db
        .external_id_player(&external_id)
        .await
        .map_err(|error| unavailable(&error))?
        .ok_or_else(|| Problem::new(StatusCode::NOT_FOUND))?;
    Ok(Json(MappingView::new(&external_id, player_id)))
}

/// Points a provider id at a registry player, for every client to read. Idempotent.
#[utoipa::path(
    put,
    path = "/v1/external-ids/{external_id}",
    operation_id = "map_external_id",
    tag = "registry",
    security(("client_token" = ["registry:write"])),
    params(("external_id" = String, Path, description = "`namespace:id`, split at the first colon", example = "sportmonks:123")),
    request_body = NewMapping,
    responses(
        (status = 200, description = "The id was mapped already; it now names this player", body = MappingView),
        (status = 201, description = "Mapped", body = MappingView),
        (status = 400, description = "Not a valid `namespace:id`, or malformed JSON", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Missing, invalid or expired client token"),
        (status = 422, description = "No such registry player, or the body has no player id", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn map(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<NewMapping>, JsonRejection>,
) -> Result<Response, Response> {
    let writer = registry_writer(&state, &headers)?;
    let external_id = external_id(path)?;
    let Json(NewMapping { player_id }) = body
        .map_err(|rejection| Problem::new(rejection.status()).with_detail(rejection.body_text()))?;
    let mapping = state
        .db
        .map_external_id(&external_id, player_id, writer.sub)
        .await
        .map_err(|error| unavailable(&error))?;
    let status = match mapping {
        Mapping::Created => StatusCode::CREATED,
        Mapping::Replaced | Mapping::Unchanged => StatusCode::OK,
        Mapping::UnknownPlayer => {
            return Err(Problem::new(StatusCode::UNPROCESSABLE_ENTITY)
                .with_detail("no registry player has this id")
                .into());
        }
    };
    Ok((status, Json(MappingView::new(&external_id, player_id))).into_response())
}

/// Removes a mapping. Idempotent: an id that names no player is already where this leaves it.
#[utoipa::path(
    delete,
    path = "/v1/external-ids/{external_id}",
    operation_id = "unmap_external_id",
    tag = "registry",
    security(("client_token" = ["registry:write"])),
    params(("external_id" = String, Path, description = "`namespace:id`, split at the first colon", example = "sportmonks:123")),
    responses(
        (status = 204, description = "The id names no player now"),
        (status = 400, description = "Not a valid `namespace:id`", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Missing, invalid or expired client token")
    )
)]
pub async fn unmap(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
) -> Result<StatusCode, Response> {
    registry_writer(&state, &headers)?;
    let external_id = external_id(path)?;
    state
        .db
        .unmap_external_id(&external_id)
        .await
        .map_err(|error| unavailable(&error))?;
    Ok(StatusCode::NO_CONTENT)
}
