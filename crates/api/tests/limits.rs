mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use common::{App, config, json};
use fantasma_api::{Limits, router};
use sqlx::PgPool;
use tower::ServiceExt;

/// One router for the whole test, so budgets carry over between requests.
fn server(app: &App, limits: Limits) -> Router {
    router(
        app.db.clone(),
        Arc::new(app.outbox.clone()),
        app.keys.clone(),
        limits,
        &config(Duration::from_secs(5)),
    )
}

async fn send(server: &Router, peer: Option<&str>, mut request: Request<Body>) -> Response {
    if let Some(peer) = peer {
        let addr: SocketAddr = peer.parse().expect("peer");
        request.extensions_mut().insert(ConnectInfo(addr));
    }
    server.clone().oneshot(request).await.expect("response")
}

fn request_link(n: usize) -> Request<Body> {
    Request::post("/auth/email")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({ "email": format!("player{n}@example.it") }).to_string(),
        ))
        .expect("request")
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn sign_in_emails_are_limited_per_address(pool: PgPool) {
    let app = App::new(pool).await;
    let server = server(&app, Limits::default());
    for n in 0..5 {
        let response = send(&server, Some("203.0.113.7:4000"), request_link(n)).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED, "request {n}");
    }
    let limited = send(&server, Some("203.0.113.7:4001"), request_link(5)).await;
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry: u64 = limited.headers()[header::RETRY_AFTER]
        .to_str()
        .expect("retry-after")
        .parse()
        .expect("seconds");
    assert!((300..=360).contains(&retry), "{retry}");
    assert_eq!(
        limited.headers()[header::CONTENT_TYPE],
        "application/problem+json"
    );
    assert_eq!(json(limited).await["status"], 429);
    assert_eq!(
        app.outbox.sent().len(),
        5,
        "the refused request sent nothing"
    );

    let elsewhere = send(&server, Some("198.51.100.2:4000"), request_link(6)).await;
    assert_eq!(elsewhere.status(), StatusCode::ACCEPTED);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn probes_and_metadata_are_never_limited(pool: PgPool) {
    let app = App::new(pool).await;
    let server = server(&app, Limits::default());
    for path in ["/healthz", "/.well-known/jwks.json"] {
        for _ in 0..400 {
            let request = Request::get(path).body(Body::empty()).expect("request");
            let response = send(&server, Some("203.0.113.7:4000"), request).await;
            assert!(
                response.status().is_success(),
                "{path}: {}",
                response.status()
            );
        }
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn behind_a_proxy_callers_are_told_apart_by_forwarded_address(pool: PgPool) {
    let app = App::new(pool).await;
    let server = server(&app, Limits::new(1));
    let proxied = |n: usize, forwarded: &str| {
        let mut request = request_link(n);
        request
            .headers_mut()
            .insert("x-forwarded-for", forwarded.parse().expect("header"));
        request
    };
    for n in 0..5 {
        let forged = format!("10.9.9.{n}, 203.0.113.7");
        let response = send(&server, Some("10.0.0.1:4000"), proxied(n, &forged)).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
    }
    let response = send(
        &server,
        Some("10.0.0.1:4000"),
        proxied(5, "1.2.3.4, 203.0.113.7"),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "forged entries left of the proxy's do not buy a new budget"
    );
    let other = send(&server, Some("10.0.0.1:4000"), proxied(6, "198.51.100.2")).await;
    assert_eq!(
        other.status(),
        StatusCode::ACCEPTED,
        "the proxy itself is not the caller"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_ipv6_subscriber_shares_one_budget(pool: PgPool) {
    let app = App::new(pool).await;
    let server = server(&app, Limits::default());
    for n in 0..5 {
        let peer = format!("[2001:db8:7:7::{n}]:4000");
        let response = send(&server, Some(&peer), request_link(n)).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
    }
    let rotated = send(
        &server,
        Some("[2001:db8:7:7:ffff::1]:4000"),
        request_link(5),
    )
    .await;
    assert_eq!(rotated.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn oversized_bodies_are_refused(pool: PgPool) {
    let app = App::new(pool).await;
    let server = server(&app, Limits::default());
    let huge = format!(r#"{{"email":"{}@example.it"}}"#, "a".repeat(100 * 1024));
    let request = Request::post("/auth/email")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(huge))
        .expect("request");
    let response = send(&server, None, request).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/problem+json"
    );

    let declared = Request::post("/auth/email")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, 100 * 1024)
        .body(Body::empty())
        .expect("request");
    let response = send(&server, None, declared).await;
    assert_eq!(
        response.status(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "refused before reading"
    );
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/problem+json"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn one_client_cannot_crowd_out_the_rest(pool: PgPool) {
    let app = App::new(pool).await;
    let server = server(&app, Limits::default());
    let client = app.public_client().await;
    let other = app.public_client().await;
    let token = |client_id: uuid::Uuid| {
        Request::post("/oauth/token")
            .header(header::ORIGIN, "https://app.example")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "grant_type=authorization_code&code=nope&client_id={client_id}"
            )))
            .expect("request")
    };
    // The budget refills at 100 a second while the requests go faster, so the burst runs out.
    let mut served = 0;
    let limited = loop {
        let response = send(&server, None, token(client.id)).await;
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            break response;
        }
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        served += 1;
        assert!(served < 10_000, "never limited");
    };
    assert!(served >= 1000, "the whole burst is served first: {served}");
    assert!(limited.headers().contains_key(header::RETRY_AFTER));
    assert_eq!(
        limited.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS],
        "etag,retry-after",
        "a web app can read how long to wait"
    );
    assert_eq!(json(limited).await["error"], "slow_down");
    let fine = send(&server, None, token(other.id)).await;
    assert_eq!(
        fine.status(),
        StatusCode::BAD_REQUEST,
        "other clients are unaffected"
    );
}
