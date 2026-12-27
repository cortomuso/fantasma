mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use common::{App, ORIGIN, REDIRECT_URI, assert_problem, field, form, json, location, text};
use fantasma_api::SESSION_COOKIE;
use sqlx::PgPool;
use uuid::Uuid;

async fn page(app: &App, uri: &str, cookie: Option<&str>) -> Response {
    let mut request = Request::get(uri).header(header::ACCEPT, "text/html,*/*;q=0.8");
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    app.send(request.body(Body::empty()).expect("request"))
        .await
}

fn post(uri: &str, body: &str, cookie: Option<&str>, origin: Option<&str>) -> Request<Body> {
    let mut request = form(uri, body);
    if let Some(cookie) = cookie {
        request
            .headers_mut()
            .insert(header::COOKIE, cookie.parse().expect("cookie"));
    }
    if let Some(origin) = origin {
        request
            .headers_mut()
            .insert(header::ORIGIN, origin.parse().expect("origin"));
    }
    request
}

async fn account_id(app: &App, cookie: &str) -> Uuid {
    let account = json(app.account(Some(cookie)).await).await;
    Uuid::parse_str(account["id"].as_str().expect("id")).expect("uuid")
}

async fn connect(app: &App, account_id: Uuid, name: &str) -> Uuid {
    let client = app
        .db
        .create_client("web", name, &[REDIRECT_URI.to_owned()], None)
        .await
        .expect("client");
    app.db
        .save_grant(
            account_id,
            client.id,
            &["openid".to_owned(), "leagues:read".to_owned()],
        )
        .await
        .expect("grant")
        .expect("account and client exist");
    client.id
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_signed_out_browser_signs_in_from_the_account_page(pool: PgPool) {
    let app = App::new(pool).await;
    let response = page(&app, "/account", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let html = text(response).await;
    assert_eq!(field(&html, "return_to"), "/account");

    let response = app
        .send(form(
            "/auth/email",
            "email=mario%40example.it&return_to=%2Faccount",
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = app.sign_in(&app.outbox.token()).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response).path(), "/account");

    for elsewhere in [
        "/account/grants",
        "/accounts",
        "https://evil.example/account",
    ] {
        let response = app
            .send(form(
                "/auth/email",
                &format!(
                    "email=luigi%40example.it&return_to={}",
                    url::form_urlencoded::byte_serialize(elsewhere.as_bytes()).collect::<String>()
                ),
            ))
            .await;
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{elsewhere}"
        );
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn api_clients_still_get_json(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let response = app.account(Some(&cookie)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    assert_eq!(json(response).await["email"], "mario@example.it");
    assert_problem(
        app.get("/account?after=nope", Some(&cookie)).await,
        StatusCode::BAD_REQUEST,
    )
    .await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_page_lists_connected_apps_and_withdraws_them(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let html = text(page(&app, "/account", Some(&cookie)).await).await;
    assert!(html.contains("mario@example.it"), "{html}");
    assert!(
        html.contains("No application can use your account."),
        "{html}"
    );

    let account_id = account_id(&app, &cookie).await;
    let client_id = connect(&app, account_id, "<b>Fanta</b> & Co").await;
    let response = page(&app, "/account", Some(&cookie)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_SECURITY_POLICY],
        "default-src 'none'; script-src 'self'; connect-src 'self'; form-action 'self'; \
         frame-ancestors 'none'"
    );
    let html = text(response).await;
    assert!(html.contains("&lt;b&gt;Fanta&lt;/b&gt; &amp; Co"), "{html}");
    assert!(!html.contains("<b>Fanta"), "{html}");
    assert!(
        html.contains("See your leagues, teams and lineups"),
        "{html}"
    );
    assert_eq!(field(&html, "client_id"), client_id.to_string());

    let body = format!("client_id={client_id}&token={}", field(&html, "token"));
    let response = app
        .send(post(
            "/account/apps/withdraw",
            &body,
            Some(&cookie),
            Some(ORIGIN),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response).path(), "/account");
    assert_eq!(
        app.db
            .granted_scopes(account_id, client_id)
            .await
            .expect("grant"),
        None
    );
    // Withdrawing twice, as a double click would, lands on the page again.
    let response = app
        .send(post(
            "/account/apps/withdraw",
            &body,
            Some(&cookie),
            Some(ORIGIN),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn refuses_forged_withdrawals(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let account_id = account_id(&app, &cookie).await;
    let client_id = connect(&app, account_id, "Fanta App").await;
    let other = connect(&app, account_id, "Other App").await;
    let html = text(page(&app, "/account", Some(&cookie)).await).await;
    let token = html
        .split(&format!("value=\"{client_id}\">"))
        .nth(1)
        .map(|rest| field(rest, "token"))
        .expect("token");
    let luigi = app.signed_in("luigi@example.it").await;

    for (body, cookie, origin) in [
        // From another site.
        (
            format!("client_id={client_id}&token={token}"),
            Some(cookie.as_str()),
            Some("https://evil.example"),
        ),
        // Without the browser's session.
        (
            format!("client_id={client_id}&token={token}"),
            None,
            Some(ORIGIN),
        ),
        // With another user's session.
        (
            format!("client_id={client_id}&token={token}"),
            Some(luigi.as_str()),
            Some(ORIGIN),
        ),
        // A token for one app replayed against another.
        (
            format!("client_id={other}&token={token}"),
            Some(cookie.as_str()),
            Some(ORIGIN),
        ),
        (
            format!("client_id={client_id}&token="),
            Some(cookie.as_str()),
            Some(ORIGIN),
        ),
        (
            format!("client_id={client_id}"),
            Some(cookie.as_str()),
            Some(ORIGIN),
        ),
    ] {
        let response = app
            .send(post("/account/apps/withdraw", &body, cookie, origin))
            .await;
        assert_problem(response, StatusCode::FORBIDDEN).await;
    }
    for client in [client_id, other] {
        assert!(
            app.db
                .granted_scopes(account_id, client)
                .await
                .expect("grant")
                .is_some()
        );
    }

    // A form for a session that has since ended no longer works.
    app.send(post("/auth/logout", "", Some(&cookie), Some(ORIGIN)))
        .await;
    let response = app
        .send(post(
            "/account/apps/withdraw",
            &format!("client_id={client_id}&token={token}"),
            Some(&cookie),
            Some(ORIGIN),
        ))
        .await;
    assert_problem(response, StatusCode::FORBIDDEN).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_page_pages_through_apps(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let account_id = account_id(&app, &cookie).await;
    let mut clients = Vec::new();
    for n in 0..51 {
        clients.push(connect(&app, account_id, &format!("App {n}")).await);
    }
    clients.sort();
    let html = text(page(&app, "/account", Some(&cookie)).await).await;
    assert_eq!(html.matches("Withdraw access").count(), 50);
    let more = format!("/account?after={}", clients[49]);
    assert!(html.contains(&format!("href=\"{more}\"")), "{html}");
    let html = text(page(&app, &more, Some(&cookie)).await).await;
    assert_eq!(html.matches("Withdraw access").count(), 1);
    assert!(!html.contains("More apps"), "{html}");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_sign_out_button_ends_the_session(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let html = text(page(&app, "/account", Some(&cookie)).await).await;
    assert!(html.contains("action=\"/auth/logout\""), "{html}");

    let response = app
        .send(post(
            "/auth/logout",
            "",
            Some(&cookie),
            Some("https://evil.example"),
        ))
        .await;
    assert_problem(response, StatusCode::FORBIDDEN).await;
    assert_eq!(app.account(Some(&cookie)).await.status(), StatusCode::OK);

    let response = app
        .send(post("/auth/logout", "", Some(&cookie), Some(ORIGIN)))
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response).path(), "/account");
    assert!(
        response.headers()[header::SET_COOKIE]
            .to_str()
            .expect("cookie")
            .starts_with(&format!("{SESSION_COOKIE}=;"))
    );
    assert_eq!(
        app.account(Some(&cookie)).await.status(),
        StatusCode::UNAUTHORIZED
    );
}
