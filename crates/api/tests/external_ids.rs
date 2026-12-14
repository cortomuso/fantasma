mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use common::{
    App, REDIRECT_URI, VERIFIER, assert_oauth_error, assert_problem, authorize, authorize_uri,
    basic, claims, form, json, location, query, token_request,
};
use fantasma_api::CATALOG;
use fantasma_auth::Token;
use fantasma_store::Client;
use sqlx::PgPool;
use uuid::Uuid;

const SPORTMONKS: &str = "/v1/external-ids/sportmonks:123";

async fn player(app: &App, source_id: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO players (name, source, source_id, licence) \
         VALUES ('Lautaro Martínez', 'wikidata', $1, 'CC0-1.0') RETURNING id",
    )
    .bind(source_id)
    .fetch_one(app.db.write())
    .await
    .expect("player")
}

async fn registry_writer(app: &App) -> (Client, Token) {
    let secret = Token::generate();
    let client = app
        .db
        .create_registry_writer("Registry Bot", &[REDIRECT_URI.to_owned()], &secret.hash())
        .await
        .expect("registry writer");
    (client, secret)
}

fn client_credentials(client: &Client, secret: &Token, body: &str) -> Request<Body> {
    basic(
        form("/oauth/token", body),
        &client.id.to_string(),
        &secret.encode(),
    )
}

async fn client_token(app: &App, client: &Client, secret: &Token) -> String {
    let response = app
        .send(client_credentials(
            client,
            secret,
            "grant_type=client_credentials",
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    json(response).await["access_token"]
        .as_str()
        .expect("access token")
        .to_owned()
}

fn bearer(
    request: axum::http::request::Builder,
    token: Option<&str>,
) -> axum::http::request::Builder {
    match token {
        Some(token) => request.header(header::AUTHORIZATION, format!("Bearer {token}")),
        None => request,
    }
}

async fn put(app: &App, uri: &str, token: Option<&str>, player_id: &str) -> Response {
    let request = bearer(Request::put(uri), token)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({ "player_id": player_id }).to_string(),
        ))
        .expect("request");
    app.send(request).await
}

async fn delete(app: &App, uri: &str, token: Option<&str>) -> Response {
    let request = bearer(Request::delete(uri), token)
        .body(Body::empty())
        .expect("request");
    app.send(request).await
}

fn mapping(namespace: &str, id: &str, player_id: Uuid) -> serde_json::Value {
    serde_json::json!({ "namespace": namespace, "id": id, "player_id": player_id })
}

fn assert_challenged(response: &Response, error: Option<&str>) {
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let challenge = response.headers()[header::WWW_AUTHENTICATE]
        .to_str()
        .expect("challenge");
    match error {
        Some(error) => assert_eq!(challenge, format!("Bearer error=\"{error}\"")),
        None => assert_eq!(challenge, "Bearer"),
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_registry_writer_maps_replaces_and_unmaps_an_id(pool: PgPool) {
    let app = App::new(pool).await;
    let lautaro = player(&app, "Q1").await;
    let barella = player(&app, "Q2").await;
    let (client, secret) = registry_writer(&app).await;

    let response = app
        .send(client_credentials(
            &client,
            &secret,
            "grant_type=client_credentials&scope=registry:write",
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let tokens = json(response).await;
    assert_eq!(tokens["token_type"], "Bearer");
    assert_eq!(tokens["scope"], "registry:write");
    assert_eq!(tokens["expires_in"], 900);
    assert!(tokens.get("refresh_token").is_none());
    assert!(tokens.get("id_token").is_none());
    let token = tokens["access_token"].as_str().expect("access token");
    assert_eq!(common::header(token)["typ"], "client-at+jwt");
    let token_claims = claims(token);
    assert_eq!(token_claims["sub"], client.id.to_string());
    assert_eq!(token_claims["scope"], "registry:write");

    let created = put(&app, SPORTMONKS, Some(token), &lautaro.to_string()).await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let expected = mapping("sportmonks", "123", lautaro);
    assert_eq!(json(created).await, expected);
    let read = app.get(SPORTMONKS, None).await;
    assert_eq!(read.status(), StatusCode::OK);
    assert_eq!(json(read).await, expected);

    let again = put(&app, SPORTMONKS, Some(token), &lautaro.to_string()).await;
    assert_eq!(again.status(), StatusCode::OK);
    assert_eq!(json(again).await, expected);

    let replaced = put(&app, SPORTMONKS, Some(token), &barella.to_string()).await;
    assert_eq!(replaced.status(), StatusCode::OK);
    let expected = mapping("sportmonks", "123", barella);
    assert_eq!(json(replaced).await, expected);
    assert_eq!(json(app.get(SPORTMONKS, None).await).await, expected);

    for _ in 0..2 {
        let deleted = delete(&app, SPORTMONKS, Some(token)).await;
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    }
    assert_problem(app.get(SPORTMONKS, None).await, StatusCode::NOT_FOUND).await;

    let opaque = "/v1/external-ids/fb-ref:p:9%2F1";
    let created = put(&app, opaque, Some(token), &lautaro.to_string()).await;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(
        json(app.get(opaque, None).await).await,
        mapping("fb-ref", "p:9/1", lautaro)
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn only_registry_writers_get_client_tokens(pool: PgPool) {
    let app = App::new(pool).await;
    let secret = Token::generate();
    let confidential = app
        .db
        .create_client(
            "Fanta App",
            &[REDIRECT_URI.to_owned()],
            Some(&secret.hash()),
        )
        .await
        .expect("client");
    let response = app
        .send(client_credentials(
            &confidential,
            &secret,
            "grant_type=client_credentials",
        ))
        .await;
    assert_oauth_error(response, StatusCode::BAD_REQUEST, "unauthorized_client").await;

    let public = app.public_client().await;
    let response = app
        .send(form(
            "/oauth/token",
            &format!("grant_type=client_credentials&client_id={}", public.id),
        ))
        .await;
    assert_oauth_error(response, StatusCode::BAD_REQUEST, "unauthorized_client").await;

    let (writer, _) = registry_writer(&app).await;
    let response = app
        .send(client_credentials(
            &writer,
            &Token::generate(),
            "grant_type=client_credentials",
        ))
        .await;
    assert_oauth_error(response, StatusCode::UNAUTHORIZED, "invalid_client").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn client_tokens_carry_registry_write_alone(pool: PgPool) {
    let app = App::new(pool).await;
    let (client, secret) = registry_writer(&app).await;
    for scope in ["openid", "registry:write%20leagues:write", "registry:read"] {
        let response = app
            .send(client_credentials(
                &client,
                &secret,
                &format!("grant_type=client_credentials&scope={scope}"),
            ))
            .await;
        assert_oauth_error(response, StatusCode::BAD_REQUEST, "invalid_scope").await;
    }

    let document = json(app.get("/.well-known/openid-configuration", None).await).await;
    let grants = document["grant_types_supported"]
        .as_array()
        .expect("grants");
    assert!(grants.contains(&serde_json::json!("client_credentials")));
    let scopes = document["scopes_supported"].as_array().expect("scopes");
    assert!(!scopes.contains(&serde_json::json!("registry:write")));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn no_user_can_grant_registry_write(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let uri = authorize_uri(&client, "").replace("openid%20email", "openid%20registry:write");
    let response = app.get(&uri, Some(&cookie)).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        query(&location(&response), "error").as_deref(),
        Some("invalid_scope")
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn tokens_that_act_for_a_user_cannot_write(pool: PgPool) {
    let app = App::new(pool).await;
    let lautaro = player(&app, "Q1").await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let every_scope = CATALOG
        .iter()
        .map(|scope| scope.name)
        .collect::<Vec<_>>()
        .join("%20");
    let uri = authorize_uri(&client, "").replace("openid%20email", &every_scope);
    let response = authorize(&app, &uri, &cookie).await;
    let code = query(&location(&response), "code").expect("code");
    let response = app
        .send(form(
            "/oauth/token",
            &token_request(&client, &code, VERIFIER),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let tokens = json(response).await;
    let granted = tokens["scope"].as_str().expect("scope");
    assert_eq!(granted.split(' ').count(), CATALOG.len(), "{granted}");

    for token in ["access_token", "id_token", "refresh_token"] {
        let token = tokens[token].as_str().expect("token");
        let response = put(&app, SPORTMONKS, Some(token), &lautaro.to_string()).await;
        assert_challenged(&response, Some("invalid_token"));
        let response = delete(&app, SPORTMONKS, Some(token)).await;
        assert_challenged(&response, Some("invalid_token"));
    }
    assert_challenged(
        &put(&app, SPORTMONKS, None, &lautaro.to_string()).await,
        None,
    );
    assert_challenged(&delete(&app, SPORTMONKS, None).await, None);
    assert_problem(app.get(SPORTMONKS, None).await, StatusCode::NOT_FOUND).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn userinfo_rejects_client_tokens(pool: PgPool) {
    let app = App::new(pool).await;
    let (client, secret) = registry_writer(&app).await;
    let token = client_token(&app, &client, &secret).await;
    let response = app
        .send(
            Request::get("/oauth/userinfo")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_challenged(&response, Some("invalid_token"));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn malformed_ids_and_bodies_are_refused(pool: PgPool) {
    let app = App::new(pool).await;
    let lautaro = player(&app, "Q1").await;
    let (client, secret) = registry_writer(&app).await;
    let token = client_token(&app, &client, &secret).await;
    let long_namespace = "a".repeat(33);
    let long_id = "1".repeat(65);
    for external_id in [
        "sportmonks".to_owned(),
        ":123".to_owned(),
        "-sportmonks:123".to_owned(),
        "Sportmonks:123".to_owned(),
        "sport_monks:123".to_owned(),
        format!("{long_namespace}:123"),
        "sportmonks:".to_owned(),
        "sportmonks:1%202".to_owned(),
        "sportmonks:%C3%A9".to_owned(),
        "sportmonks:%FF".to_owned(),
        format!("sportmonks:{long_id}"),
    ] {
        let uri = format!("/v1/external-ids/{external_id}");
        assert_problem(app.get(&uri, None).await, StatusCode::BAD_REQUEST).await;
        let response = put(&app, &uri, Some(&token), &lautaro.to_string()).await;
        assert_problem(response, StatusCode::BAD_REQUEST).await;
        assert_problem(
            delete(&app, &uri, Some(&token)).await,
            StatusCode::BAD_REQUEST,
        )
        .await;
    }

    let unknown = put(&app, SPORTMONKS, Some(&token), &Uuid::nil().to_string()).await;
    assert_problem(unknown, StatusCode::UNPROCESSABLE_ENTITY).await;
    let not_a_uuid = put(&app, SPORTMONKS, Some(&token), "lautaro").await;
    assert_problem(not_a_uuid, StatusCode::UNPROCESSABLE_ENTITY).await;
    let request = Request::put(SPORTMONKS)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{"))
        .expect("request");
    assert_problem(app.send(request).await, StatusCode::BAD_REQUEST).await;
    assert_problem(app.get(SPORTMONKS, None).await, StatusCode::NOT_FOUND).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn deleting_a_player_removes_its_mappings(pool: PgPool) {
    let app = App::new(pool).await;
    let lautaro = player(&app, "Q1").await;
    let barella = player(&app, "Q2").await;
    let (client, secret) = registry_writer(&app).await;
    let token = client_token(&app, &client, &secret).await;
    for (uri, player) in [
        (SPORTMONKS, lautaro),
        ("/v1/external-ids/fbref:lautaro", lautaro),
        ("/v1/external-ids/fbref:barella", barella),
    ] {
        let response = put(&app, uri, Some(&token), &player.to_string()).await;
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    sqlx::query("DELETE FROM players WHERE id = $1")
        .bind(lautaro)
        .execute(app.db.write())
        .await
        .expect("delete player");

    for uri in [SPORTMONKS, "/v1/external-ids/fbref:lautaro"] {
        assert_problem(app.get(uri, None).await, StatusCode::NOT_FOUND).await;
    }
    let remaining = app.get("/v1/external-ids/fbref:barella", None).await;
    assert_eq!(json(remaining).await, mapping("fbref", "barella", barella));
}
