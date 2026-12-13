use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use fantasma_api::{Config, router};
use fantasma_store::Db;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

const CONFIG: Config = Config {
    request_timeout: Duration::from_secs(5),
};

async fn get(db: Db, path: &str) -> axum::response::Response {
    router(db, &CONFIG)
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
    let response = router(Db::from_pool(pool), &CONFIG)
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

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn serves_its_openapi_spec(pool: PgPool) {
    let response = get(Db::from_pool(pool), "/openapi.json").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body(response).await["info"]["title"], "Fantasma");
}
