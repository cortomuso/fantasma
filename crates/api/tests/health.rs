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
