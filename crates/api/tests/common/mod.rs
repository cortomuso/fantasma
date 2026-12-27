//! The harness shared by the identity tests; each test binary uses a different part of it.
#![allow(dead_code)]

use std::pin::pin;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use fantasma_api::{Config, FRESH_COOKIE, Keys, Limits, SESSION_COOKIE, router};
use fantasma_auth::{Kek, Mail, Mailer, Sending, Unconfigured};
use fantasma_store::{Client, Db};
use sha2::{Digest, Sha256};
use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgPool};
use tokio::sync::{oneshot, watch};
use tower::ServiceExt;
use url::Url;
use uuid::Uuid;

pub const ORIGIN: &str = "http://localhost:8080";
pub const REDIRECT_URI: &str = "https://app.example/callback";
/// RFC 7636 appendix B.
pub const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
pub const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

/// A request timeout longer than any request that is not stuck takes.
pub const PATIENT: Duration = Duration::from_secs(30);

pub fn kek() -> Kek {
    Kek::parse(&URL_SAFE_NO_PAD.encode([42; 32])).expect("kek")
}

pub fn config(request_timeout: Duration) -> Config {
    Config {
        request_timeout,
        public_url: Url::parse(ORIGIN).expect("url"),
        stopping: watch::channel(false).1,
    }
}

/// A router that sends no mail and has no signing keys, for tests that never sign in.
pub fn app(db: Db, config: &Config) -> Router {
    router(
        db,
        Arc::new(Unconfigured),
        Keys::default(),
        Limits::default(),
        config,
    )
}

#[derive(Debug, Clone, Default)]
pub struct Outbox(Arc<Mutex<Vec<Mail>>>);

impl Outbox {
    pub fn sent(&self) -> Vec<Mail> {
        self.0.lock().expect("outbox").clone()
    }

    /// The token from the most recent link, as the recipient would read it.
    pub fn token(&self) -> String {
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

pub struct App {
    pub db: Db,
    pub outbox: Outbox,
    pub keys: Keys,
}

impl App {
    pub async fn new(pool: PgPool) -> Self {
        Self::with_db(Db::from_pool(pool)).await
    }

    /// An app whose replica never catches up: the same database, but its accounts and sessions
    /// are empty copies.
    pub async fn with_stalled_replica(pool: PgPool) -> Self {
        sqlx::raw_sql(
            "CREATE SCHEMA stalled;
             CREATE TABLE stalled.accounts (LIKE public.accounts);
             CREATE TABLE stalled.sessions (LIKE public.sessions);",
        )
        .execute(&pool)
        .await
        .expect("schema");
        let options = (*pool.connect_options())
            .clone()
            .options([("search_path", "stalled")]);
        let replica = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("replica");
        Self::with_db(Db::with_replica(pool, replica)).await
    }

    async fn with_db(db: Db) -> Self {
        let keys = Keys::default();
        keys.refresh(&db, &kek()).await.expect("keys");
        Self {
            db,
            outbox: Outbox::default(),
            keys,
        }
    }

    pub fn unreachable() -> Self {
        Self {
            db: Db::from_pool(
                PgPoolOptions::new()
                    .acquire_timeout(Duration::from_millis(200))
                    .connect_lazy("postgres://nobody@127.0.0.1:1/nothing")
                    .expect("lazy pool"),
            ),
            outbox: Outbox::default(),
            keys: Keys::default(),
        }
    }

    pub async fn send_with(&self, mailer: Arc<dyn Mailer>, request: Request<Body>) -> Response {
        self.router(mailer, Limits::default(), Duration::from_secs(5))
            .oneshot(request)
            .await
            .expect("response")
    }

    /// The answer to `request` from a server whose limits are `limits`.
    pub async fn send_within(
        &self,
        limits: &Limits,
        timeout: Duration,
        request: Request<Body>,
    ) -> Response {
        self.router(Arc::new(self.outbox.clone()), limits.clone(), timeout)
            .oneshot(request)
            .await
            .expect("response")
    }

    fn router(&self, mailer: Arc<dyn Mailer>, limits: Limits, timeout: Duration) -> Router {
        router(
            self.db.clone(),
            mailer,
            self.keys.clone(),
            limits,
            &config(timeout),
        )
    }

    pub async fn send(&self, request: Request<Body>) -> Response {
        self.send_with(Arc::new(self.outbox.clone()), request).await
    }

    /// The answer to `request` when it has to wait for a row of `table` and every one of them is
    /// deleted meanwhile.
    pub async fn send_as_it_goes(&self, table: &str, request: Request<Body>) -> Response {
        let mut deletion = self.db.write().begin().await.expect("begin");
        sqlx::query(AssertSqlSafe(format!("SELECT FROM {table} FOR UPDATE")))
            .execute(&mut *deletion)
            .await
            .expect("lock");
        let (response, ()) = tokio::join!(self.send(request), async {
            self.wait_for_a_lock_waiter().await;
            sqlx::query(AssertSqlSafe(format!("DELETE FROM {table}")))
                .execute(&mut *deletion)
                .await
                .expect("delete");
            deletion.commit().await.expect("commit");
        });
        response
    }

    /// The answer to `slow`. Asserts that another request is answered every little while until then.
    pub async fn send_among_others(&self, slow: Request<Body>) -> Response {
        let sent = Instant::now();
        let limits = Limits::default();
        let mut slow = pin!(self.send_within(&limits, PATIENT, slow));
        let mut last = sent;
        let mut longest = Duration::ZERO;
        loop {
            let other = async {
                tokio::time::sleep(Duration::from_millis(1)).await;
                self.get("/healthz", None).await
            };
            let response = tokio::select! {
                biased;
                response = &mut slow => Some(response),
                other = other => {
                    assert_eq!(other.status(), StatusCode::NO_CONTENT);
                    None
                }
            };
            longest = longest.max(last.elapsed());
            last = Instant::now();
            if let Some(response) = response {
                let total = sent.elapsed();
                assert!(
                    longest < total / 2,
                    "nothing was answered for {longest:?} of {total:?}"
                );
                return response;
            }
        }
    }

    async fn wait_for_a_lock_waiter(&self) {
        let waits = async {
            while sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(self.db.write())
            .await
            .expect("waiters")
                == 0
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), waits)
            .await
            .expect("the request waits for the deletion");
    }

    pub async fn get(&self, uri: &str, cookie: Option<&str>) -> Response {
        self.send(get(uri, cookie)).await
    }

    pub async fn request_link(&self, email: &str) -> Response {
        self.send(request_link(email)).await
    }

    pub async fn sign_in(&self, token: &str) -> Response {
        self.send(sign_in(token, Some(ORIGIN))).await
    }

    /// Requests and follows a link; returns the session cookie pair.
    pub async fn signed_in(&self, email: &str) -> String {
        assert_eq!(
            self.request_link(email).await.status(),
            StatusCode::ACCEPTED
        );
        let response = self.sign_in(&self.outbox.token()).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        session_cookie(&response).expect("session cookie")
    }

    pub async fn account(&self, cookie: Option<&str>) -> Response {
        self.get("/account", cookie).await
    }

    pub async fn account_grants(&self, cookie: &str) -> Response {
        self.get("/account/grants", Some(cookie)).await
    }

    pub async fn revoke_grant(&self, cookie: &str, client_id: &str) -> Response {
        self.send(
            Request::delete(format!("/account/grants/{client_id}"))
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .expect("request"),
        )
        .await
    }

    pub async fn public_client(&self) -> Client {
        self.db
            .create_client("web", "Fanta App", &[REDIRECT_URI.to_owned()], None)
            .await
            .expect("client")
    }
}

/// Starts a check that goes on until the returned sender is dropped, so no other gets its turn.
pub async fn take_the_turn(limits: &Limits) -> mpsc::Sender<()> {
    let (end, ended) = mpsc::channel::<()>();
    let (start, started) = oneshot::channel();
    let limits = limits.clone();
    tokio::spawn(async move {
        limits
            .check_in_turn(Uuid::nil(), move || {
                start.send(()).expect("a test waits for the start");
                ended.recv()
            })
            .await
    });
    started.await.expect("started");
    end
}

pub fn get(uri: &str, cookie: Option<&str>) -> Request<Body> {
    let mut request = Request::get(uri);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    request.body(Body::empty()).expect("request")
}

pub fn request_link(email: &str) -> Request<Body> {
    Request::post("/auth/email")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({ "email": email }).to_string(),
        ))
        .expect("request")
}

pub fn sign_in(token: &str, origin: Option<&str>) -> Request<Body> {
    let mut request = Request::post("/auth/email/verify")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(origin) = origin {
        request = request.header(header::ORIGIN, origin);
    }
    request
        .body(Body::from(format!("token={token}")))
        .expect("request")
}

pub fn form(uri: &str, body: &str) -> Request<Body> {
    Request::post(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body.to_owned()))
        .expect("request")
}

/// Authenticates `request` as a `client_secret_basic` client (RFC 6749 §2.3.1).
pub fn basic(mut request: Request<Body>, client_id: &str, secret: &str) -> Request<Body> {
    let credentials = STANDARD.encode(format!("{client_id}:{secret}"));
    request.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Basic {credentials}").parse().expect("header"),
    );
    request
}

pub fn session_cookie(response: &Response) -> Option<String> {
    let set_cookie = response.headers().get(header::SET_COOKIE)?.to_str().ok()?;
    let pair = set_cookie.split(';').next()?;
    pair.starts_with(&format!("{SESSION_COOKIE}="))
        .then(|| pair.to_owned())
}

/// Every cookie `response` set, as the browser sends them back.
pub fn cookies(response: &Response) -> String {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok()?.split(';').next())
        .collect::<Vec<_>>()
        .join("; ")
}

/// Asserts that `response` marks its sign-in fresh for five minutes, with a cookie that only
/// this origin's requests carry.
pub fn assert_marked_fresh(response: &Response) {
    let fresh = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with(&format!("{FRESH_COOKIE}=")))
        .expect("a fresh sign-in cookie");
    for attribute in [
        "Path=/",
        "Secure",
        "HttpOnly",
        "SameSite=Lax",
        "Max-Age=300",
    ] {
        assert!(fresh.contains(attribute), "{fresh}");
    }
}

pub fn location(response: &Response) -> Url {
    let location = response.headers()[header::LOCATION]
        .to_str()
        .expect("location");
    Url::parse(location)
        .or_else(|_| Url::parse(ORIGIN).expect("origin").join(location))
        .expect("url")
}

pub fn query(url: &Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
}

pub async fn text(response: Response) -> String {
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .expect("body")
        .to_bytes();
    String::from_utf8(bytes.to_vec()).expect("utf-8")
}

pub async fn json(response: Response) -> serde_json::Value {
    serde_json::from_str(&text(response).await).expect("json")
}

pub async fn assert_problem(response: Response, status: StatusCode) -> serde_json::Value {
    assert_eq!(response.status(), status);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/problem+json"
    );
    let problem = json(response).await;
    assert_eq!(problem["status"], status.as_u16());
    problem
}

/// The claims of a compact JWS, unverified.
pub fn claims(token: &str) -> serde_json::Value {
    let payload = token.split('.').nth(1).expect("payload");
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).expect("base64")).expect("json")
}

pub fn header(token: &str) -> serde_json::Value {
    let header = token.split('.').next().expect("header");
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).expect("base64")).expect("json")
}

pub fn challenge_for(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier))
}

pub fn authorize_uri(client: &Client, extra: &str) -> String {
    format!(
        "/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&scope=openid%20email\
         &state=xyz&nonce=n-0S6&code_challenge={CHALLENGE}&code_challenge_method=S256{extra}",
        client.id,
        url::form_urlencoded::byte_serialize(REDIRECT_URI.as_bytes()).collect::<String>(),
    )
}

pub fn token_request(client: &Client, code: &str, verifier: &str) -> String {
    format!(
        "grant_type=authorization_code&code={code}&redirect_uri={}&client_id={}&code_verifier={verifier}",
        url::form_urlencoded::byte_serialize(REDIRECT_URI.as_bytes()).collect::<String>(),
        client.id
    )
}

/// Signs in and runs the authorization request; returns the code from the callback.
pub async fn code(app: &App, client: &Client, cookie: &str) -> String {
    let response = authorize(app, &authorize_uri(client, ""), cookie).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    query(&location(&response), "code").expect("code")
}

/// The value of a form field on a page, unescaped.
pub fn field(html: &str, name: &str) -> String {
    html.split(&format!("name=\"{name}\" value=\""))
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_else(|| panic!("no {name} field in {html}"))
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Where a page that answers a form goes on to by itself, checking that its link goes there too.
pub async fn next_page(response: Response) -> String {
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let html = text(response).await;
    let between = |start: &str| {
        html.split(start)
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_else(|| panic!("no {start} in {html}"))
            .replace("&amp;", "&")
    };
    let next = between("http-equiv=\"refresh\" content=\"0;url=");
    assert_eq!(next, between("href=\""));
    assert!(next.starts_with("/oauth/authorize?"), "{next}");
    next
}

/// Answers a consent page the way the user would, with `decision`.
pub async fn decide(app: &App, consent_page: Response, cookie: &str, decision: &str) -> Response {
    let html = text(consent_page).await;
    let body = format!(
        "request={}&token={}&decision={decision}",
        url::form_urlencoded::byte_serialize(field(&html, "request").as_bytes())
            .collect::<String>(),
        field(&html, "token"),
    );
    let mut request = form("/oauth/consent", &body);
    request
        .headers_mut()
        .insert(header::COOKIE, cookie.parse().expect("cookie"));
    let next = next_page(app.send(request).await).await;
    app.get(&next, Some(cookie)).await
}

/// Runs an authorization request in the browser, allowing access if the consent page asks.
pub async fn authorize(app: &App, uri: &str, cookie: &str) -> Response {
    let response = app.get(uri, Some(cookie)).await;
    if response.status() == StatusCode::OK {
        return decide(app, response, cookie, "allow").await;
    }
    response
}

pub async fn tokens(app: &App, client: &Client) -> serde_json::Value {
    let cookie = app.signed_in("mario@example.it").await;
    let code = code(app, client, &cookie).await;
    let response = app
        .send(form(
            "/oauth/token",
            &token_request(client, &code, VERIFIER),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    json(response).await
}

/// An access token for `email` carrying `scope`, from the code flow with consent given.
pub async fn access_token(app: &App, client: &Client, email: &str, scope: &str) -> String {
    let cookie = app.signed_in(email).await;
    let uri = format!(
        "/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&scope={}\
         &state=xyz&code_challenge={CHALLENGE}&code_challenge_method=S256",
        client.id,
        url::form_urlencoded::byte_serialize(REDIRECT_URI.as_bytes()).collect::<String>(),
        url::form_urlencoded::byte_serialize(scope.as_bytes()).collect::<String>(),
    );
    let response = authorize(app, &uri, &cookie).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let code = query(&location(&response), "code").expect("code");
    let response = app
        .send(form(
            "/oauth/token",
            &token_request(client, &code, VERIFIER),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    json(response).await["access_token"]
        .as_str()
        .expect("access token")
        .to_owned()
}

pub async fn assert_oauth_error(response: Response, status: StatusCode, error: &str) {
    assert_eq!(response.status(), status);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(json(response).await["error"], error);
}
