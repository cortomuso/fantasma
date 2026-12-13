use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use fantasma_api::{Config, Keys, Limits, router};
use fantasma_auth::Unconfigured;
use fantasma_store::Db;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;
use url::Url;

fn config(request_timeout: Duration) -> Config {
    Config {
        request_timeout,
        public_url: Url::parse("http://localhost:8080").expect("url"),
    }
}

fn app(db: Db, config: &Config) -> Router {
    router(
        db,
        Arc::new(Unconfigured),
        Keys::default(),
        Limits::default(),
        config,
    )
}

async fn get(db: Db, path: &str) -> axum::response::Response {
    app(db, &config(Duration::from_secs(5)))
        .oneshot(Request::get(path).body(Body::empty()).expect("request"))
        .await
        .expect("response")
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn healthz_is_always_ok(pool: PgPool) {
    let response = get(Db::from_pool(pool), "/healthz").await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(response.headers().contains_key("x-request-id"));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn readyz_is_ok_with_database(pool: PgPool) {
    let response = get(Db::from_pool(pool), "/readyz").await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn readyz_is_unavailable_without_database() {
    let pool = PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(200))
        .connect_lazy("postgres://nobody@127.0.0.1:1/nothing")
        .expect("lazy pool");
    let response = get(Db::from_pool(pool), "/readyz").await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

async fn body(response: axum::response::Response) -> serde_json::Value {
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .expect("body")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("json")
}

#[tokio::test]
async fn readyz_explains_unavailability_as_a_problem() {
    let pool = PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(200))
        .connect_lazy("postgres://nobody@127.0.0.1:1/nothing")
        .expect("lazy pool");
    let response = get(Db::from_pool(pool), "/readyz").await;
    assert_eq!(
        response.headers()["content-type"],
        "application/problem+json"
    );
    assert_eq!(
        body(response).await,
        serde_json::json!({
            "type": "about:blank",
            "title": "Service Unavailable",
            "status": 503,
            "detail": "database unreachable"
        })
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn unknown_routes_are_problems(pool: PgPool) {
    let response = get(Db::from_pool(pool), "/nope").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response.headers()["content-type"],
        "application/problem+json"
    );
    assert_eq!(body(response).await["title"], "Not Found");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn wrong_methods_are_problems(pool: PgPool) {
    let response = app(Db::from_pool(pool), &config(Duration::from_secs(5)))
        .oneshot(
            Request::post("/healthz")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(body(response).await["status"], 405);
}

#[tokio::test]
async fn timeouts_are_problems() {
    // Accepts connections but never answers the Postgres handshake.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let address = silent.local_addr().expect("address");
    let pool = PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(30))
        .connect_lazy(&format!("postgres://nobody@{address}/nothing"))
        .expect("lazy pool");
    let config = config(Duration::from_millis(50));
    let response = app(Db::from_pool(pool), &config)
        .oneshot(
            Request::get("/readyz")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    assert!(response.headers().contains_key("x-request-id"));
    assert_eq!(
        response.headers()["content-type"],
        "application/problem+json"
    );
    assert_eq!(body(response).await["status"], 408);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn serves_its_openapi_spec(pool: PgPool) {
    let response = get(Db::from_pool(pool), "/openapi.json").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    assert!(response.headers().contains_key("cache-control"));
    let etag = response.headers()["etag"]
        .to_str()
        .expect("etag")
        .to_owned();
    assert!(etag.starts_with('"') && etag.ends_with('"'), "strong etag");
    assert_eq!(body(response).await["info"]["title"], "Fantasma");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn openapi_spec_revalidates_by_etag(pool: PgPool) {
    let db = Db::from_pool(pool);
    let etag = get(db.clone(), "/openapi.json").await.headers()["etag"].clone();
    for if_none_match in [
        etag.to_str().expect("etag").to_owned(),
        "\"stale\", W/".to_owned() + etag.to_str().expect("etag"),
    ] {
        let response = app(db.clone(), &config(Duration::from_secs(5)))
            .oneshot(
                Request::get("/openapi.json")
                    .header("if-none-match", &if_none_match)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(
            response.status(),
            StatusCode::NOT_MODIFIED,
            "{if_none_match}"
        );
        assert_eq!(response.headers()["etag"], etag);
    }
    let response = app(db, &config(Duration::from_secs(5)))
        .oneshot(
            Request::get("/openapi.json")
                .header("if-none-match", "\"stale\"")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
}
