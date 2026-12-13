use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use divan::Bencher;
use fantasma_api::{Config, Keys, Limits, router};
use fantasma_auth::Unconfigured;
use fantasma_store::Db;
use sqlx::postgres::PgPoolOptions;
use tokio::runtime::Runtime;
use tower::ServiceExt;
use url::Url;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    divan::main();
}

struct App {
    runtime: Runtime,
    router: Router,
}

impl App {
    fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let pool = {
            let _guard = runtime.enter();
            PgPoolOptions::new()
                .connect_lazy("postgres://bench@127.0.0.1:1/bench")
                .expect("lazy pool")
        };
        let router = router(
            Db::from_pool(pool),
            Arc::new(Unconfigured),
            Keys::default(),
            Limits::default(),
            &Config {
                request_timeout: Duration::from_secs(10),
                public_url: Url::parse("http://localhost:8080").expect("url"),
            },
        );
        Self { runtime, router }
    }

    fn bench(
        &self,
        bencher: Bencher,
        request: impl Fn() -> Request<Body> + Sync,
        expected: StatusCode,
    ) {
        let status = self.send(request()).status();
        assert_eq!(status, expected);
        bencher
            .with_inputs(request)
            .bench_local_values(|request| self.send(request));
    }

    fn send(&self, request: Request<Body>) -> axum::response::Response {
        self.runtime
            .block_on(self.router.clone().oneshot(request))
            .expect("infallible")
    }
}

#[divan::bench]
fn healthz(bencher: Bencher) {
    App::new().bench(
        bencher,
        || {
            Request::get("/healthz")
                .body(Body::empty())
                .expect("request")
        },
        StatusCode::NO_CONTENT,
    );
}

#[divan::bench]
fn healthz_with_request_id(bencher: Bencher) {
    App::new().bench(
        bencher,
        || {
            Request::get("/healthz")
                .header("x-request-id", "0b4a3f0e-6a8e-4f7e-9d1c-2f5b7c9e1a3d")
                .body(Body::empty())
                .expect("request")
        },
        StatusCode::NO_CONTENT,
    );
}

#[divan::bench]
fn healthz_accepting_compression(bencher: Bencher) {
    App::new().bench(
        bencher,
        || {
            Request::get("/healthz")
                .header(header::ACCEPT_ENCODING, "zstd, br, gzip")
                .body(Body::empty())
                .expect("request")
        },
        StatusCode::NO_CONTENT,
    );
}

#[divan::bench]
fn not_found(bencher: Bencher) {
    App::new().bench(
        bencher,
        || {
            Request::get("/leagues/unknown")
                .body(Body::empty())
                .expect("request")
        },
        StatusCode::NOT_FOUND,
    );
}
