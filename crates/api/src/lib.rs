mod problem;

use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use fantasma_store::Db;
use tower_http::compression::CompressionLayer;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use utoipa::OpenApi;

pub use problem::Problem;

#[derive(Debug, Clone)]
pub struct Config {
    pub request_timeout: Duration,
}

#[derive(OpenApi)]
#[openapi(
    info(title = "Fantasma", description = "Portable fantacalcio leagues"),
    paths(healthz, readyz),
    components(schemas(Problem))
)]
struct ApiDoc;

#[must_use]
pub fn openapi() -> utoipa::openapi::OpenApi {
    ApiDoc::openapi()
}

pub fn router(db: Db, config: &Config) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/openapi.json", get(spec))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .with_state(db)
        .layer(CompressionLayer::new())
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            config.request_timeout,
        ))
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(TraceLayer::new_for_http())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
}

#[utoipa::path(get, path = "/healthz", tag = "ops", responses((status = 204, description = "The process is up")))]
async fn healthz() -> StatusCode {
    StatusCode::NO_CONTENT
}

#[utoipa::path(
    get,
    path = "/readyz",
    tag = "ops",
    responses(
        (status = 204, description = "Ready to serve traffic"),
        (status = 503, description = "A dependency is unavailable", body = Problem, content_type = "application/problem+json")
    )
)]
async fn readyz(State(db): State<Db>) -> Result<StatusCode, Problem> {
    db.ping().await.map_err(|error| {
        tracing::warn!(%error, "not ready");
        Problem::new(StatusCode::SERVICE_UNAVAILABLE).with_detail("database unreachable")
    })?;
    Ok(StatusCode::NO_CONTENT)
}

async fn spec() -> impl IntoResponse {
    Json(openapi())
}

async fn not_found() -> Problem {
    Problem::new(StatusCode::NOT_FOUND)
}

async fn method_not_allowed() -> Problem {
    Problem::new(StatusCode::METHOD_NOT_ALLOWED)
}
