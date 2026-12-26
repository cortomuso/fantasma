mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::{
    App, CHALLENGE, ORIGIN, REDIRECT_URI, VERIFIER, assert_oauth_error, authorize, authorize_uri,
    challenge_for, claims, code, form, get, json, location, query, session_cookie, text,
    token_request, tokens,
};
use fantasma_auth::Token;
use sqlx::PgPool;

fn assert_callback_error(response: &Response, error: &str) {
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let callback = location(response);
    assert!(callback.as_str().starts_with(REDIRECT_URI), "{callback}");
    assert_eq!(query(&callback, "error").as_deref(), Some(error));
    assert_eq!(query(&callback, "state").as_deref(), Some("xyz"));
    assert_eq!(query(&callback, "iss").as_deref(), Some(ORIGIN));
}

/// Follows the login page the way a browser does: posts the form, opens the emailed link,
/// and returns the session cookie with the request the sign-in resumes.
async fn sign_in_from(app: &App, login: Response, email: &str) -> (String, String) {
    assert_eq!(login.status(), StatusCode::OK);
    let html = text(login).await;
    assert!(html.contains("Email me a sign-in link"), "{html}");
    let return_to = html
        .split("name=\"return_to\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("return_to")
        .replace("&amp;", "&");
    let body = format!(
        "email={}&return_to={}",
        url::form_urlencoded::byte_serialize(email.as_bytes()).collect::<String>(),
        url::form_urlencoded::byte_serialize(return_to.as_bytes()).collect::<String>()
    );
    let sent = app.send(form("/auth/email", &body)).await;
    assert_eq!(sent.status(), StatusCode::OK);
    let signed_in = app.sign_in(&app.outbox.token()).await;
    assert_eq!(signed_in.status(), StatusCode::SEE_OTHER);
    assert_eq!(signed_in.headers()[header::LOCATION], return_to.as_str());
    (session_cookie(&signed_in).expect("cookie"), return_to)
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn publishes_discovery_and_keys(pool: PgPool) {
    let app = App::new(pool).await;
    let response = app.get("/.well-known/openid-configuration", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let etag = response.headers()[header::ETAG].clone();
    assert!(
        response.headers()[header::CACHE_CONTROL]
            .to_str()
            .expect("cc")
            .contains("max-age")
    );
    let document = json(response).await;
    assert_eq!(document["issuer"], ORIGIN);
    assert_eq!(document["token_endpoint"], format!("{ORIGIN}/oauth/token"));
    assert_eq!(
        document["id_token_signing_alg_values_supported"],
        serde_json::json!(["ES256"])
    );

    let revalidated = app
        .send(
            Request::get("/.well-known/openid-configuration")
                .header(header::IF_NONE_MATCH, &etag)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);

    let jwks = json(app.get("/.well-known/jwks.json", None).await).await;
    let keys = jwks["keys"].as_array().expect("keys");
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0]["kty"], "EC");
    assert_eq!(keys[0]["alg"], "ES256");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn metadata_and_tokens_allow_cross_origin_apps(pool: PgPool) {
    let app = App::new(pool).await;
    let preflight = app
        .send(
            Request::options("/oauth/token")
                .header(header::ORIGIN, "https://app.example")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "content-type")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert!(preflight.status().is_success(), "{}", preflight.status());
    assert_eq!(
        preflight.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://app.example"
    );

    let response = app
        .send(
            Request::get("/.well-known/jwks.json")
                .header(header::ORIGIN, "https://app.example")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://app.example"
    );

    let account = app
        .send(
            Request::get("/account")
                .header(header::ORIGIN, "https://app.example")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert!(
        !account
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN),
        "cookie endpoints stay same-origin"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn signs_a_new_user_in_through_the_authorization_code_flow(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;

    let login = app.get(&authorize_uri(&client, ""), None).await;
    assert_eq!(login.status(), StatusCode::OK);
    let html = text(login).await;
    assert!(html.contains("Fanta App"), "{html}");
    let return_to = html
        .split("name=\"return_to\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("return_to")
        .replace("&amp;", "&");
    assert!(return_to.starts_with("/oauth/authorize?"), "{return_to}");

    let body = format!(
        "email=mario%40example.it&return_to={}",
        url::form_urlencoded::byte_serialize(return_to.as_bytes()).collect::<String>()
    );
    let sent = app.send(form("/auth/email", &body)).await;
    assert_eq!(sent.status(), StatusCode::OK);
    assert!(text(sent).await.contains("Check your inbox"));

    let signed_in = app.sign_in(&app.outbox.token()).await;
    assert_eq!(signed_in.status(), StatusCode::SEE_OTHER);
    assert_eq!(signed_in.headers()[header::LOCATION], return_to.as_str());
    let cookie = session_cookie(&signed_in).expect("cookie");

    let callback = authorize(&app, &return_to, &cookie).await;
    assert_eq!(callback.status(), StatusCode::SEE_OTHER);
    let callback = location(&callback);
    assert_eq!(query(&callback, "state").as_deref(), Some("xyz"));
    assert_eq!(query(&callback, "iss").as_deref(), Some(ORIGIN));
    let code = query(&callback, "code").expect("code");

    let response = app
        .send(form(
            "/oauth/token",
            &token_request(&client, &code, VERIFIER),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let tokens = json(response).await;
    assert_eq!(tokens["token_type"], "Bearer");
    assert_eq!(tokens["expires_in"], 900);
    assert_eq!(tokens["scope"], "openid email");

    let access = tokens["access_token"].as_str().expect("access token");
    assert_eq!(common::header(access)["typ"], "at+jwt");
    let access = claims(access);
    assert_eq!(access["iss"], ORIGIN);
    assert_eq!(access["aud"], ORIGIN);
    assert_eq!(access["client_id"], client.id.to_string());
    assert_eq!(access["scope"], "openid email");

    let id_token = tokens["id_token"].as_str().expect("id token");
    let id = claims(id_token);
    assert_eq!(id["aud"], client.id.to_string());
    assert_eq!(id["sub"], access["sub"]);
    assert_eq!(id["nonce"], "n-0S6");
    assert_eq!(id["email"], "mario@example.it");
    assert_eq!(id["email_verified"], true);
    assert!(id["auth_time"].as_i64().expect("auth_time") <= id["iat"].as_i64().expect("iat"));

    let account = json(app.account(Some(&cookie)).await).await;
    assert_eq!(id["sub"], account["id"]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn tokens_verify_against_the_published_keys(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let tokens = tokens(&app, &client).await;
    let access = tokens["access_token"].as_str().expect("access token");
    let kid = common::header(access)["kid"]
        .as_str()
        .expect("kid")
        .to_owned();
    let jwks = json(app.get("/.well-known/jwks.json", None).await).await;
    assert_eq!(jwks["keys"][0]["kid"], kid);

    let keyring = app.keys.current();
    let verified: serde_json::Value =
        fantasma_auth::jwt::verify(access, fantasma_auth::jwt::ACCESS_TOKEN, |kid| {
            keyring.verifying(kid)
        })
        .expect("signature verifies");
    assert_eq!(verified["iss"], ORIGIN);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn userinfo_answers_for_the_access_token(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let tokens = tokens(&app, &client).await;
    let bearer = format!("Bearer {}", tokens["access_token"].as_str().expect("token"));
    for method in ["GET", "POST"] {
        let response = app
            .send(
                Request::builder()
                    .method(method)
                    .uri("/oauth/userinfo")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK, "{method}");
        let info = json(response).await;
        assert_eq!(info["email"], "mario@example.it");
        assert_eq!(info["email_verified"], true);
        assert_eq!(
            info["sub"],
            claims(tokens["id_token"].as_str().expect("id"))["sub"]
        );
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn userinfo_refuses_bad_tokens(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let tokens = tokens(&app, &client).await;
    let access = tokens["access_token"].as_str().expect("token");
    let id_token = tokens["id_token"].as_str().expect("id token");

    let userinfo = |authorization: Option<String>| {
        let mut request = Request::get("/oauth/userinfo");
        if let Some(authorization) = authorization {
            request = request.header(header::AUTHORIZATION, authorization);
        }
        request.body(Body::empty()).expect("request")
    };
    let response = app.send(userinfo(None)).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");

    let (head, rest) = access.split_once('.').expect("jwt");
    let tampered = format!("{head}.e30{}", &rest[rest.find('.').expect("sig")..]);
    for bad in [
        format!("Bearer {id_token}"),
        format!("Bearer {tampered}"),
        "Bearer nope".into(),
        format!("Basic {access}"),
    ] {
        let response = app.send(userinfo(Some(bad.clone()))).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{bad}");
    }

    sqlx::query("DELETE FROM accounts")
        .execute(app.db.write())
        .await
        .expect("delete");
    let response = app.send(userinfo(Some(format!("Bearer {access}")))).await;
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "the account is gone"
    );
    assert_eq!(
        response.headers()[header::WWW_AUTHENTICATE],
        "Bearer error=\"invalid_token\""
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn plain_oauth_gets_no_id_token_and_no_userinfo(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let uri = authorize_uri(&client, "").replace("scope=openid%20email", "scope=email");
    let response = authorize(&app, &uri, &cookie).await;
    let code = query(&location(&response), "code").expect("code");
    let tokens = json(
        app.send(form(
            "/oauth/token",
            &token_request(&client, &code, VERIFIER),
        ))
        .await,
    )
    .await;
    assert_eq!(tokens["scope"], "email");
    assert!(tokens.get("id_token").is_none());
    let response = app
        .send(
            Request::get("/oauth/userinfo")
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {}", tokens["access_token"].as_str().expect("token")),
                )
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        response.headers()[header::WWW_AUTHENTICATE],
        "Bearer error=\"insufficient_scope\""
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_code_works_once_and_only_with_its_verifier(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;

    let code_a = code(&app, &client, &cookie).await;
    let wrong = challenge_for(VERIFIER).replace('E', "F");
    let response = app
        .send(form(
            "/oauth/token",
            &token_request(&client, &code_a, &format!("{VERIFIER}x")),
        ))
        .await;
    assert_oauth_error(response, StatusCode::BAD_REQUEST, "invalid_grant").await;
    let response = app
        .send(form(
            "/oauth/token",
            &token_request(&client, &code_a, VERIFIER),
        ))
        .await;
    assert_oauth_error(response, StatusCode::BAD_REQUEST, "invalid_grant").await;
    assert_ne!(wrong, CHALLENGE);

    let code_b = code(&app, &client, &cookie).await;
    let response = app
        .send(form(
            "/oauth/token",
            &token_request(&client, &code_b, VERIFIER),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = app
        .send(form(
            "/oauth/token",
            &token_request(&client, &code_b, VERIFIER),
        ))
        .await;
    assert_oauth_error(response, StatusCode::BAD_REQUEST, "invalid_grant").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_code_belongs_to_its_client_and_redirect(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let other = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;

    let code_a = code(&app, &client, &cookie).await;
    let response = app
        .send(form(
            "/oauth/token",
            &token_request(&other, &code_a, VERIFIER),
        ))
        .await;
    assert_oauth_error(response, StatusCode::BAD_REQUEST, "invalid_grant").await;

    let code_b = code(&app, &client, &cookie).await;
    let body = token_request(&client, &code_b, VERIFIER).replace("callback", "elsewhere");
    let response = app.send(form("/oauth/token", &body)).await;
    assert_oauth_error(response, StatusCode::BAD_REQUEST, "invalid_grant").await;

    let response = app
        .send(form(
            "/oauth/token",
            &token_request(&client, "not-a-code", VERIFIER),
        ))
        .await;
    assert_oauth_error(response, StatusCode::BAD_REQUEST, "invalid_grant").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn confidential_clients_must_authenticate(pool: PgPool) {
    let app = App::new(pool).await;
    let secret = Token::generate();
    let client = app
        .db
        .create_client("Server", &[REDIRECT_URI.to_owned()], Some(&secret.hash()))
        .await
        .expect("client");
    let cookie = app.signed_in("mario@example.it").await;

    let code_a = code(&app, &client, &cookie).await;
    let response = app
        .send(form(
            "/oauth/token",
            &token_request(&client, &code_a, VERIFIER),
        ))
        .await;
    assert_oauth_error(response, StatusCode::UNAUTHORIZED, "invalid_client").await;

    let wrong = Token::generate().encode();
    let response = app
        .send(form(
            "/oauth/token",
            &format!(
                "{}&client_secret={wrong}",
                token_request(&client, &code_a, VERIFIER)
            ),
        ))
        .await;
    assert_eq!(
        response.headers()[header::WWW_AUTHENTICATE],
        "Basic realm=\"fantasma\""
    );
    assert_oauth_error(response, StatusCode::UNAUTHORIZED, "invalid_client").await;

    let response = app
        .send(form(
            "/oauth/token",
            &format!(
                "{}&client_secret={}",
                token_request(&client, &code_a, VERIFIER),
                secret.encode()
            ),
        ))
        .await;
    assert_oauth_error(response, StatusCode::UNAUTHORIZED, "invalid_client").await;

    let code_b = code(&app, &client, &cookie).await;
    let basic = STANDARD.encode(format!("{}:{}", client.id, secret.encode()));
    let body =
        token_request(&client, &code_b, VERIFIER).replace(&format!("&client_id={}", client.id), "");
    let response = app
        .send(
            Request::post("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::AUTHORIZATION, format!("Basic {basic}"))
                .body(Body::from(body.clone()))
                .expect("request"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK, "client_secret_basic");

    let both = app
        .send(
            Request::post("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::AUTHORIZATION, format!("Basic {basic}"))
                .body(Body::from(format!(
                    "{body}&client_secret={}",
                    secret.encode()
                )))
                .expect("request"),
        )
        .await;
    assert_oauth_error(both, StatusCode::BAD_REQUEST, "invalid_request").await;

    let garbled = app
        .send(
            Request::post("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::AUTHORIZATION, "Basic !!!")
                .body(Body::from(body))
                .expect("request"),
        )
        .await;
    assert_oauth_error(garbled, StatusCode::UNAUTHORIZED, "invalid_client").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn public_clients_cannot_present_secrets_or_impersonate(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let code = code(&app, &client, &cookie).await;
    let with_secret = format!(
        "{}&client_secret={}",
        token_request(&client, &code, VERIFIER),
        Token::generate().encode()
    );
    let response = app.send(form("/oauth/token", &with_secret)).await;
    assert_oauth_error(response, StatusCode::UNAUTHORIZED, "invalid_client").await;

    let unknown = token_request(&client, &code, VERIFIER)
        .replace(&client.id.to_string(), &uuid::Uuid::nil().to_string());
    let response = app.send(form("/oauth/token", &unknown)).await;
    assert_oauth_error(response, StatusCode::UNAUTHORIZED, "invalid_client").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_token_endpoint_speaks_only_the_code_grant(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let response = app
        .send(form(
            "/oauth/token",
            &format!("grant_type=password&client_id={}", client.id),
        ))
        .await;
    assert_oauth_error(response, StatusCode::BAD_REQUEST, "unsupported_grant_type").await;

    let response = app
        .send(
            Request::post("/oauth/token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .expect("request"),
        )
        .await;
    assert_oauth_error(response, StatusCode::BAD_REQUEST, "invalid_request").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn untrusted_requests_are_refused_without_redirecting(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let good = authorize_uri(&client, "");
    for uri in [
        good.replace(&client.id.to_string(), "nope"),
        good.replace(&client.id.to_string(), &uuid::Uuid::nil().to_string()),
        good.replace("callback", "evil"),
        good.replace("&redirect_uri=", "&ignored="),
        format!("{good}&state=twice"),
    ] {
        let response = app.get(&uri, Some(&cookie)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
        assert!(!response.headers().contains_key(header::LOCATION));
        assert!(text(response).await.contains("Cannot sign in"));
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_client_deleted_during_the_request_is_refused_without_redirecting(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    code(&app, &client, &cookie).await;

    let uri = authorize_uri(&client, "");
    let response = app
        .send_as_it_goes("clients", get(&uri, Some(&cookie)))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.headers().contains_key(header::LOCATION));
    assert_eq!(
        text(response).await,
        text(app.get(&uri, Some(&cookie)).await).await
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_account_deleted_during_the_request_is_asked_to_sign_in(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;

    let cookie = app.signed_in("mario@example.it").await;
    code(&app, &client, &cookie).await;
    let uri = authorize_uri(&client, "");
    let response = app
        .send_as_it_goes("accounts", get(&uri, Some(&cookie)))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(text(response).await, text(app.get(&uri, None).await).await);

    let cookie = app.signed_in("mario@example.it").await;
    code(&app, &client, &cookie).await;
    let silent = authorize_uri(&client, "&prompt=none");
    let response = app
        .send_as_it_goes("accounts", get(&silent, Some(&cookie)))
        .await;
    assert_callback_error(&response, "login_required");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn invalid_requests_go_back_to_the_client(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let good = authorize_uri(&client, "");
    for (uri, error) in [
        (
            good.replace("response_type=code", "response_type=token"),
            "unsupported_response_type",
        ),
        (
            good.replace("&code_challenge_method=S256", ""),
            "invalid_request",
        ),
        (
            good.replace("code_challenge_method=S256", "code_challenge_method=plain"),
            "invalid_request",
        ),
        (good.replace(CHALLENGE, "short"), "invalid_request"),
        (
            good.replace("openid%20email", "openid%20admin"),
            "invalid_scope",
        ),
        (format!("{good}&prompt=select_account"), "invalid_request"),
    ] {
        let response = app.get(&uri, Some(&cookie)).await;
        assert_callback_error(&response, error);
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn prompt_and_max_age_control_reauthentication(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;

    let response = app.get(&authorize_uri(&client, "&prompt=none"), None).await;
    assert_callback_error(&response, "login_required");

    let cookie = app.signed_in("mario@example.it").await;
    let response = app
        .get(&authorize_uri(&client, "&prompt=none"), Some(&cookie))
        .await;
    assert_callback_error(&response, "consent_required");
    code(&app, &client, &cookie).await;
    let response = app
        .get(&authorize_uri(&client, "&prompt=none"), Some(&cookie))
        .await;
    assert!(
        query(&location(&response), "code").is_some(),
        "a live session and a standing grant need no prompt"
    );

    sqlx::query("UPDATE sessions SET created_at = created_at - interval '1 hour'")
        .execute(app.db.write())
        .await
        .expect("age");
    let response = app
        .get(&authorize_uri(&client, "&max_age=600"), Some(&cookie))
        .await;
    assert_eq!(response.status(), StatusCode::OK, "sign in again");
    assert!(text(response).await.contains("Email me a sign-in link"));
    let response = app
        .get(&authorize_uri(&client, "&max_age=7200"), Some(&cookie))
        .await;
    assert!(query(&location(&response), "code").is_some());
    let response = app
        .get(
            &authorize_uri(&client, "&prompt=none&max_age=600"),
            Some(&cookie),
        )
        .await;
    assert_callback_error(&response, "login_required");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_forced_sign_in_needs_a_new_session_and_then_completes(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let old = app.signed_in("mario@example.it").await;

    for extra in ["&prompt=login", "&max_age=0"] {
        let login = app.get(&authorize_uri(&client, extra), Some(&old)).await;
        let (cookie, return_to) = sign_in_from(&app, login, "mario@example.it").await;
        assert!(!return_to.contains("prompt="), "{return_to}");
        assert!(!return_to.contains("max_age="), "{return_to}");

        let replayed = app.get(&return_to, Some(&old)).await;
        assert_eq!(replayed.status(), StatusCode::OK);
        assert!(
            text(replayed).await.contains("Email me a sign-in link"),
            "{extra}: the session from before does not count"
        );
        let callback = authorize(&app, &return_to, &cookie).await;
        assert_eq!(callback.status(), StatusCode::SEE_OTHER, "{extra}");
        let callback = location(&callback);
        assert!(query(&callback, "code").is_some(), "{extra}");
        assert_eq!(query(&callback, "state").as_deref(), Some("xyz"));
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_forced_sign_in_still_asks_for_consent(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let old = app.signed_in("mario@example.it").await;
    authorize(&app, &authorize_uri(&client, ""), &old).await;

    let login = app
        .get(
            &authorize_uri(&client, "&prompt=consent&max_age=0"),
            Some(&old),
        )
        .await;
    let (cookie, return_to) = sign_in_from(&app, login, "mario@example.it").await;
    assert!(return_to.contains("prompt=consent"), "{return_to}");
    let consent = app.get(&return_to, Some(&cookie)).await;
    assert_eq!(consent.status(), StatusCode::OK);
    assert!(text(consent).await.contains("name=\"decision\""));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_forced_sign_in_without_a_session_resumes_plainly(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let login = app
        .get(&authorize_uri(&client, "&prompt=login"), None)
        .await;
    let (cookie, return_to) = sign_in_from(&app, login, "mario@example.it").await;
    assert!(
        !return_to.contains("fantasma_signed_in_after"),
        "{return_to}"
    );
    let callback = authorize(&app, &return_to, &cookie).await;
    assert!(query(&location(&callback), "code").is_some());
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn requests_too_long_to_resume_go_back_to_the_client(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let long_state = format!("&state2={}", "x".repeat(5000));
    let response = app.get(&authorize_uri(&client, &long_state), None).await;
    assert_callback_error(&response, "invalid_request");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn sign_in_only_returns_to_authorization_requests_or_the_account(pool: PgPool) {
    let app = App::new(pool).await;
    for return_to in [
        "https://evil.example/",
        "//evil.example/oauth/authorize?",
        "/account/grants",
        "/account?after=x",
        "/oauth/authorize?\nx",
    ] {
        let body = format!(
            "email=mario%40example.it&return_to={}",
            url::form_urlencoded::byte_serialize(return_to.as_bytes()).collect::<String>()
        );
        let response = app.send(form("/auth/email", &body)).await;
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{return_to:?}"
        );
    }
    assert_eq!(app.outbox.sent(), []);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn without_keys_tokens_are_temporarily_unavailable(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let code = code(&app, &client, &cookie).await;
    let keyless = App {
        db: app.db.clone(),
        outbox: app.outbox.clone(),
        keys: fantasma_api::Keys::default(),
    };
    let response = keyless
        .send(form(
            "/oauth/token",
            &token_request(&client, &code, VERIFIER),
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
            &token_request(&client, &code, VERIFIER),
        ))
        .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the refused exchange did not burn the code"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn refresh_rebuilds_the_keyring_only_when_keys_change(pool: PgPool) {
    let app = App::new(pool).await;
    let first = app.keys.current();
    app.keys
        .refresh(&app.db, &common::kek())
        .await
        .expect("keys");
    assert!(
        std::sync::Arc::ptr_eq(&first, &app.keys.current()),
        "nothing due, nothing changed"
    );

    sqlx::query("UPDATE signing_keys SET created_at = created_at - interval '31 days'")
        .execute(app.db.write())
        .await
        .expect("age");
    app.keys
        .refresh(&app.db, &common::kek())
        .await
        .expect("keys");
    let jwks = json(app.get("/.well-known/jwks.json", None).await).await;
    assert_eq!(
        jwks["keys"].as_array().expect("keys").len(),
        2,
        "the successor is published ahead"
    );
}

#[tokio::test]
async fn reports_an_unreachable_database() {
    let app = App::unreachable();
    let id = uuid::Uuid::nil();
    let response = app
        .get(&format!("/oauth/authorize?client_id={id}"), None)
        .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let response = app
        .send(form(
            "/oauth/token",
            &format!("grant_type=authorization_code&client_id={id}"),
        ))
        .await;
    assert_oauth_error(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        "temporarily_unavailable",
    )
    .await;
}
