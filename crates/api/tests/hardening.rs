mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{App, ORIGIN, assert_problem, form, location, text};
use fantasma_api::{Keys, Limits, router};
use fantasma_auth::Unconfigured;
use sqlx::PgPool;
use tower::ServiceExt;

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_link_page_says_whose_account_it_opens(pool: PgPool) {
    let app = App::new(pool).await;
    app.request_link("mario@example.it").await;
    let token = app.outbox.token();
    let page = app
        .get(&format!("/auth/email/verify?token={token}"), None)
        .await;
    assert_eq!(page.status(), StatusCode::OK);
    let html = text(page).await;
    assert!(
        html.contains("<h1>Sign in as mario@example.it</h1>"),
        "{html}"
    );

    // A used link is refused before the user is asked anything.
    assert_eq!(app.sign_in(&token).await.status(), StatusCode::SEE_OTHER);
    assert_problem(
        app.get(&format!("/auth/email/verify?token={token}"), None)
            .await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    // So is one that never existed.
    assert_problem(
        app.get(
            &format!("/auth/email/verify?token={}", "A".repeat(43)),
            None,
        )
        .await,
        StatusCode::BAD_REQUEST,
    )
    .await;
}

fn logout_all(cookie: Option<&str>, origin: &str, as_form: bool) -> Request<Body> {
    let mut request = if as_form {
        form("/auth/logout/all", "")
    } else {
        Request::post("/auth/logout/all")
            .body(Body::empty())
            .expect("request")
    };
    let headers = request.headers_mut();
    headers.insert(header::ORIGIN, origin.parse().expect("origin"));
    if let Some(cookie) = cookie {
        headers.insert(header::COOKIE, cookie.parse().expect("cookie"));
    }
    request
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn signing_out_everywhere_ends_every_session_of_the_account(pool: PgPool) {
    let app = App::new(pool).await;
    let phone = app.signed_in("mario@example.it").await;
    let laptop = app.signed_in("mario@example.it").await;
    let luigi = app.signed_in("luigi@example.it").await;

    assert_problem(
        app.send(logout_all(Some(&phone), "https://evil.example", false))
            .await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(app.account(Some(&laptop)).await.status(), StatusCode::OK);

    let response = app.send(logout_all(Some(&phone), ORIGIN, false)).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(
        response.headers()[header::SET_COOKIE]
            .to_str()
            .expect("cookie")
            .contains("Max-Age=0")
    );
    for session in [&phone, &laptop] {
        assert_problem(app.account(Some(session)).await, StatusCode::UNAUTHORIZED).await;
    }
    assert_eq!(app.account(Some(&luigi)).await.status(), StatusCode::OK);

    // The account page's button, and a browser with no session left.
    let response = app.send(logout_all(Some(&luigi), ORIGIN, true)).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response).path(), "/account");
    assert_problem(app.account(Some(&luigi)).await, StatusCode::UNAUTHORIZED).await;
    let response = app.send(logout_all(None, ORIGIN, false)).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_account_page_offers_to_sign_out_everywhere(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let response = app
        .send(
            Request::get("/account")
                .header(header::ACCEPT, "text/html")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert!(text(response).await.contains("action=\"/auth/logout/all\""));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn every_response_forbids_sniffing(pool: PgPool) {
    let app = App::new(pool).await;
    for uri in ["/healthz", "/nowhere", "/account", "/passkeys.js"] {
        let response = app.get(uri, None).await;
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff",
            "{uri}"
        );
        // A loopback http public URL cannot promise HTTPS.
        assert!(
            !response
                .headers()
                .contains_key(header::STRICT_TRANSPORT_SECURITY),
            "{uri}"
        );
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_https_public_url_pins_browsers_to_https(pool: PgPool) {
    let mut config = common::config(Duration::from_secs(5));
    config.public_url = url::Url::parse("https://fantasma.example").expect("url");
    let app = router(
        fantasma_store::Db::from_pool(pool),
        Arc::new(Unconfigured),
        Keys::default(),
        Limits::default(),
        &config,
    );
    for uri in ["/healthz", "/nowhere"] {
        let response = app
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).expect("request"))
            .await
            .expect("response");
        assert_eq!(
            response.headers()[header::STRICT_TRANSPORT_SECURITY],
            "max-age=31536000",
            "{uri}"
        );
    }
}
