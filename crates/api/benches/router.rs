use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use divan::Bencher;
use fantasma_api::{Config, router};
use fantasma_store::Db;
use sqlx::postgres::PgPoolOptions;
use tokio::runtime::Runtime;
use tower::ServiceExt;

fn main() {
    divan::main();
}

fn app(runtime: &Runtime) -> Router {
    let _guard = runtime.enter();
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://bench@127.0.0.1:1/bench")
        .expect("lazy pool");
    router(
        Db::from_pool(pool),
        &Config {
            request_timeout: Duration::from_secs(5),
        },
    )
}

#[divan::bench]
fn healthz(bencher: Bencher) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let app = app(&runtime);
    bencher.bench_local(|| {
        runtime
            .block_on(
                app.clone().oneshot(
                    Request::get("/healthz")
                        .body(Body::empty())
                        .expect("request"),
                ),
            )
            .expect("response")
    });
}
