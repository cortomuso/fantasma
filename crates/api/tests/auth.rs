use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use fantasma_api::{Config, MAGIC_LINK_COOLDOWN, SESSION_COOKIE, router};
use fantasma_auth::{Mail, Mailer, Sending, Unconfigured};
use fantasma_store::Db;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;
use url::Url;

const ORIGIN: &str = "http://localhost:8080";

#[derive(Debug, Clone, Default)]
struct Outbox(Arc<Mutex<Vec<Mail>>>);

impl Outbox {
    fn sent(&self) -> Vec<Mail> {
        self.0.lock().expect("outbox").clone()
    }

    /// The token from the most recent link, as the recipient would read it.
    fn token(&self) -> String {
        let mail = self.sent().pop().expect("a mail was sent");
        let (_, rest) = mail.body.split_once("?token=").expect("a link");
        rest.chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect()
    }
}

impl Mailer for Outbox {
    fn send(&self, mail: Mail) -> Sending<'_> {
        self.0.lock().expect("outbox").push(mail);
        Box::pin(async { Ok(()) })
    }
}

/// A relay that accepts the connection and never answers.
#[derive(Debug)]
struct Hung;

impl Mailer for Hung {
    fn send(&self, _: Mail) -> Sending<'_> {
        Box::pin(std::future::pending())
    }
}

struct App {
    db: Db,
    outbox: Outbox,
}

impl App {
    fn new(pool: PgPool) -> Self {
        Self {
            db: Db::from_pool(pool),
            outbox: Outbox::default(),
        }
    }

    async fn send_with(&self, mailer: Arc<dyn Mailer>, request: Request<Body>) -> Response {
        let config = Config {
            request_timeout: Duration::from_secs(5),
            public_url: Url::parse(ORIGIN).expect("url"),
        };
        router(self.db.clone(), mailer, &config)
            .oneshot(request)
            .await
            .expect("response")
    }

    async fn send(&self, request: Request<Body>) -> Response {
        self.send_with(Arc::new(self.outbox.clone()), request).await
    }

    async fn request_link(&self, email: &str) -> Response {
        self.send(request_link(email)).await
    }

    async fn sign_in(&self, token: &str) -> Response {
        self.send(sign_in(token, Some(ORIGIN))).await
    }

    /// Requests and follows a link; returns the session cookie pair.
    async fn signed_in(&self, email: &str) -> String {
        assert_eq!(
            self.request_link(email).await.status(),
            StatusCode::ACCEPTED
        );
        let response = self.sign_in(&self.outbox.token()).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        session_cookie(&response).expect("session cookie")
    }

    async fn account(&self, cookie: Option<&str>) -> Response {
        let mut request = Request::get("/account");
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        self.send(request.body(Body::empty()).expect("request"))
            .await
    }
}

fn request_link(email: &str) -> Request<Body> {
    Request::post("/auth/email")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({ "email": email }).to_string(),
        ))
        .expect("request")
}

fn sign_in(token: &str, origin: Option<&str>) -> Request<Body> {
    let mut request = Request::post("/auth/email/verify")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(origin) = origin {
        request = request.header(header::ORIGIN, origin);
    }
    request
        .body(Body::from(format!("token={token}")))
        .expect("request")
}

fn session_cookie(response: &Response) -> Option<String> {
    let set_cookie = response.headers().get(header::SET_COOKIE)?.to_str().ok()?;
    let pair = set_cookie.split(';').next()?;
    pair.starts_with(&format!("{SESSION_COOKIE}="))
        .then(|| pair.to_owned())
}

async fn text(response: Response) -> String {
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .expect("body")
        .to_bytes();
    String::from_utf8(bytes.to_vec()).expect("utf-8")
}

async fn json(response: Response) -> serde_json::Value {
    serde_json::from_str(&text(response).await).expect("json")
}

async fn assert_problem(response: Response, status: StatusCode) -> serde_json::Value {
    assert_eq!(response.status(), status);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/problem+json"
    );
    let problem = json(response).await;
    assert_eq!(problem["status"], status.as_u16());
    problem
}

fn unreachable_db() -> Db {
    Db::from_pool(
        PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("postgres://nobody@127.0.0.1:1/nothing")
            .expect("lazy pool"),
    )
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn signs_in_with_an_emailed_link(pool: PgPool) {
    let app = App::new(pool);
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
    let app = App::new(pool);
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
    let app = App::new(pool);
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
    let app = App::new(pool);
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
async fn rejects_what_is_not_an_email(pool: PgPool) {
    let app = App::new(pool);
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
    let app = App::new(pool);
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
    let app = App::new(pool);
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
    let app = App::new(pool);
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
    let app = App::new(pool);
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
    let app = App::new(pool);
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
    let app = App::new(pool);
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

#[tokio::test]
async fn reports_an_unreachable_database() {
    let app = App {
        db: unreachable_db(),
        outbox: Outbox::default(),
    };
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
