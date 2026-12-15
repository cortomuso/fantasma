#[path = "../tests/common/mod.rs"]
mod common;

use std::str::FromStr;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use divan::Bencher;
use fantasma_store::{Club, Competition, Db, Player, Position, Season, SeasonImport, Source};
use http_body_util::BodyExt;
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use time::{Date, Month};
use tokio::runtime::Runtime;
use tower::ServiceExt;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    divan::main();
}

struct App {
    runtime: Runtime,
    router: Router,
}

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

/// A Serie A season of `players` players, each with every field the source can give.
fn season(players: usize) -> SeasonImport {
    let positions = [
        Position::Goalkeeper,
        Position::Defender,
        Position::Midfielder,
        Position::Forward,
    ];
    SeasonImport {
        source: Source::Wikidata,
        competition: Competition {
            source_id: "Q15804".into(),
            name: "Serie A".into(),
        },
        season: Season {
            source_id: "Q2026".into(),
            name: "2026-27".into(),
            starts_on: Date::from_calendar_date(2026, Month::August, 22).expect("date"),
            ends_on: Date::from_calendar_date(2027, Month::May, 30).expect("date"),
        },
        clubs: vec![Club {
            source_id: "Q631".into(),
            name: "Inter".into(),
        }],
        players: (0..players)
            .map(|n| Player {
                source_id: format!("Q{}", 100_000_000 + n),
                name: format!("Giocatore Numero {n}"),
                date_of_birth: Some(Date::from_calendar_date(2000, Month::May, 19).expect("date")),
                position: Some(positions[n % positions.len()]),
            })
            .collect(),
    }
}

impl App {
    fn new() -> Self {
        let runtime = runtime();
        let pool = {
            let _guard = runtime.enter();
            PgPoolOptions::new()
                .connect_lazy("postgres://bench@127.0.0.1:1/bench")
                .expect("lazy pool")
        };
        Self::with_db(runtime, Db::from_pool(pool))
    }

    /// A router over a fresh `fantasma_bench` database on `DATABASE_URL`'s server, holding one
    /// season of `players` players.
    fn seeded(players: usize) -> Self {
        let runtime = runtime();
        let db = runtime.block_on(async {
            let url = std::env::var("DATABASE_URL")
                .expect("DATABASE_URL names a Postgres server; `just bench` starts one");
            let server = PgPool::connect(&url).await.expect("server");
            sqlx::raw_sql("DROP DATABASE IF EXISTS fantasma_bench WITH (FORCE)")
                .execute(&server)
                .await
                .expect("drop");
            sqlx::raw_sql("CREATE DATABASE fantasma_bench")
                .execute(&server)
                .await
                .expect("create");
            let options = PgConnectOptions::from_str(&url)
                .expect("url")
                .database("fantasma_bench");
            let pool = PgPoolOptions::new()
                .connect_with(options)
                .await
                .expect("bench database");
            let db = Db::from_pool(pool);
            db.migrate().await.expect("migrate");
            db.save_season(&season(players)).await.expect("seed");
            db
        });
        Self::with_db(runtime, db)
    }

    fn with_db(runtime: Runtime, db: Db) -> Self {
        let router = common::app(db, &common::config(Duration::from_secs(10)));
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

#[divan::bench]
fn players_page(bencher: Bencher) {
    let app = App::seeded(600);
    let request = || {
        Request::get("/v1/players?limit=100")
            .body(Body::empty())
            .expect("request")
    };
    let body = app
        .runtime
        .block_on(app.send(request()).into_body().collect())
        .expect("body")
        .to_bytes();
    let page: serde_json::Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(page["players"].as_array().map(Vec::len), Some(100));
    app.bench(bencher, request, StatusCode::OK);
}
