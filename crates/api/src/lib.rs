mod account;
mod auth;
mod changes;
mod competitions;
mod cups;
mod document;
mod following;
mod grants;
mod keys;
mod league_file;
mod leagues;
mod limits;
mod lineups;
mod oidc;
mod pages;
mod passkeys;
mod problem;
mod publishers;
mod registration;
mod registry;
mod results;
mod rules;
mod scopes;
mod scoring;
mod teams;
mod telemetry;
mod tokens;

use std::fmt::Write as _;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{FromRef, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use fantasma_auth::Mailer;
use fantasma_store::Db;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use url::Url;
use utoipa::OpenApi;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

pub use auth::{
    FRESH_COOKIE, MAGIC_LINK_COOLDOWN, MAGIC_LINK_TTL, RECENT_SIGN_IN, SESSION_COOKIE, SESSION_TTL,
};
pub use keys::{Keys, KeysError, ROTATION};
pub use league_file::{LeagueFile, league_schema};
pub use limits::Limits;
pub use oidc::CODE_TTL;
pub use passkeys::CEREMONY_TTL;
pub use problem::Problem;
pub use scopes::{CATALOG, Scope};
pub use scoring::start_scoring;
pub use tokens::{ACCESS_TOKEN_TTL, ID_TOKEN_TTL, REFRESH_ABSOLUTE, REFRESH_IDLE};

#[derive(Debug, Clone)]
pub struct Config {
    pub request_timeout: Duration,
    /// Where browsers reach this server; sign-in links, origin checks and the token issuer derive from it.
    pub public_url: Url,
    /// Turns true when this server is about to stop, so `/readyz` sends traffic elsewhere.
    pub stopping: watch::Receiver<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidPublicUrl {
    #[error("the public URL must be http or https")]
    Scheme,
    #[error("the public URL must be an origin with no path, query or credentials")]
    NotAnOrigin,
    #[error(
        "the public URL must be https unless it is loopback; browsers drop Secure cookies over http"
    )]
    Insecure,
}

impl Config {
    /// Links, the sign-in form and the `__Host-` session cookie all assume the server sits at the root of an origin.
    pub fn check_public_url(url: &Url) -> Result<(), InvalidPublicUrl> {
        let loopback = match url.host() {
            Some(url::Host::Domain(domain)) => domain == "localhost",
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        };
        match url.scheme() {
            "https" => {}
            "http" if loopback => {}
            "http" => return Err(InvalidPublicUrl::Insecure),
            _ => return Err(InvalidPublicUrl::Scheme),
        }
        if url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(InvalidPublicUrl::NotAnOrigin);
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct AppState {
    db: Db,
    mailer: Arc<dyn Mailer>,
    keys: Keys,
    limits: Limits,
    public_url: Arc<Url>,
    issuer: Arc<str>,
    discovery: Arc<(Bytes, HeaderValue)>,
    mail_timeout: Duration,
    webauthn: Option<Arc<webauthn_rs::Webauthn>>,
    stopping: watch::Receiver<bool>,
}

impl FromRef<AppState> for Db {
    fn from_ref(state: &AppState) -> Self {
        state.db.clone()
    }
}

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Fantasma",
        version = "1",
        description = "Portable fantacalcio leagues"
    ),
    components(schemas(Problem))
)]
struct ApiDoc;

/// Every documented route; the served router and the spec are both split from it.
fn api() -> OpenApiRouter<AppState> {
    OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(healthz))
        .routes(routes!(readyz))
        .routes(routes!(spec))
        .routes(routes!(registry::seasons))
        .routes(routes!(registry::season_clubs))
        .routes(routes!(registry::season_matchdays))
        .routes(routes!(registry::season_players))
        .routes(routes!(registry::club))
        .routes(routes!(registry::players))
        .routes(routes!(registry::player))
        .routes(routes!(leagues::create, leagues::list))
        .routes(routes!(leagues::read, leagues::update, leagues::delete))
        .routes(routes!(league_file::export))
        .routes(routes!(league_file::import::import))
        .routes(routes!(league_file::schema))
        .routes(routes!(changes::list))
        .routes(routes!(leagues::members))
        .routes(routes!(leagues::change_role, leagues::remove_member))
        .routes(routes!(leagues::transfer))
        .routes(routes!(leagues::create_invite, leagues::invites))
        .routes(routes!(leagues::create_seat_invite))
        .routes(routes!(leagues::revoke_invite))
        .routes(routes!(leagues::accept))
        .routes(routes!(leagues::add_season, leagues::seasons))
        .routes(routes!(rules::publish, rules::versions))
        .routes(routes!(rules::version))
        .routes(routes!(rules::for_matchday))
        .routes(routes!(rules::templates))
        .routes(routes!(teams::create, teams::list))
        .routes(routes!(teams::read))
        .routes(routes!(teams::buy))
        .routes(routes!(teams::release))
        .routes(routes!(teams::trade))
        .routes(routes!(lineups::submit, lineups::read))
        .routes(routes!(lineups::versions))
        .routes(routes!(lineups::for_matchday))
        .routes(routes!(publishers::create, publishers::list))
        .routes(routes!(publishers::publish))
        .routes(routes!(publishers::read_set))
        .routes(routes!(publishers::formulas))
        .routes(routes!(
            following::follow,
            following::unfollow,
            following::read
        ))
        .routes(routes!(following::fantavoti))
        .routes(routes!(results::request))
        .routes(routes!(results::run))
        .routes(routes!(results::matchday))
        .routes(routes!(results::standings))
        .routes(routes!(competitions::create, competitions::list))
        .routes(routes!(competitions::read, competitions::delete))
        .routes(routes!(competitions::rounds))
        .routes(routes!(competitions::replace_round))
        .routes(routes!(competitions::standings))
        .routes(routes!(auth::send_magic_link))
        .routes(routes!(auth::confirm_magic_link, auth::sign_in))
        .routes(routes!(auth::sign_out))
        .routes(routes!(auth::sign_out_everywhere))
        .routes(routes!(account::account, account::delete))
        .routes(routes!(account::export))
        .routes(routes!(account::delete_form))
        .routes(routes!(account::withdraw))
        .routes(routes!(passkeys::script))
        .routes(routes!(passkeys::sign_in_options))
        .routes(routes!(passkeys::sign_in))
        .routes(routes!(passkeys::list, passkeys::register))
        .routes(routes!(passkeys::register_options))
        .routes(routes!(passkeys::remove))
        .routes(routes!(passkeys::remove_form))
        .routes(routes!(grants::list))
        .routes(routes!(grants::revoke))
        .routes(routes!(oidc::authorize))
        .routes(routes!(oidc::consent))
        .routes(routes!(oidc::configuration))
        .routes(routes!(oidc::jwks))
        .routes(routes!(tokens::token))
        .routes(routes!(tokens::revoke))
        .routes(routes!(tokens::introspect))
        .routes(routes!(registration::register))
        .routes(routes!(
            registration::read,
            registration::update,
            registration::delete
        ))
        .routes(routes!(oidc::userinfo, oidc::userinfo_by_post))
}

/// Browser apps are public clients: they read metadata and trade codes for tokens cross-origin,
/// never with cookies. Everything else, the cookie endpoints above all, stays same-origin.
const CROSS_ORIGIN_PATHS: &[&str] = &[
    "/.well-known/openid-configuration",
    "/.well-known/jwks.json",
    "/oauth/token",
    "/oauth/revoke",
    "/oauth/userinfo",
];

/// Where the schema of the league file is served.
const LEAGUE_SCHEMA: &str = "/schemas/league/v1.json";
const LEAGUE_IMPORT: &str = "/v1/leagues/import";

/// Collections whose reads are public and use no cookies: the registry, the rules templates and
/// the schema of the league file.
/// Only those reads, and the preflights for them, are open to every origin this way.
const REGISTRY_READS: &[&str] = &[
    "/v1/seasons",
    "/v1/clubs",
    "/v1/players",
    "/v1/rules/templates",
    LEAGUE_SCHEMA,
];

fn registry_read(request: &axum::http::request::Parts) -> bool {
    let path = request.uri.path();
    let read = match request.method {
        Method::GET | Method::HEAD => true,
        Method::OPTIONS => request
            .headers
            .get(header::ACCESS_CONTROL_REQUEST_METHOD)
            .is_some_and(|method| method == "GET" || method == "HEAD"),
        _ => false,
    };
    read && REGISTRY_READS.iter().any(|collection| {
        path.strip_prefix(collection)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// Collections apps reach with a bearer token only, never a cookie, so any origin may call them.
const BEARER_ONLY: &[&str] = &["/v1/leagues", "/v1/invites", "/v1/publishers"];

fn bearer_only(path: &str) -> bool {
    BEARER_ONLY.iter().any(|collection| {
        path.strip_prefix(collection)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

fn cors() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|_, request| {
            CROSS_ORIGIN_PATHS.contains(&request.uri.path())
                || registry_read(request)
                || bearer_only(request.uri.path())
        }))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
        ])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::IF_NONE_MATCH,
        ])
        .expose_headers([header::ETAG, header::RETRY_AFTER])
        .max_age(Duration::from_hours(24))
}

#[must_use]
pub fn openapi() -> utoipa::openapi::OpenApi {
    let mut document = api().into_openapi();
    document::complete(&mut document);
    document
}

pub fn router(
    db: Db,
    mailer: Arc<dyn Mailer>,
    keys: Keys,
    limits: Limits,
    config: &Config,
) -> Router {
    let issuer: Arc<str> = config.public_url.as_str().trim_end_matches('/').into();
    let discovery = Bytes::from(oidc::discovery(&issuer).to_string());
    let state = AppState {
        db,
        mailer,
        keys,
        limits: limits.clone(),
        public_url: Arc::new(config.public_url.clone()),
        discovery: Arc::new((discovery.clone(), etag(&discovery))),
        issuer,
        mail_timeout: config.request_timeout / 2,
        webauthn: passkeys::relying_party(&config.public_url).map(Arc::new),
        stopping: config.stopping.clone(),
    };
    let https = config.public_url.scheme() == "https";
    let histogram = telemetry::duration_histogram();
    let (routes, _) = api().split_for_parts();
    routes
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .with_state(state)
        .layer(limits)
        .layer(CompressionLayer::new())
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            config.request_timeout,
        ))
        .layer(middleware::map_response(problem_for_bare_errors))
        .layer(middleware::map_response(move |response| {
            std::future::ready(security_headers(response, https))
        }))
        .layer(PropagateRequestIdLayer::x_request_id())
        // Outside the timeout so requests that time out are measured too.
        .layer(middleware::from_fn(move |request, next| {
            telemetry::record_duration(histogram.clone(), request, next)
        }))
        // Outside routing, so preflights are answered before any route sees an OPTIONS.
        .layer(cors())
        .layer(TraceLayer::new_for_http().make_span_with(telemetry::span))
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
}

/// A year of HTTPS-only, once a browser has seen us over HTTPS. Not `includeSubDomains`: other
/// hosts under the same domain are not ours to commit.
const HSTS: HeaderValue = HeaderValue::from_static("max-age=31536000");

/// Browsers must take content types at their word, and, behind an HTTPS public URL, never
/// downgrade to plain HTTP, where the `Secure` session cookie would not flow anyway.
fn security_headers(mut response: Response, https: bool) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if https {
        headers.insert(header::STRICT_TRANSPORT_SECURITY, HSTS);
    }
    response
}

/// Middleware errors (timeouts, body limits) and bare challenges carry no body; give them one,
/// keeping their headers (`WWW-Authenticate` above all).
async fn problem_for_bare_errors(response: Response) -> Response {
    let status = response.status();
    let is_error = status.is_client_error() || status.is_server_error();
    if is_error && !response.headers().contains_key(header::CONTENT_TYPE) {
        let (parts, _) = response.into_parts();
        let mut problem = Problem::new(status).into_response();
        for name in parts.headers.keys() {
            if problem.headers().contains_key(name) {
                continue;
            }
            for value in parts.headers.get_all(name) {
                problem.headers_mut().append(name, value.clone());
            }
        }
        return problem;
    }
    response
}

/// Whether the process is up. It does not ask the database.
#[utoipa::path(get, path = "/healthz", tag = "ops", responses((status = 204, description = "The process is up")))]
async fn healthz() -> StatusCode {
    StatusCode::NO_CONTENT
}

/// Whether the server can answer requests, database included.
#[utoipa::path(
    get,
    path = "/readyz",
    tag = "ops",
    responses(
        (status = 204, description = "Ready to serve traffic"),
        (status = 503, description = "A dependency is unavailable, or the server is stopping", body = Problem, content_type = "application/problem+json")
    )
)]
async fn readyz(
    State(AppState { db, stopping, .. }): State<AppState>,
) -> Result<StatusCode, Problem> {
    if *stopping.borrow() {
        return Err(
            Problem::new(StatusCode::SERVICE_UNAVAILABLE).with_detail("the server is stopping")
        );
    }
    db.ping().await.map_err(|error| {
        tracing::warn!(%error, "not ready");
        Problem::new(StatusCode::SERVICE_UNAVAILABLE).with_detail("database unreachable")
    })?;
    Ok(StatusCode::NO_CONTENT)
}

/// A strong `ETag` from the first 128 bits of the body's SHA-256.
fn etag(body: &[u8]) -> HeaderValue {
    let mut etag = String::from("\"");
    for byte in &Sha256::digest(body)[..16] {
        let _ = write!(etag, "{byte:02x}");
    }
    etag.push('"');
    HeaderValue::from_str(&etag).unwrap_or(HeaderValue::from_static("\"\""))
}

/// A JSON document served with its `ETag`, or 304 when the client's copy is current.
fn cached(
    headers: &HeaderMap,
    body: Bytes,
    etag: &HeaderValue,
    cache_control: HeaderValue,
) -> Response {
    let cache_headers = [
        (header::ETAG, etag.clone()),
        (header::CACHE_CONTROL, cache_control),
    ];
    if matches_etag(headers, etag) {
        return (StatusCode::NOT_MODIFIED, cache_headers).into_response();
    }
    let content_type = [(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    )];
    (cache_headers, content_type, body).into_response()
}

/// `view` as JSON with a strong `ETag`.
fn tagged(
    headers: &HeaderMap,
    view: &impl Serialize,
    cache_control: HeaderValue,
) -> Result<Response, Response> {
    let body = Bytes::from(serde_json::to_vec(view).map_err(|error| {
        tracing::error!(%error, "a response does not serialize");
        Problem::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_detail("cannot show this")
            .into_response()
    })?);
    let tag = etag(&body);
    Ok(cached(headers, body, &tag, cache_control))
}

static SPEC: LazyLock<(Bytes, HeaderValue)> = LazyLock::new(|| {
    let body = Bytes::from(openapi().to_json().unwrap_or_default());
    let etag = etag(&body);
    (body, etag)
});

/// The spec only changes with the binary, so caches may keep it briefly and revalidate by `ETag`.
const SPEC_CACHE_CONTROL: HeaderValue = HeaderValue::from_static("public, max-age=300");

/// This description of the API, for tools that generate clients.
#[utoipa::path(
    get,
    path = "/openapi.json",
    operation_id = "openapi",
    tag = "meta",
    responses(
        (status = 200, description = "This OpenAPI document", content_type = "application/json"),
        (status = 304, description = "The cached document is current")
    )
)]
async fn spec(headers: HeaderMap) -> Response {
    let (body, etag) = &*SPEC;
    cached(&headers, body.clone(), etag, SPEC_CACHE_CONTROL)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn check(url: &str) -> Result<(), InvalidPublicUrl> {
        Config::check_public_url(&Url::parse(url).expect("url"))
    }

    #[tokio::test]
    async fn bare_errors_keep_every_value_of_their_headers() {
        let mut bare = StatusCode::UNAUTHORIZED.into_response();
        for challenge in ["Bearer", "DPoP"] {
            bare.headers_mut().append(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static(challenge),
            );
        }
        let problem = problem_for_bare_errors(bare).await;
        assert_eq!(
            problem.headers()[header::CONTENT_TYPE],
            problem::CONTENT_TYPE
        );
        let challenges: Vec<_> = problem
            .headers()
            .get_all(header::WWW_AUTHENTICATE)
            .iter()
            .collect();
        assert_eq!(challenges, ["Bearer", "DPoP"]);
    }

    #[test]
    fn public_url_is_an_https_or_loopback_origin() {
        for url in [
            "https://fantasma.example",
            "https://fantasma.example:8443/",
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
        ] {
            assert_eq!(check(url), Ok(()), "{url}");
        }
        for (url, error) in [
            ("ftp://fantasma.example", InvalidPublicUrl::Scheme),
            ("http://fantasma.example", InvalidPublicUrl::Insecure),
            ("http://10.0.0.5:8080", InvalidPublicUrl::Insecure),
            (
                "https://example.com/fantasma/",
                InvalidPublicUrl::NotAnOrigin,
            ),
            (
                "https://fantasma.example/?a=b",
                InvalidPublicUrl::NotAnOrigin,
            ),
            (
                "https://fantasma.example/#top",
                InvalidPublicUrl::NotAnOrigin,
            ),
            (
                "https://user:pass@fantasma.example",
                InvalidPublicUrl::NotAnOrigin,
            ),
        ] {
            assert_eq!(check(url), Err(error), "{url}");
        }
    }
}
