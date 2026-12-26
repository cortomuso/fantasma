mod common;

use axum::http::{StatusCode, header};
use axum::response::Response;
use common::{
    App, ORIGIN, REDIRECT_URI, VERIFIER, assert_problem, authorize_uri, decide, field, form, json,
    location, query, text, token_request,
};
use fantasma_store::Client;
use sqlx::PgPool;

const LEAGUES: &str = "scope=openid%20leagues:read%20offline_access";

fn consent_post(
    request: &str,
    token: &str,
    decision: &str,
    cookie: Option<&str>,
) -> axum::http::Request<axum::body::Body> {
    let body = format!(
        "request={}&token={token}&decision={decision}",
        url::form_urlencoded::byte_serialize(request.as_bytes()).collect::<String>()
    );
    let mut post = form("/oauth/consent", &body);
    if let Some(cookie) = cookie {
        post.headers_mut()
            .insert(header::COOKIE, cookie.parse().expect("cookie"));
    }
    post
}

/// Allows what the consent page `html` asks.
fn allow(html: &str, cookie: &str) -> axum::http::Request<axum::body::Body> {
    consent_post(
        &field(html, "request"),
        &field(html, "token"),
        "allow",
        Some(cookie),
    )
}

fn assert_code(response: &Response) -> String {
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let callback = location(response);
    assert!(callback.as_str().starts_with(REDIRECT_URI), "{callback}");
    query(&callback, "code").expect("code")
}

async fn consent_page(app: &App, client: &Client, cookie: &str, scope: &str) -> Response {
    let uri = authorize_uri(client, "").replace("scope=openid%20email", scope);
    let response = app.get(&uri, Some(cookie)).await;
    assert_eq!(response.status(), StatusCode::OK, "consent is asked");
    response
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn asks_once_and_remembers(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;

    let page = consent_page(&app, &client, &cookie, LEAGUES).await;
    assert_eq!(page.headers()[header::CACHE_CONTROL], "no-store");
    assert!(
        page.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .expect("csp")
            .contains("frame-ancestors 'none'"),
        "the consent page cannot be framed"
    );
    let html = text(page).await;
    for expected in [
        "Fanta App wants to use your Fantasma account",
        "Know who you are",
        "See your leagues, teams and lineups",
        "Stay connected when you are not using it",
        "sent back to app.example",
    ] {
        assert!(html.contains(expected), "{expected} in {html}");
    }
    assert!(
        !html.contains("has not verified it"),
        "an operator added it"
    );
    assert!(
        !html.contains("See your email address"),
        "only what is asked"
    );

    let page = consent_page(&app, &client, &cookie, LEAGUES).await;
    let code = assert_code(&decide(&app, page, &cookie, "allow").await);
    let tokens = json(
        app.send(form(
            "/oauth/token",
            &token_request(&client, &code, VERIFIER),
        ))
        .await,
    )
    .await;
    assert_eq!(tokens["scope"], "openid leagues:read offline_access");

    let uri = authorize_uri(&client, "").replace("scope=openid%20email", "scope=leagues:read");
    assert_code(&app.get(&uri, Some(&cookie)).await);

    let grants = json(app.account_grants(&cookie).await).await;
    assert_eq!(grants["grants"][0]["client_name"], "Fanta App");
    assert_eq!(
        grants["grants"][0]["scopes"],
        serde_json::json!(["leagues:read", "offline_access", "openid"])
    );
    assert!(grants.get("next").is_none());
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn asks_again_only_for_what_is_new(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let page = consent_page(&app, &client, &cookie, "scope=openid").await;
    assert_code(&decide(&app, page, &cookie, "allow").await);

    let page = consent_page(&app, &client, &cookie, "scope=openid%20fantavoti:write").await;
    assert!(text(page).await.contains(
        "Publish fantavoti as you, and see what you published and which formulas leagues need"
    ));
    let page = consent_page(&app, &client, &cookie, "scope=openid%20fantavoti:write").await;
    assert_code(&decide(&app, page, &cookie, "allow").await);
    let uri = authorize_uri(&client, "").replace("scope=openid%20email", "scope=fantavoti:write");
    assert_code(&app.get(&uri, Some(&cookie)).await);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn denying_tells_the_client(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let page = consent_page(&app, &client, &cookie, LEAGUES).await;
    let response = decide(&app, page, &cookie, "deny").await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let callback = location(&response);
    assert_eq!(query(&callback, "error").as_deref(), Some("access_denied"));
    assert_eq!(query(&callback, "state").as_deref(), Some("xyz"));
    assert_eq!(query(&callback, "iss").as_deref(), Some(ORIGIN));
    assert!(query(&callback, "code").is_none());
    assert_eq!(
        json(app.account_grants(&cookie).await).await["grants"],
        serde_json::json!([])
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn consent_answered_too_late_for_max_age_signs_in_again(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let uri = authorize_uri(&client, "&max_age=600").replace("scope=openid%20email", LEAGUES);
    let page = app.get(&uri, Some(&cookie)).await;
    assert_eq!(page.status(), StatusCode::OK, "consent is asked");

    sqlx::query("UPDATE sessions SET created_at = created_at - interval '1 hour'")
        .execute(app.db.write())
        .await
        .expect("age");
    let response = decide(&app, page, &cookie, "allow").await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let back = location(&response);
    assert_eq!(back.path(), "/oauth/authorize");
    assert!(query(&back, "code").is_none());
    assert_eq!(
        json(app.account_grants(&cookie).await).await["grants"],
        serde_json::json!([]),
        "nothing was granted"
    );
    let resumed = format!("{}?{}", back.path(), back.query().unwrap_or_default());
    let login = app.get(&resumed, Some(&cookie)).await;
    assert!(text(login).await.contains("Email me a sign-in link"));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn prompt_consent_asks_even_when_allowed(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let page = consent_page(&app, &client, &cookie, LEAGUES).await;
    assert_code(&decide(&app, page, &cookie, "allow").await);

    let uri = authorize_uri(&client, "&prompt=consent");
    let page = app.get(&uri, Some(&cookie)).await;
    assert_eq!(page.status(), StatusCode::OK);
    assert_code(&decide(&app, page, &cookie, "allow").await);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn refuses_forged_consent(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let mario = app.signed_in("mario@example.it").await;
    let html = text(consent_page(&app, &client, &mario, LEAGUES).await).await;
    let request = field(&html, "request");
    let token = field(&html, "token");

    let luigi_app = App {
        db: app.db.clone(),
        outbox: common::Outbox::default(),
        keys: app.keys.clone(),
    };
    let luigi = luigi_app.signed_in("luigi@example.it").await;
    let wider = request.replace("leagues:read", "leagues:write");
    for (request, token, cookie, why) in [
        (
            request.as_str(),
            "forged",
            Some(mario.as_str()),
            "a made-up token",
        ),
        (
            request.as_str(),
            token.as_str(),
            Some(luigi.as_str()),
            "another user's session",
        ),
        (
            wider.as_str(),
            token.as_str(),
            Some(mario.as_str()),
            "a token for a different request",
        ),
        (request.as_str(), token.as_str(), None, "no session at all"),
    ] {
        let response = app
            .send(consent_post(request, token, "allow", cookie))
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{why}");
    }

    let mut cross_site = consent_post(&request, &token, "allow", Some(&mario));
    cross_site.headers_mut().insert(
        header::ORIGIN,
        "https://evil.example".parse().expect("origin"),
    );
    assert_eq!(app.send(cross_site).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        json(app.account_grants(&mario).await).await["grants"],
        serde_json::json!([])
    );

    let genuine = app
        .send(consent_post(&request, &token, "allow", Some(&mario)))
        .await;
    assert_code(&genuine);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn allowing_a_client_as_it_is_deleted_does_not_redirect(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let html = text(consent_page(&app, &client, &cookie, LEAGUES).await).await;
    let response = app.send_as_it_goes("clients", allow(&html, &cookie)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.headers().contains_key(header::LOCATION));
    assert_eq!(
        text(response).await,
        text(app.send(allow(&html, &cookie)).await).await
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_account_allows_nothing_as_it_is_deleted(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let html = text(consent_page(&app, &client, &cookie, LEAGUES).await).await;
    let response = app.send_as_it_goes("accounts", allow(&html, &cookie)).await;
    assert_eq!(
        assert_problem(response, StatusCode::FORBIDDEN).await,
        json(app.send(allow(&html, &cookie)).await).await
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn refuses_malformed_consent(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let html = text(consent_page(&app, &client, &cookie, LEAGUES).await).await;
    let request = field(&html, "request");
    let token = field(&html, "token");

    let response = app
        .send(consent_post(&request, &token, "maybe", Some(&cookie)))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let unknown = request.replace(&client.id.to_string(), &uuid::Uuid::nil().to_string());
    let response = app
        .send(consent_post(&unknown, &token, "allow", Some(&cookie)))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(text(response).await.contains("not registered"));
    let response = app.send(form("/oauth/consent", "nothing=here")).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn client_names_cannot_inject_markup(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app
        .db
        .create_client(
            "<script>alert(1)</script>",
            &[REDIRECT_URI.to_owned()],
            None,
        )
        .await
        .expect("client");
    let cookie = app.signed_in("mario@example.it").await;
    let html = text(consent_page(&app, &client, &cookie, LEAGUES).await).await;
    assert!(!html.contains("<script>"), "{html}");
    assert!(html.contains("&lt;script&gt;"));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn withdrawing_access_cuts_the_client_off(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let page = consent_page(&app, &client, &cookie, LEAGUES).await;
    let code = assert_code(&decide(&app, page, &cookie, "allow").await);
    let tokens = json(
        app.send(form(
            "/oauth/token",
            &token_request(&client, &code, VERIFIER),
        ))
        .await,
    )
    .await;
    let refresh = tokens["refresh_token"].as_str().expect("refresh token");

    let response = app.revoke_grant(&cookie, &client.id.to_string()).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let refreshed = app
        .send(form(
            "/oauth/token",
            &format!(
                "grant_type=refresh_token&refresh_token={refresh}&client_id={}",
                client.id
            ),
        ))
        .await;
    assert_eq!(refreshed.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json(refreshed).await["error"], "invalid_grant");
    consent_page(&app, &client, &cookie, LEAGUES).await;

    for missing in [
        client.id.to_string(),
        uuid::Uuid::nil().to_string(),
        "nope".into(),
    ] {
        let response = app.revoke_grant(&cookie, &missing).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{missing}");
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn grants_page_by_client(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let account_id = uuid::Uuid::parse_str(
        json(app.account(Some(&cookie)).await).await["id"]
            .as_str()
            .expect("id"),
    )
    .expect("uuid");
    for n in 0..51 {
        let client = app
            .db
            .create_client(&format!("App {n}"), &[REDIRECT_URI.to_owned()], None)
            .await
            .expect("client");
        app.db
            .save_grant(account_id, client.id, &["openid".to_owned()])
            .await
            .expect("grant")
            .expect("account and client exist");
    }
    let first = json(app.account_grants(&cookie).await).await;
    assert_eq!(first["grants"].as_array().expect("grants").len(), 50);
    let next = first["next"].as_str().expect("next");
    let rest = json(
        app.get(&format!("/account/grants?after={next}"), Some(&cookie))
            .await,
    )
    .await;
    assert_eq!(rest["grants"].as_array().expect("grants").len(), 1);
    assert!(rest.get("next").is_none());

    let bad = app.get("/account/grants?after=nope", Some(&cookie)).await;
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn grants_need_a_session(pool: PgPool) {
    let app = App::new(pool).await;
    assert_eq!(
        app.get("/account/grants", None).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let response = app
        .send(
            axum::http::Request::delete(format!("/account/grants/{}", uuid::Uuid::nil()))
                .body(axum::body::Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn discovery_lists_the_catalog_and_prompt_consent(pool: PgPool) {
    let app = App::new(pool).await;
    let document = json(app.get("/.well-known/openid-configuration", None).await).await;
    let scopes: Vec<&str> = document["scopes_supported"]
        .as_array()
        .expect("scopes")
        .iter()
        .filter_map(|scope| scope.as_str())
        .collect();
    let catalog: Vec<&str> = fantasma_api::CATALOG
        .iter()
        .map(|scope| scope.name)
        .collect();
    assert_eq!(scopes, catalog);
    assert!(
        document["prompt_values_supported"]
            .as_array()
            .expect("prompts")
            .contains(&serde_json::json!("consent"))
    );
}
