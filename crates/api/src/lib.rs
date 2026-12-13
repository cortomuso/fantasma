mod auth;
mod problem;
mod telemetry;

use std::fmt::Write as _;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{FromRef, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use fantasma_auth::Mailer;
use fantasma_store::Db;
use sha2::{Digest, Sha256};
use tower_http::compression::CompressionLayer;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use url::Url;
use utoipa::OpenApi;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

pub use auth::{MAGIC_LINK_COOLDOWN, MAGIC_LINK_TTL, SESSION_COOKIE, SESSION_TTL};
pub use problem::Problem;

#[derive(Debug, Clone)]
pub struct Config {
    pub request_timeout: Duration,
    /// Where browsers reach this server; sign-in links and origin checks derive from it.
    pub public_url: Url,
}

#[derive(Debug, Clone)]
struct AppState {
    db: Db,
    mailer: Arc<dyn Mailer>,
    public_url: Arc<Url>,
}

impl FromRef<AppState> for Db {
    fn from_ref(state: &AppState) -> Self {
        state.db.clone()
    }
}

#[derive(OpenApi)]
#[openapi(
    info(title = "Fantasma", description = "Portable fantacalcio leagues"),
    components(schemas(Problem))
)]
struct ApiDoc;

/// Every documented route; the served router and the spec are both split from it.
fn api() -> OpenApiRouter<AppState> {
    OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(healthz))
        .routes(routes!(readyz))
        .routes(routes!(spec))
        .routes(routes!(auth::send_magic_link))
        .routes(routes!(auth::confirm_magic_link, auth::sign_in))
        .routes(routes!(auth::sign_out))
        .routes(routes!(auth::account))
}

#[must_use]
pub fn openapi() -> utoipa::openapi::OpenApi {
    api().into_openapi()
}

pub fn router(db: Db, mailer: Arc<dyn Mailer>, config: &Config) -> Router {
    let state = AppState {
        db,
        mailer,
        public_url: Arc::new(config.public_url.clone()),
    };
    let histogram = telemetry::duration_histogram();
    let (routes, _) = api().split_for_parts();
    routes
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .with_state(state)
        .layer(CompressionLayer::new())
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            config.request_timeout,
        ))
        .layer(middleware::map_response(problem_for_bare_errors))
        .layer(PropagateRequestIdLayer::x_request_id())
        // Outside the timeout so requests that time out are measured too.
        .layer(middleware::from_fn(move |request, next| {
            telemetry::record_duration(histogram.clone(), request, next)
        }))
        .layer(TraceLayer::new_for_http().make_span_with(telemetry::span))
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
}

/// Middleware errors (timeouts, body limits) carry no body; give them one.
async fn problem_for_bare_errors(response: Response) -> Response {
    let status = response.status();
    let is_error = status.is_client_error() || status.is_server_error();
    if is_error && !response.headers().contains_key(header::CONTENT_TYPE) {
        return Problem::new(status).into_response();
    }
    response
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

struct Spec {
    body: Bytes,
    etag: HeaderValue,
}

static SPEC: LazyLock<Spec> = LazyLock::new(|| {
    let body = Bytes::from(openapi().to_json().unwrap_or_default());
    let mut etag = String::from("\"");
    for byte in &Sha256::digest(&body)[..16] {
        let _ = write!(etag, "{byte:02x}");
    }
    etag.push('"');
    Spec {
        body,
        etag: HeaderValue::from_str(&etag).unwrap_or(HeaderValue::from_static("\"\"")),
    }
});

/// The spec only changes with the binary, so caches may keep it briefly and revalidate by `ETag`.
const SPEC_CACHE_CONTROL: HeaderValue = HeaderValue::from_static("public, max-age=300");

#[utoipa::path(
    get,
    path = "/openapi.json",
    tag = "meta",
    responses(
        (status = 200, description = "This OpenAPI document", content_type = "application/json"),
        (status = 304, description = "The cached document is current")
    )
)]
async fn spec(headers: HeaderMap) -> Response {
    let spec = &*SPEC;
    let cache_headers = [
        (header::ETAG, spec.etag.clone()),
        (header::CACHE_CONTROL, SPEC_CACHE_CONTROL),
    ];
    if matches_etag(&headers, &spec.etag) {
        return (StatusCode::NOT_MODIFIED, cache_headers).into_response();
    }
    let content_type = [(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    )];
    (cache_headers, content_type, spec.body.clone()).into_response()
}

/// `If-None-Match` uses weak comparison (RFC 9110 §13.1.2).
fn matches_etag(headers: &HeaderMap, etag: &HeaderValue) -> bool {
    let Ok(etag) = etag.to_str() else {
        return false;
    };
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|tag| tag == "*" || tag.trim_start_matches("W/") == etag)
}

async fn not_found() -> Problem {
    Problem::new(StatusCode::NOT_FOUND)
}

async fn method_not_allowed() -> Problem {
    Problem::new(StatusCode::METHOD_NOT_ALLOWED)
}
