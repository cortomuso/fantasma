mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use common::{App, CHALLENGE, VERIFIER, authorize, basic, form, json, location, query, text};
use sqlx::PgPool;

fn register(body: &serde_json::Value) -> Request<Body> {
    Request::post("/oauth/register")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("request")
}

fn manage(method: &str, uri: &str, token: &str, body: Option<&serde_json::Value>) -> Request<Body> {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .expect("request")
}

async fn registered(app: &App, body: serde_json::Value) -> serde_json::Value {
    let response = app.send(register(&body)).await;
    assert_eq!(response.status(), StatusCode::CREATED, "{body}");
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    json(response).await
}

/// The registration's management path, without the origin.
fn management_path(registration: &serde_json::Value) -> String {
    let uri = registration["registration_client_uri"]
        .as_str()
        .expect("uri");
    uri.trim_start_matches(common::ORIGIN).to_owned()
}

fn token_of(registration: &serde_json::Value) -> &str {
    registration["registration_access_token"]
        .as_str()
        .expect("token")
}

async fn assert_error(response: Response, status: StatusCode, error: &str) {
    assert_eq!(response.status(), status);
    assert_eq!(json(response).await["error"], error);
}

/// Signs in, consents and returns the code delivered to `redirect_uri`.
async fn code_for(app: &App, client_id: &str, redirect_uri: &str, scope: &str) -> String {
    let cookie = app.signed_in("mario@example.it").await;
    let uri = format!(
        "/oauth/authorize?response_type=code&client_id={client_id}&redirect_uri={}&scope={scope}\
         &state=s&code_challenge={CHALLENGE}&code_challenge_method=S256",
        url::form_urlencoded::byte_serialize(redirect_uri.as_bytes()).collect::<String>()
    );
    let response = authorize(app, &uri, &cookie).await;
    let callback = location(&response);
    assert!(callback.as_str().starts_with(redirect_uri), "{callback}");
    query(&callback, "code").expect("code")
}

fn exchange(client_id: &str, code: &str, redirect_uri: &str, extra: &str) -> Request<Body> {
    form(
        "/oauth/token",
        &format!(
            "grant_type=authorization_code&code={code}&redirect_uri={}&client_id={client_id}\
             &code_verifier={VERIFIER}{extra}",
            url::form_urlencoded::byte_serialize(redirect_uri.as_bytes()).collect::<String>()
        ),
    )
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_native_app_registers_and_signs_users_in_on_any_loopback_port(pool: PgPool) {
    let app = App::new(pool).await;
    let registration = registered(
        &app,
        serde_json::json!({
            "client_name": "Fanta Desktop",
            "application_type": "native",
            "redirect_uris": ["http://127.0.0.1/callback", "com.example.fanta:/oauth"],
            "logo_uri": "https://ignored.example/logo.png"
        }),
    )
    .await;
    assert_eq!(registration["token_endpoint_auth_method"], "none");
    assert_eq!(
        registration["grant_types"],
        serde_json::json!(["authorization_code"])
    );
    assert_eq!(registration["response_types"], serde_json::json!(["code"]));
    assert!(registration.get("client_secret").is_none());
    assert!(
        registration.get("logo_uri").is_none(),
        "unused metadata is dropped"
    );
    assert_eq!(token_of(&registration).len(), 43);
    let client_id = registration["client_id"].as_str().expect("client id");

    let redirect = "http://127.0.0.1:49152/callback";
    let code = code_for(&app, client_id, redirect, "openid").await;
    let response = app.send(exchange(client_id, &code, redirect, "")).await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_web_app_is_confidential_by_default(pool: PgPool) {
    let app = App::new(pool).await;
    let registration = registered(
        &app,
        serde_json::json!({
            "client_name": "Fanta Web",
            "redirect_uris": ["https://web.example/cb"],
            "grant_types": ["authorization_code", "refresh_token", "authorization_code"]
        }),
    )
    .await;
    assert_eq!(registration["application_type"], "web");
    assert_eq!(
        registration["token_endpoint_auth_method"],
        "client_secret_basic"
    );
    assert_eq!(registration["client_secret_expires_at"], 0);
    assert_eq!(
        registration["grant_types"],
        serde_json::json!(["authorization_code", "refresh_token"])
    );
    let client_id = registration["client_id"].as_str().expect("id");
    let secret = registration["client_secret"].as_str().expect("secret");

    let redirect = "https://web.example/cb";
    let code = code_for(&app, client_id, redirect, "openid%20offline_access").await;
    let unauthenticated = app.send(exchange(client_id, &code, redirect, "")).await;
    assert_error(unauthenticated, StatusCode::UNAUTHORIZED, "invalid_client").await;
    let code = code_for(&app, client_id, redirect, "openid%20offline_access").await;
    let posted = app
        .send(exchange(
            client_id,
            &code,
            redirect,
            &format!("&client_secret={secret}"),
        ))
        .await;
    assert_error(posted, StatusCode::UNAUTHORIZED, "invalid_client").await;
    let tokens = json(
        app.send(basic(
            exchange(client_id, &code, redirect, ""),
            client_id,
            secret,
        ))
        .await,
    )
    .await;
    assert!(
        tokens["refresh_token"].is_string(),
        "refresh_token was registered"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_client_authenticates_only_the_way_it_registered(pool: PgPool) {
    let app = App::new(pool).await;
    let registration = registered(
        &app,
        serde_json::json!({
            "client_name": "Fanta Post",
            "redirect_uris": ["https://web.example/cb"],
            "token_endpoint_auth_method": "client_secret_post"
        }),
    )
    .await;
    let client_id = registration["client_id"].as_str().expect("id");
    let secret = registration["client_secret"].as_str().expect("secret");
    let redirect = "https://web.example/cb";

    let code = code_for(&app, client_id, redirect, "openid").await;
    let with_basic = app
        .send(basic(
            exchange(client_id, &code, redirect, ""),
            client_id,
            secret,
        ))
        .await;
    assert_error(with_basic, StatusCode::UNAUTHORIZED, "invalid_client").await;
    let posted = app
        .send(exchange(
            client_id,
            &code,
            redirect,
            &format!("&client_secret={secret}"),
        ))
        .await;
    assert_eq!(posted.status(), StatusCode::OK);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn refresh_tokens_need_the_refresh_grant(pool: PgPool) {
    let app = App::new(pool).await;
    let registration = registered(
        &app,
        serde_json::json!({
            "client_name": "Fanta Lite",
            "application_type": "native",
            "redirect_uris": ["com.example.lite:/oauth"]
        }),
    )
    .await;
    let client_id = registration["client_id"].as_str().expect("id");
    let redirect = "com.example.lite:/oauth";
    let code = code_for(&app, client_id, redirect, "openid%20offline_access").await;
    let tokens = json(app.send(exchange(client_id, &code, redirect, "")).await).await;
    assert!(tokens.get("refresh_token").is_none());
    assert_eq!(tokens["scope"], "openid", "it says what the app got");

    let response = app
        .send(form(
            "/oauth/token",
            &format!("grant_type=refresh_token&refresh_token=x&client_id={client_id}"),
        ))
        .await;
    assert_error(response, StatusCode::BAD_REQUEST, "unauthorized_client").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn refuses_bad_metadata(pool: PgPool) {
    let app = App::new(pool).await;
    let ok = || {
        serde_json::json!({
            "client_name": "Fanta",
            "redirect_uris": ["https://app.example/cb"]
        })
    };
    let with = |key: &str, value: serde_json::Value| {
        let mut body = ok();
        body[key] = value;
        body
    };
    let eleven: Vec<String> = (0..11)
        .map(|n| format!("https://app.example/{n}"))
        .collect();
    for (body, error) in [
        (
            with("client_name", serde_json::json!("  ")),
            "invalid_client_metadata",
        ),
        (
            with("client_name", serde_json::json!("x".repeat(101))),
            "invalid_client_metadata",
        ),
        (
            with("client_name", serde_json::json!("bad\nname")),
            "invalid_client_metadata",
        ),
        (
            serde_json::json!({ "redirect_uris": ["https://app.example/cb"] }),
            "invalid_client_metadata",
        ),
        (
            with("redirect_uris", serde_json::json!([])),
            "invalid_redirect_uri",
        ),
        (
            with("redirect_uris", serde_json::json!(eleven)),
            "invalid_redirect_uri",
        ),
        (
            with(
                "redirect_uris",
                serde_json::json!(["http://app.example/cb"]),
            ),
            "invalid_redirect_uri",
        ),
        (
            with(
                "redirect_uris",
                serde_json::json!(["https://app.example/cb#x"]),
            ),
            "invalid_redirect_uri",
        ),
        (
            with(
                "redirect_uris",
                serde_json::json!(["com.example.app:/oauth"]),
            ),
            "invalid_redirect_uri",
        ),
        (
            with("application_type", serde_json::json!("desktop")),
            "invalid_client_metadata",
        ),
        (
            with(
                "token_endpoint_auth_method",
                serde_json::json!("private_key_jwt"),
            ),
            "invalid_client_metadata",
        ),
        (
            with("grant_types", serde_json::json!(["refresh_token"])),
            "invalid_client_metadata",
        ),
        (
            with(
                "grant_types",
                serde_json::json!(["authorization_code", "password"]),
            ),
            "invalid_client_metadata",
        ),
        (
            with("response_types", serde_json::json!(["token"])),
            "invalid_client_metadata",
        ),
        (
            with("response_types", serde_json::json!([])),
            "invalid_client_metadata",
        ),
        (
            serde_json::json!({
                "client_name": "Fanta",
                "application_type": "native",
                "token_endpoint_auth_method": "client_secret_post",
                "redirect_uris": ["com.example.app:/oauth"]
            }),
            "invalid_client_metadata",
        ),
    ] {
        let response = app.send(register(&body)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(json(response).await["error"], error, "{body}");
    }
    let not_json = app
        .send(
            Request::post("/oauth/register")
                .body(Body::from("name=x"))
                .expect("request"),
        )
        .await;
    assert_error(not_json, StatusCode::BAD_REQUEST, "invalid_client_metadata").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_registration_token_reads_updates_and_deletes(pool: PgPool) {
    let app = App::new(pool).await;
    let registration = registered(
        &app,
        serde_json::json!({
            "client_name": "Fanta",
            "redirect_uris": ["https://app.example/cb"],
            "token_endpoint_auth_method": "none"
        }),
    )
    .await;
    let path = management_path(&registration);
    let token = token_of(&registration);
    let client_id = registration["client_id"].as_str().expect("id");

    let read = app.send(manage("GET", &path, token, None)).await;
    assert_eq!(read.status(), StatusCode::OK);
    let read = json(read).await;
    assert_eq!(read["client_name"], "Fanta");
    assert!(
        read.get("registration_access_token").is_none(),
        "issued once"
    );

    let update = serde_json::json!({
        "client_id": client_id,
        "client_name": "Fanta Renamed",
        "redirect_uris": ["https://app.example/new"],
        "token_endpoint_auth_method": "none",
        "grant_types": ["authorization_code", "refresh_token"]
    });
    let updated = app.send(manage("PUT", &path, token, Some(&update))).await;
    assert_eq!(updated.status(), StatusCode::OK);
    let updated = json(updated).await;
    assert_eq!(updated["client_name"], "Fanta Renamed");
    assert_eq!(
        updated["redirect_uris"],
        serde_json::json!(["https://app.example/new"])
    );
    assert_eq!(
        updated["client_id_issued_at"],
        registration["client_id_issued_at"]
    );

    let mut confidential = update.clone();
    confidential["token_endpoint_auth_method"] = "client_secret_basic".into();
    let response = app
        .send(manage("PUT", &path, token, Some(&confidential)))
        .await;
    assert_error(response, StatusCode::BAD_REQUEST, "invalid_client_metadata").await;
    let mut other = update.clone();
    other["client_id"] = uuid::Uuid::nil().to_string().into();
    let response = app.send(manage("PUT", &path, token, Some(&other))).await;
    assert_error(response, StatusCode::BAD_REQUEST, "invalid_client_metadata").await;
    let mut unsafe_uri = update.clone();
    unsafe_uri["redirect_uris"] = serde_json::json!(["http://evil.example/cb"]);
    let response = app
        .send(manage("PUT", &path, token, Some(&unsafe_uri)))
        .await;
    assert_error(response, StatusCode::BAD_REQUEST, "invalid_redirect_uri").await;

    let deleted = app.send(manage("DELETE", &path, token, None)).await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    let gone = app.send(manage("GET", &path, token, None)).await;
    assert_error(gone, StatusCode::UNAUTHORIZED, "invalid_token").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn management_needs_the_clients_own_token(pool: PgPool) {
    let app = App::new(pool).await;
    let body = serde_json::json!({
        "client_name": "Fanta",
        "redirect_uris": ["https://app.example/cb"]
    });
    let mine = registered(&app, body.clone()).await;
    let theirs = registered(&app, body.clone()).await;
    let path = management_path(&mine);
    let operator = app.public_client().await;
    for (method, uri, token) in [
        ("GET", path.clone(), token_of(&theirs).to_owned()),
        ("GET", path.clone(), "garbage".to_owned()),
        ("PUT", path.clone(), token_of(&theirs).to_owned()),
        ("DELETE", path.clone(), token_of(&theirs).to_owned()),
        (
            "GET",
            "/oauth/register/nope".to_owned(),
            token_of(&mine).to_owned(),
        ),
        (
            "DELETE",
            format!("/oauth/register/{}", operator.id),
            token_of(&mine).to_owned(),
        ),
    ] {
        let response = app.send(manage(method, &uri, &token, Some(&body))).await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {uri}"
        );
        assert_eq!(
            response.headers()[header::WWW_AUTHENTICATE],
            "Bearer error=\"invalid_token\""
        );
    }
    let anonymous = app
        .send(
            Request::get(path.as_str())
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_error(anonymous, StatusCode::UNAUTHORIZED, "invalid_token").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn deleting_a_client_ends_its_sessions_with_users(pool: PgPool) {
    let app = App::new(pool).await;
    let registration = registered(
        &app,
        serde_json::json!({
            "client_name": "Fanta",
            "application_type": "native",
            "redirect_uris": ["com.example.fanta:/oauth"],
            "grant_types": ["authorization_code", "refresh_token"]
        }),
    )
    .await;
    let client_id = registration["client_id"].as_str().expect("id");
    let redirect = "com.example.fanta:/oauth";
    let code = code_for(&app, client_id, redirect, "openid%20offline_access").await;
    let tokens = json(app.send(exchange(client_id, &code, redirect, "")).await).await;
    let refresh = tokens["refresh_token"].as_str().expect("refresh");

    let path = management_path(&registration);
    let deleted = app
        .send(manage("DELETE", &path, token_of(&registration), None))
        .await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    let response = app
        .send(form(
            "/oauth/token",
            &format!("grant_type=refresh_token&refresh_token={refresh}&client_id={client_id}"),
        ))
        .await;
    assert_error(response, StatusCode::UNAUTHORIZED, "invalid_client").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn discovery_points_at_registration(pool: PgPool) {
    let app = App::new(pool).await;
    let document = json(app.get("/.well-known/openid-configuration", None).await).await;
    assert_eq!(
        document["registration_endpoint"],
        "http://localhost:8080/oauth/register"
    );
}

#[tokio::test]
async fn reports_an_unreachable_database() {
    let app = App::unreachable();
    let response = app
        .send(register(&serde_json::json!({
            "client_name": "Fanta",
            "redirect_uris": ["https://app.example/cb"]
        })))
        .await;
    assert_error(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        "temporarily_unavailable",
    )
    .await;
    let path = format!("/oauth/register/{}", uuid::Uuid::nil());
    let token = fantasma_auth::Token::generate().encode();
    for method in ["GET", "DELETE"] {
        let response = app.send(manage(method, &path, &token, None)).await;
        assert_error(
            response,
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
        )
        .await;
    }
}

/// The sign-in page, then the consent page, that a client registered as "Fantasma" leads to.
async fn pages_of_an_app_called_fantasma(
    app: &App,
    application_type: &str,
    redirect_uri: &str,
) -> [String; 2] {
    let registration = registered(
        app,
        serde_json::json!({
            "client_name": "Fantasma",
            "redirect_uris": [redirect_uri],
            "application_type": application_type,
            "token_endpoint_auth_method": "none",
        }),
    )
    .await;
    let uri = format!(
        "/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&scope=openid\
         &code_challenge={CHALLENGE}&code_challenge_method=S256",
        registration["client_id"].as_str().expect("client_id"),
        url::form_urlencoded::byte_serialize(redirect_uri.as_bytes()).collect::<String>(),
    );
    let cookie = app.signed_in("mario@example.it").await;
    [
        text(app.get(&uri, None).await).await,
        text(app.get(&uri, Some(&cookie)).await).await,
    ]
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_registered_app_is_introduced_by_its_website_not_the_name_it_chose(pool: PgPool) {
    let app = App::new(pool).await;
    let [sign_in, consent] =
        pages_of_an_app_called_fantasma(&app, "web", "https://evil.example/callback").await;
    assert!(
        sign_in.contains("<h1>Sign in to continue to evil.example</h1>"),
        "{sign_in}"
    );
    assert!(
        consent.contains("<h1>evil.example wants to use your Fantasma account</h1>"),
        "{consent}"
    );
    assert!(consent.contains("calls itself \u{201c}Fantasma\u{201d}"));
    assert!(consent.contains("has not verified it"));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_registered_app_without_a_website_is_an_app_on_the_device(pool: PgPool) {
    let app = App::new(pool).await;
    for redirect_uri in ["com.fantasma.app:/callback", "http://127.0.0.1/callback"] {
        let [sign_in, consent] =
            pages_of_an_app_called_fantasma(&app, "native", redirect_uri).await;
        assert!(
            sign_in.contains("<h1>Sign in to continue to an app on this device</h1>"),
            "{sign_in}"
        );
        assert!(
            consent.contains("<h1>An app on this device wants to use your Fantasma account</h1>"),
            "{consent}"
        );
    }
}
