mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{
    App, REDIRECT_URI, VERIFIER, assert_oauth_error, authorize, authorize_uri, basic, claims, form,
    json, location, query, token_request, tokens,
};
use fantasma_auth::Token;
use fantasma_store::Client;
use sqlx::PgPool;

const OFFLINE: &str = "scope=openid%20email%20offline_access";

async fn offline_code(app: &App, client: &Client) -> String {
    let cookie = app.signed_in("mario@example.it").await;
    let uri = authorize_uri(client, "").replace("scope=openid%20email", OFFLINE);
    let response = authorize(app, &uri, &cookie).await;
    query(&location(&response), "code").expect("code")
}

/// Tokens from a code requested with `offline_access`; `secret` authenticates confidential clients.
async fn offline_tokens(app: &App, client: &Client, secret: Option<&Token>) -> serde_json::Value {
    let code = offline_code(app, client).await;
    let mut request = form("/oauth/token", &token_request(client, &code, VERIFIER));
    if let Some(secret) = secret {
        request = basic(request, &client.id.to_string(), &secret.encode());
    }
    let response = app.send(request).await;
    assert_eq!(response.status(), StatusCode::OK);
    json(response).await
}

fn refresh_body(client: &Client, refresh_token: &str) -> String {
    format!(
        "grant_type=refresh_token&refresh_token={refresh_token}&client_id={}",
        client.id
    )
}

fn refresh_token(tokens: &serde_json::Value) -> String {
    tokens["refresh_token"]
        .as_str()
        .expect("refresh token")
        .to_owned()
}

async fn confidential(app: &App) -> (Client, Token) {
    let secret = Token::generate();
    let client = app
        .db
        .create_client(
            "Resource server",
            &[REDIRECT_URI.to_owned()],
            Some(&secret.hash()),
        )
        .await
        .expect("client");
    (client, secret)
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn offline_access_brings_a_refresh_token(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let online = tokens(&app, &client).await;
    assert!(online.get("refresh_token").is_none());

    let offline = offline_tokens(&app, &client, None).await;
    assert_eq!(offline["scope"], "openid email offline_access");
    assert_eq!(refresh_token(&offline).len(), 64);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn refreshing_rotates_and_reissues(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let first = offline_tokens(&app, &client, None).await;
    let first_id = claims(first["id_token"].as_str().expect("id token"));

    let response = app
        .send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&first)),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let second = json(response).await;
    assert_ne!(refresh_token(&second), refresh_token(&first));
    assert_ne!(second["access_token"], first["access_token"]);
    assert_eq!(second["scope"], "openid email offline_access");

    let id = claims(second["id_token"].as_str().expect("id token"));
    assert_eq!(id["sub"], first_id["sub"]);
    assert_eq!(
        id["auth_time"], first_id["auth_time"],
        "refreshing is not signing in"
    );
    assert_eq!(id["email"], "mario@example.it");
    assert!(id.get("nonce").is_none());

    let third = app
        .send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&second)),
        ))
        .await;
    assert_eq!(third.status(), StatusCode::OK);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn replaying_an_old_refresh_token_revokes_the_family(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let first = offline_tokens(&app, &client, None).await;
    let second = json(
        app.send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&first)),
        ))
        .await,
    )
    .await;

    let replay = app
        .send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&first)),
        ))
        .await;
    assert_oauth_error(replay, StatusCode::BAD_REQUEST, "invalid_grant").await;
    let current = app
        .send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&second)),
        ))
        .await;
    assert_oauth_error(current, StatusCode::BAD_REQUEST, "invalid_grant").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn presenting_a_code_twice_revokes_its_refresh_token(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let code = offline_code(&app, &client).await;
    let first = app
        .send(form(
            "/oauth/token",
            &token_request(&client, &code, VERIFIER),
        ))
        .await;
    assert_eq!(first.status(), StatusCode::OK);
    let first = json(first).await;

    let again = app
        .send(form(
            "/oauth/token",
            &token_request(&client, &code, VERIFIER),
        ))
        .await;
    assert_oauth_error(again, StatusCode::BAD_REQUEST, "invalid_grant").await;
    let refreshed = app
        .send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&first)),
        ))
        .await;
    assert_oauth_error(refreshed, StatusCode::BAD_REQUEST, "invalid_grant").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn scopes_narrow_per_refresh_but_never_widen(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let first = offline_tokens(&app, &client, None).await;

    let narrowed = json(
        app.send(form(
            "/oauth/token",
            &format!(
                "{}&scope=openid",
                refresh_body(&client, &refresh_token(&first))
            ),
        ))
        .await,
    )
    .await;
    assert_eq!(narrowed["scope"], "openid");
    assert_eq!(
        claims(narrowed["access_token"].as_str().expect("token"))["scope"],
        "openid"
    );
    assert!(
        claims(narrowed["id_token"].as_str().expect("id"))
            .get("email")
            .is_none()
    );

    let restored = json(
        app.send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&narrowed)),
        ))
        .await,
    )
    .await;
    assert_eq!(
        restored["scope"], "openid email offline_access",
        "the family keeps its grant"
    );

    for scope in ["openid%20admin", "profile"] {
        let response = app
            .send(form(
                "/oauth/token",
                &format!(
                    "{}&scope={scope}",
                    refresh_body(&client, &refresh_token(&restored))
                ),
            ))
            .await;
        assert_oauth_error(response, StatusCode::BAD_REQUEST, "invalid_scope").await;
    }
    let unharmed = app
        .send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&restored)),
        ))
        .await;
    assert_eq!(
        unharmed.status(),
        StatusCode::OK,
        "a refused narrowing does not cost the token"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn refresh_cannot_add_a_scope_the_user_never_granted(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let uri =
        authorize_uri(&client, "").replace("scope=openid%20email", "scope=openid%20offline_access");
    let code = query(&location(&authorize(&app, &uri, &cookie).await), "code").expect("code");
    let first = json(
        app.send(form(
            "/oauth/token",
            &token_request(&client, &code, VERIFIER),
        ))
        .await,
    )
    .await;

    let widened = app
        .send(form(
            "/oauth/token",
            &format!(
                "{}&scope=email",
                refresh_body(&client, &refresh_token(&first))
            ),
        ))
        .await;
    assert_oauth_error(widened, StatusCode::BAD_REQUEST, "invalid_scope").await;
    let unharmed = app
        .send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&first)),
        ))
        .await;
    assert_eq!(unharmed.status(), StatusCode::OK);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_refresh_token_works_only_for_its_client(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let other = app.public_client().await;
    let first = offline_tokens(&app, &client, None).await;

    let stolen = app
        .send(form(
            "/oauth/token",
            &refresh_body(&other, &refresh_token(&first)),
        ))
        .await;
    assert_oauth_error(stolen, StatusCode::BAD_REQUEST, "invalid_grant").await;
    let owner = app
        .send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&first)),
        ))
        .await;
    assert_eq!(
        owner.status(),
        StatusCode::OK,
        "another client's attempt does not revoke"
    );

    for garbage in ["nope", &Token::generate().encode()] {
        let response = app
            .send(form("/oauth/token", &refresh_body(&client, garbage)))
            .await;
        assert_oauth_error(response, StatusCode::BAD_REQUEST, "invalid_grant").await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn another_client_cannot_end_a_family_with_a_stale_token(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let other = app.public_client().await;
    let first = offline_tokens(&app, &client, None).await;
    let second = json(
        app.send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&first)),
        ))
        .await,
    )
    .await;

    let replayed = app
        .send(form(
            "/oauth/token",
            &refresh_body(&other, &refresh_token(&first)),
        ))
        .await;
    assert_oauth_error(replayed, StatusCode::BAD_REQUEST, "invalid_grant").await;
    let owner = app
        .send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&second)),
        ))
        .await;
    assert_eq!(owner.status(), StatusCode::OK, "the family survives");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn another_client_learns_nothing_about_the_grant(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let other = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let uri =
        authorize_uri(&client, "").replace("scope=openid%20email", "scope=openid%20offline_access");
    let code = query(&location(&authorize(&app, &uri, &cookie).await), "code").expect("code");
    let first = json(
        app.send(form(
            "/oauth/token",
            &token_request(&client, &code, VERIFIER),
        ))
        .await,
    )
    .await;

    for scope in ["openid", "email"] {
        let response = app
            .send(form(
                "/oauth/token",
                &format!(
                    "{}&scope={scope}",
                    refresh_body(&other, &refresh_token(&first))
                ),
            ))
            .await;
        assert_oauth_error(response, StatusCode::BAD_REQUEST, "invalid_grant").await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_empty_scope_keeps_the_grant(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let first = offline_tokens(&app, &client, None).await;

    let mut current = first;
    for scope in ["", "%20%20"] {
        current = json(
            app.send(form(
                "/oauth/token",
                &format!(
                    "{}&scope={scope}",
                    refresh_body(&client, &refresh_token(&current))
                ),
            ))
            .await,
        )
        .await;
        assert_eq!(current["scope"], "openid email offline_access", "{scope:?}");
        assert!(current["id_token"].is_string());
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn silent_authorization_brings_no_refresh_token(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let allowed = authorize_uri(&client, "").replace("scope=openid%20email", OFFLINE);
    authorize(&app, &allowed, &cookie).await;
    let uri = authorize_uri(&client, "&prompt=none").replace("scope=openid%20email", OFFLINE);
    let code = query(&location(&app.get(&uri, Some(&cookie)).await), "code").expect("code");
    let silent = json(
        app.send(form(
            "/oauth/token",
            &token_request(&client, &code, VERIFIER),
        ))
        .await,
    )
    .await;
    assert_eq!(silent["scope"], "openid email");
    assert!(silent.get("refresh_token").is_none());
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn without_keys_a_refresh_keeps_its_token(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let first = offline_tokens(&app, &client, None).await;
    let keyless = App {
        db: app.db.clone(),
        outbox: app.outbox.clone(),
        keys: fantasma_api::Keys::default(),
    };
    let response = keyless
        .send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&first)),
        ))
        .await;
    assert_oauth_error(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        "temporarily_unavailable",
    )
    .await;
    let response = app
        .send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&first)),
        ))
        .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the refused refresh neither rotated nor revoked"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn confidential_clients_authenticate_to_refresh(pool: PgPool) {
    let app = App::new(pool).await;
    let (client, secret) = confidential(&app).await;
    let first = offline_tokens(&app, &client, Some(&secret)).await;
    let unauthenticated = app
        .send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&first)),
        ))
        .await;
    assert_oauth_error(unauthenticated, StatusCode::UNAUTHORIZED, "invalid_client").await;
    let authenticated = app
        .send(basic(
            form(
                "/oauth/token",
                &refresh_body(&client, &refresh_token(&first)),
            ),
            &client.id.to_string(),
            &secret.encode(),
        ))
        .await;
    assert_eq!(authenticated.status(), StatusCode::OK);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn revoking_a_refresh_token_ends_its_family(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let other = app.public_client().await;
    let first = offline_tokens(&app, &client, None).await;
    let revoke = |client: &Client, token: &str| {
        form(
            "/oauth/revoke",
            &format!(
                "token={token}&token_type_hint=refresh_token&client_id={}",
                client.id
            ),
        )
    };

    let response = app.send(revoke(&other, &refresh_token(&first))).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "nothing to say to another client"
    );
    let response = app.send(revoke(&client, &refresh_token(&first))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let refreshed = app
        .send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&first)),
        ))
        .await;
    assert_oauth_error(refreshed, StatusCode::BAD_REQUEST, "invalid_grant").await;

    for token in ["", "garbage", &refresh_token(&first)] {
        let response = app.send(revoke(&client, token)).await;
        assert_eq!(response.status(), StatusCode::OK, "{token:?}");
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn revoking_a_stale_refresh_token_ends_the_live_family(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let first = offline_tokens(&app, &client, None).await;
    let second = json(
        app.send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&first)),
        ))
        .await,
    )
    .await;

    let response = app
        .send(form(
            "/oauth/revoke",
            &format!("token={}&client_id={}", refresh_token(&first), client.id),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let current = app
        .send(form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&second)),
        ))
        .await;
    assert_oauth_error(current, StatusCode::BAD_REQUEST, "invalid_grant").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn access_tokens_cannot_be_revoked(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let tokens = tokens(&app, &client).await;
    let response = app
        .send(form(
            "/oauth/revoke",
            &format!(
                "token={}&client_id={}",
                tokens["access_token"].as_str().expect("token"),
                client.id
            ),
        ))
        .await;
    assert_oauth_error(response, StatusCode::BAD_REQUEST, "unsupported_token_type").await;

    let unauthenticated = app.send(form("/oauth/revoke", "token=x")).await;
    assert_oauth_error(unauthenticated, StatusCode::UNAUTHORIZED, "invalid_client").await;
    let not_a_form = app
        .send(
            Request::post("/oauth/revoke")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .expect("request"),
        )
        .await;
    assert_oauth_error(not_a_form, StatusCode::BAD_REQUEST, "invalid_request").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn browser_apps_may_revoke_cross_origin(pool: PgPool) {
    let app = App::new(pool).await;
    let preflight = app
        .send(
            Request::options("/oauth/revoke")
                .header(header::ORIGIN, "https://app.example")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(
        preflight.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://app.example"
    );
    let introspection = app
        .send(
            Request::options("/oauth/introspect")
                .header(header::ORIGIN, "https://app.example")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert!(
        !introspection
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN),
        "introspection is for servers"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn resource_servers_introspect_access_tokens(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let (server, secret) = confidential(&app).await;
    let tokens = tokens(&app, &client).await;
    let access = tokens["access_token"].as_str().expect("token");
    let introspect = |token: &str| {
        basic(
            form("/oauth/introspect", &format!("token={token}")),
            &server.id.to_string(),
            &secret.encode(),
        )
    };

    let response = app.send(introspect(access)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let active = json(response).await;
    assert_eq!(active["active"], true);
    assert_eq!(active["token_type"], "Bearer");
    assert_eq!(active["client_id"], client.id.to_string());
    assert_eq!(active["scope"], "openid email");
    assert_eq!(active["sub"], claims(access)["sub"]);

    for inactive in [
        "",
        "garbage",
        tokens["id_token"].as_str().expect("id token"),
    ] {
        assert_eq!(
            json(app.send(introspect(inactive)).await).await,
            serde_json::json!({ "active": false })
        );
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn refresh_tokens_are_active_only_to_their_client(pool: PgPool) {
    let app = App::new(pool).await;
    let (client, secret) = confidential(&app).await;
    let (other, other_secret) = confidential(&app).await;
    let first = offline_tokens(&app, &client, Some(&secret)).await;
    let introspect = |caller: &Client, secret: &Token, token: &str| {
        basic(
            form("/oauth/introspect", &format!("token={token}")),
            &caller.id.to_string(),
            &secret.encode(),
        )
    };

    let mine = json(
        app.send(introspect(&client, &secret, &refresh_token(&first)))
            .await,
    )
    .await;
    assert_eq!(mine["active"], true);
    assert_eq!(mine["token_type"], "refresh_token");
    assert_eq!(mine["scope"], "openid email offline_access");
    assert!(mine["exp"].as_i64().expect("exp") > mine["iat"].as_i64().expect("iat"));

    let theirs = json(
        app.send(introspect(&other, &other_secret, &refresh_token(&first)))
            .await,
    )
    .await;
    assert_eq!(theirs, serde_json::json!({ "active": false }));

    let refresh = basic(
        form(
            "/oauth/token",
            &refresh_body(&client, &refresh_token(&first)),
        ),
        &client.id.to_string(),
        &secret.encode(),
    );
    assert_eq!(app.send(refresh).await.status(), StatusCode::OK);
    let rotated_away = json(
        app.send(introspect(&client, &secret, &refresh_token(&first)))
            .await,
    )
    .await;
    assert_eq!(rotated_away["active"], false);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn introspection_needs_a_confidential_client(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let response = app
        .send(form(
            "/oauth/introspect",
            &format!("token=x&client_id={}", client.id),
        ))
        .await;
    assert_oauth_error(response, StatusCode::UNAUTHORIZED, "invalid_client").await;
    let response = app.send(form("/oauth/introspect", "token=x")).await;
    assert_oauth_error(response, StatusCode::UNAUTHORIZED, "invalid_client").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn discovery_lists_the_new_endpoints(pool: PgPool) {
    let app = App::new(pool).await;
    let document = json(app.get("/.well-known/openid-configuration", None).await).await;
    assert_eq!(
        document["revocation_endpoint"],
        "http://localhost:8080/oauth/revoke"
    );
    assert_eq!(
        document["introspection_endpoint"],
        "http://localhost:8080/oauth/introspect"
    );
    assert_eq!(
        document["grant_types_supported"],
        serde_json::json!(["authorization_code", "refresh_token", "client_credentials"])
    );
    assert!(
        document["scopes_supported"]
            .as_array()
            .expect("scopes")
            .contains(&serde_json::json!("offline_access"))
    );
}

#[tokio::test]
async fn reports_an_unreachable_database() {
    let app = App::unreachable();
    let id = uuid::Uuid::nil();
    for uri in ["/oauth/revoke", "/oauth/introspect"] {
        let response = app
            .send(form(uri, &format!("token=x&client_id={id}")))
            .await;
        assert_oauth_error(
            response,
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
        )
        .await;
    }
}
