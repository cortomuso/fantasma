mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{
    App, ORIGIN, assert_marked_fresh, assert_problem, cookies, form, json, request_link,
    session_cookie, sign_in, text,
};
use fantasma_api::{MAGIC_LINK_COOLDOWN, SESSION_COOKIE};
use fantasma_auth::{Mail, Mailer, Sending, Unconfigured};
use sqlx::PgPool;

/// A relay that accepts the connection and never answers.
#[derive(Debug)]
struct Hung;

impl Mailer for Hung {
    fn send(&self, _: Mail) -> Sending<'_> {
        Box::pin(std::future::pending())
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn signs_in_with_an_emailed_link(pool: PgPool) {
    let app = App::new(pool).await;
    let response = app.request_link("  Mario.Rossi@Example.IT").await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);

    let sent = app.outbox.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to.as_str(), "mario.rossi@example.it");
    assert!(
        sent[0]
            .body
            .contains(&format!("{ORIGIN}/auth/email/verify?token=")),
        "{}",
        sent[0].body
    );
    let token = app.outbox.token();
    assert_eq!(token.len(), 43);

    let page = app
        .send(
            Request::get(format!("/auth/email/verify?token={token}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(page.status(), StatusCode::OK);
    assert_eq!(page.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(page.headers()[header::REFERRER_POLICY], "same-origin");
    assert!(
        page.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .expect("csp")
            .contains("form-action 'self'")
    );
    let html = text(page).await;
    assert!(
        html.contains(r#"<form method="post" action="/auth/email/verify">"#),
        "{html}"
    );
    assert!(html.contains(&format!(r#"value="{token}""#)), "{html}");

    let response = app.sign_in(&token).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/account");
    let set_cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .expect("cookie")
        .to_owned();
    for attribute in [
        "Path=/",
        "Secure",
        "HttpOnly",
        "SameSite=Lax",
        "Max-Age=2592000",
    ] {
        assert!(set_cookie.contains(attribute), "{set_cookie}");
    }
    let cookie = session_cookie(&response).expect("session cookie");

    let response = app.account(Some(&format!("theme=dark; {cookie}"))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let account = json(response).await;
    assert_eq!(account["email"], "mario.rossi@example.it");
    assert_eq!(account["id"].as_str().expect("id").len(), 36);
    assert!(
        account["created_at"]
            .as_str()
            .expect("timestamp")
            .contains('T')
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_link_works_once(pool: PgPool) {
    let app = App::new(pool).await;
    app.request_link("mario@example.it").await;
    let token = app.outbox.token();
    assert_eq!(app.sign_in(&token).await.status(), StatusCode::SEE_OTHER);
    let problem = assert_problem(app.sign_in(&token).await, StatusCode::BAD_REQUEST).await;
    assert_eq!(
        problem["detail"],
        "this sign-in link is invalid, used or expired"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn signing_in_again_reaches_the_same_account(pool: PgPool) {
    let app = App::new(pool).await;
    let first = app.signed_in("mario@example.it").await;
    sqlx::query("UPDATE magic_links SET created_at = created_at - make_interval(secs => $1)")
        .bind(MAGIC_LINK_COOLDOWN.as_secs_f64())
        .execute(app.db.write())
        .await
        .expect("age");
    let second = app.signed_in("MARIO@example.it").await;
    assert_ne!(first, second, "each sign-in opens its own session");
    let first = json(app.account(Some(&first)).await).await;
    let second = json(app.account(Some(&second)).await).await;
    assert_eq!(first["id"], second["id"]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn repeated_requests_send_one_link_per_cooldown(pool: PgPool) {
    let app = App::new(pool).await;
    assert_eq!(
        app.request_link("mario@example.it").await.status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(
        app.request_link("mario@example.it").await.status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(app.outbox.sent().len(), 1);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_login_form_says_when_a_link_was_just_sent(pool: PgPool) {
    let app = App::new(pool).await;
    let first = app
        .send(form("/auth/email", "email=mario%40example.it"))
        .await;
    assert_eq!(first.status(), StatusCode::OK);
    let again = app
        .send(form("/auth/email", "email=mario%40example.it"))
        .await;
    assert_eq!(again.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        again.headers()[header::RETRY_AFTER],
        MAGIC_LINK_COOLDOWN.as_secs().to_string().as_str()
    );
    assert!(text(again).await.contains("less than a minute ago"));
    assert_eq!(app.outbox.sent().len(), 1);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_login_form_gets_errors_as_pages(pool: PgPool) {
    let app = App::new(pool).await;
    for (body, status, message) in [
        (
            "email=mario",
            StatusCode::UNPROCESSABLE_ENTITY,
            "not a valid email address",
        ),
        ("nothing=here", StatusCode::UNPROCESSABLE_ENTITY, "email"),
        (
            "email=mario%40example.it&return_to=%2Faccount%2Fgrants",
            StatusCode::UNPROCESSABLE_ENTITY,
            "return_to must be an authorization request",
        ),
    ] {
        let response = app.send(form("/auth/email", body)).await;
        assert_eq!(response.status(), status, "{body}");
        assert!(
            response.headers()[header::CONTENT_TYPE]
                .to_str()
                .expect("content type")
                .starts_with("text/html"),
            "{body}"
        );
        assert!(text(response).await.contains(message), "{body}");
    }
    let response = app
        .send_with(
            Arc::new(Unconfigured),
            form("/auth/email", "email=mario%40example.it"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(text(response).await.contains("Go back and try again"));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn rejects_what_is_not_an_email(pool: PgPool) {
    let app = App::new(pool).await;
    let problem = assert_problem(
        app.request_link("mario").await,
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    assert_eq!(problem["detail"], "not a valid email address");

    let response = app
        .send(
            Request::post("/auth/email")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{"))
                .expect("request"),
        )
        .await;
    assert_problem(response, StatusCode::BAD_REQUEST).await;

    let response = app
        .send(
            Request::post("/auth/email")
                .body(Body::from("email=mario@example.it"))
                .expect("request"),
        )
        .await;
    assert_problem(response, StatusCode::UNSUPPORTED_MEDIA_TYPE).await;
    assert_eq!(app.outbox.sent(), []);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn failed_delivery_is_reported_and_can_be_retried(pool: PgPool) {
    let app = App::new(pool).await;
    let response = app
        .send_with(Arc::new(Unconfigured), request_link("mario@example.it"))
        .await;
    assert_problem(response, StatusCode::SERVICE_UNAVAILABLE).await;

    assert_eq!(
        app.request_link("mario@example.it").await.status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(
        app.outbox.sent().len(),
        1,
        "the failed attempt does not start a cooldown"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_hung_relay_is_reported_before_the_request_times_out(pool: PgPool) {
    let app = App::new(pool).await;
    let response = app
        .send_with(Arc::new(Hung), request_link("mario@example.it"))
        .await;
    assert_problem(response, StatusCode::SERVICE_UNAVAILABLE).await;

    assert_eq!(
        app.request_link("mario@example.it").await.status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(
        app.outbox.sent().len(),
        1,
        "the abandoned attempt does not start a cooldown"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn refuses_sign_ins_posted_from_other_sites(pool: PgPool) {
    let app = App::new(pool).await;
    app.request_link("mario@example.it").await;
    let token = app.outbox.token();
    for origin in ["https://evil.example", "null", "http://localhost:8081"] {
        let response = app.send(sign_in(&token, Some(origin))).await;
        assert_problem(response, StatusCode::FORBIDDEN).await;
    }
    let response = app.send(sign_in(&token, None)).await;
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "the link survives refused attempts"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn rejects_malformed_links(pool: PgPool) {
    let app = App::new(pool).await;
    for uri in [
        "/auth/email/verify",
        "/auth/email/verify?token=short",
        "/auth/email/verify?token=%3Cscript%3E",
    ] {
        let response = app
            .send(Request::get(uri).body(Body::empty()).expect("request"))
            .await;
        assert_problem(response, StatusCode::BAD_REQUEST).await;
    }
    assert_problem(app.sign_in("short").await, StatusCode::BAD_REQUEST).await;
    assert_problem(app.sign_in(&"A".repeat(43)).await, StatusCode::BAD_REQUEST).await;
    let response = app
        .send(
            Request::post("/auth/email/verify")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_problem(response, StatusCode::BAD_REQUEST).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_account_needs_a_valid_session(pool: PgPool) {
    let app = App::new(pool).await;
    assert_problem(app.account(None).await, StatusCode::UNAUTHORIZED).await;
    assert_problem(
        app.account(Some(&format!("{SESSION_COOKIE}=garbage")))
            .await,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    let forged = format!("{SESSION_COOKIE}={}", "A".repeat(43));
    assert_problem(app.account(Some(&forged)).await, StatusCode::UNAUTHORIZED).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn signing_out_ends_the_session(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let logout = || {
        Request::post("/auth/logout")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .expect("request")
    };
    let response = app.send(logout()).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let cleared = response.headers()[header::SET_COOKIE]
        .to_str()
        .expect("cookie");
    assert!(
        cleared.starts_with(&format!("{SESSION_COOKIE}=;")) && cleared.contains("Max-Age=0"),
        "{cleared}"
    );
    assert_problem(app.account(Some(&cookie)).await, StatusCode::UNAUTHORIZED).await;

    assert_eq!(app.send(logout()).await.status(), StatusCode::NO_CONTENT);
    let anonymous = Request::post("/auth/logout")
        .body(Body::empty())
        .expect("request");
    assert_eq!(app.send(anonymous).await.status(), StatusCode::NO_CONTENT);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_new_session_works_before_the_replica_has_it(pool: PgPool) {
    let app = App::with_stalled_replica(pool).await;
    app.request_link("mario@example.it").await;
    let response = app.sign_in(&app.outbox.token()).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_marked_fresh(&response);
    let browser = cookies(&response);
    let session = session_cookie(&response).expect("session cookie");

    let account = app.account(Some(&browser)).await;
    assert_eq!(account.status(), StatusCode::OK);
    assert_eq!(json(account).await["email"], "mario@example.it");
    // A session cookie alone still reads only the replica.
    assert_problem(app.account(Some(&session)).await, StatusCode::UNAUTHORIZED).await;

    let logout = Request::post("/auth/logout")
        .header(header::COOKIE, &browser)
        .body(Body::empty())
        .expect("request");
    assert_eq!(app.send(logout).await.status(), StatusCode::NO_CONTENT);
    assert_problem(app.account(Some(&browser)).await, StatusCode::UNAUTHORIZED).await;
}

#[tokio::test]
async fn reports_an_unreachable_database() {
    let app = App::unreachable();
    let cookie = format!("{SESSION_COOKIE}={}", "A".repeat(43));
    assert_problem(
        app.request_link("mario@example.it").await,
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_problem(
        app.sign_in(&"A".repeat(43)).await,
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_problem(
        app.account(Some(&cookie)).await,
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    let logout = Request::post("/auth/logout")
        .header(header::COOKIE, &cookie)
        .body(Body::empty())
        .expect("request");
    assert_problem(app.send(logout).await, StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(app.outbox.sent(), []);
}
