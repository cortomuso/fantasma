mod common;

use std::sync::Arc;

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::{
    App, ORIGIN, assert_marked_fresh, assert_problem, field, form, json, location, session_cookie,
    text,
};
use fantasma_api::{Keys, Limits, router};
use fantasma_auth::Unconfigured;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tower::ServiceExt;

/// A platform authenticator in software: one ES256 discoverable credential, user verification
/// always performed, attestation `none`.
struct Authenticator {
    key: EcdsaKeyPair,
    credential_id: [u8; 16],
    user_handle: Option<Vec<u8>>,
    /// The origin the browser reports in client data.
    origin: String,
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn unb64(text: &Value) -> Vec<u8> {
    URL_SAFE_NO_PAD
        .decode(text.as_str().expect("base64url string"))
        .expect("base64url")
}

/// The CBOR head of a byte string or text string (major type 2 or 3) of `len` bytes.
fn cbor_head(major: u8, len: usize, out: &mut Vec<u8>) {
    let major = major << 5;
    match len {
        0..24 => out.push(major | u8::try_from(len).expect("short")),
        // Additional information 24 and 25: the length follows in one or two bytes.
        24..256 => out.extend([major | 0x18, u8::try_from(len).expect("byte")]),
        _ => {
            out.push(major | 0x19);
            out.extend(u16::try_from(len).expect("u16").to_be_bytes());
        }
    }
}

fn cbor_text(text: &str, out: &mut Vec<u8>) {
    cbor_head(3, text.len(), out);
    out.extend(text.as_bytes());
}

fn cbor_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    cbor_head(2, bytes.len(), out);
    out.extend(bytes);
}

impl Authenticator {
    fn new() -> Self {
        let rng = SystemRandom::new();
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).expect("key");
        let key =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref()).expect("key");
        let mut credential_id = [0; 16];
        aws_lc_rs::rand::SecureRandom::fill(&rng, &mut credential_id).expect("random");
        Self {
            key,
            credential_id,
            user_handle: None,
            origin: ORIGIN.to_owned(),
        }
    }

    fn client_data(&self, kind: &str, challenge: &Value) -> Vec<u8> {
        json!({
            "type": kind,
            "challenge": challenge,
            "origin": self.origin,
            "crossOrigin": false,
        })
        .to_string()
        .into_bytes()
    }

    /// `rpIdHash`, flags (user present and verified, plus `extra`) and a zero signature counter.
    fn auth_data(rp_id: &str, extra: u8) -> Vec<u8> {
        let mut data = Sha256::digest(rp_id.as_bytes()).to_vec();
        data.push(0x01 | 0x04 | extra);
        data.extend(0u32.to_be_bytes());
        data
    }

    /// What `navigator.credentials.create` resolves to, as the page's script sends it.
    fn create(&mut self, options: &Value) -> Value {
        let public_key = &options["publicKey"];
        self.user_handle = Some(unb64(&public_key["user"]["id"]));
        let client_data = self.client_data("webauthn.create", &public_key["challenge"]);
        let mut auth_data = Self::auth_data(public_key["rp"]["id"].as_str().expect("rp id"), 0x40);
        auth_data.extend([0; 16]);
        auth_data.extend(
            u16::try_from(self.credential_id.len())
                .expect("len")
                .to_be_bytes(),
        );
        auth_data.extend(self.credential_id);
        let point = self.key.public_key().as_ref();
        // COSE_Key: kty EC2, alg ES256, crv P-256, x, y.
        auth_data.extend([0xa5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21]);
        cbor_bytes(&point[1..33], &mut auth_data);
        auth_data.push(0x22);
        cbor_bytes(&point[33..65], &mut auth_data);
        let mut attestation = vec![0xa3];
        cbor_text("fmt", &mut attestation);
        cbor_text("none", &mut attestation);
        cbor_text("attStmt", &mut attestation);
        attestation.push(0xa0);
        cbor_text("authData", &mut attestation);
        cbor_bytes(&auth_data, &mut attestation);
        json!({
            "id": b64(&self.credential_id),
            "rawId": b64(&self.credential_id),
            "type": "public-key",
            "response": {
                "attestationObject": b64(&attestation),
                "clientDataJSON": b64(&client_data),
                "transports": ["internal"],
            },
            "extensions": {},
        })
    }

    /// What `navigator.credentials.get` resolves to, as the page's script sends it.
    fn get(&self, options: &Value) -> Value {
        let public_key = &options["publicKey"];
        let client_data = self.client_data("webauthn.get", &public_key["challenge"]);
        let auth_data = Self::auth_data(public_key["rpId"].as_str().expect("rp id"), 0);
        let mut signed = auth_data.clone();
        signed.extend(Sha256::digest(&client_data));
        let signature = self
            .key
            .sign(&SystemRandom::new(), &signed)
            .expect("signature");
        json!({
            "id": b64(&self.credential_id),
            "rawId": b64(&self.credential_id),
            "type": "public-key",
            "response": {
                "authenticatorData": b64(&auth_data),
                "clientDataJSON": b64(&client_data),
                "signature": b64(signature.as_ref()),
                "userHandle": self.user_handle.as_deref().map(b64),
            },
            "extensions": {},
        })
    }
}

fn post_json(uri: &str, body: &Value, cookie: Option<&str>, origin: Option<&str>) -> Request<Body> {
    let mut request = Request::post(uri).header(header::CONTENT_TYPE, "application/json");
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    if let Some(origin) = origin {
        request = request.header(header::ORIGIN, origin);
    }
    request.body(Body::from(body.to_string())).expect("request")
}

/// Asks for registration options; returns the ceremony and the options.
async fn register_options(app: &App, cookie: &str) -> (Value, Value) {
    let response = app
        .send(post_json(
            "/account/passkeys/options",
            &json!({}),
            Some(cookie),
            Some(ORIGIN),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let challenge = json(response).await;
    (challenge["ceremony"].clone(), challenge["options"].clone())
}

async fn finish_registration(
    app: &App,
    cookie: &str,
    ceremony: &Value,
    name: &str,
    credential: Value,
) -> Response {
    app.send(post_json(
        "/account/passkeys",
        &json!({ "ceremony": ceremony, "name": name, "credential": credential }),
        Some(cookie),
        Some(ORIGIN),
    ))
    .await
}

async fn register(app: &App, cookie: &str, authenticator: &mut Authenticator) -> Value {
    let (ceremony, options) = register_options(app, cookie).await;
    let credential = authenticator.create(&options);
    let response = finish_registration(app, cookie, &ceremony, "Phone", credential).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    json(response).await
}

async fn sign_in_options(app: &App) -> (Value, Value) {
    let response = app
        .send(post_json(
            "/auth/passkey/options",
            &json!({}),
            None,
            Some(ORIGIN),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let challenge = json(response).await;
    (challenge["ceremony"].clone(), challenge["options"].clone())
}

async fn finish_sign_in(app: &App, ceremony: &Value, credential: Value) -> Response {
    app.send(post_json(
        "/auth/passkey",
        &json!({ "ceremony": ceremony, "credential": credential, "return_to": "/account" }),
        None,
        Some(ORIGIN),
    ))
    .await
}

async fn sign_in(app: &App, authenticator: &Authenticator) -> Response {
    let (ceremony, options) = sign_in_options(app).await;
    finish_sign_in(app, &ceremony, authenticator.get(&options)).await
}

async fn passkeys(app: &App, cookie: &str) -> Vec<Value> {
    let response = app.get("/account/passkeys", Some(cookie)).await;
    assert_eq!(response.status(), StatusCode::OK);
    json(response).await["passkeys"]
        .as_array()
        .expect("passkeys")
        .clone()
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_registered_passkey_signs_in(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let account = json(app.account(Some(&cookie)).await).await;
    let mut authenticator = Authenticator::new();

    let (ceremony, options) = register_options(&app, &cookie).await;
    let selection = &options["publicKey"]["authenticatorSelection"];
    assert_eq!(selection["residentKey"], "required");
    assert_eq!(selection["userVerification"], "required");
    assert_eq!(options["publicKey"]["rp"]["id"], "localhost");
    assert_eq!(
        unb64(&options["publicKey"]["user"]["id"]),
        uuid::Uuid::parse_str(account["id"].as_str().expect("id"))
            .expect("uuid")
            .as_bytes()
    );
    let credential = authenticator.create(&options);
    let response = finish_registration(&app, &cookie, &ceremony, "  Phone  ", credential).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let added = json(response).await;
    assert_eq!(added["name"], "Phone");
    assert_eq!(added["last_used_at"], Value::Null);

    let (ceremony, options) = sign_in_options(&app).await;
    assert!(options.get("mediation").is_none(), "{options}");
    assert_eq!(options["publicKey"]["userVerification"], "required");
    let response = finish_sign_in(&app, &ceremony, authenticator.get(&options)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_marked_fresh(&response);
    let fresh = session_cookie(&response).expect("session cookie");
    assert_ne!(fresh, cookie);
    assert_eq!(json(response).await["redirect"], "/account");
    assert_eq!(
        json(app.account(Some(&fresh)).await).await["id"],
        account["id"]
    );

    let listed = passkeys(&app, &fresh).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], added["id"]);
    assert!(listed[0]["last_used_at"].is_string(), "{listed:?}");

    // The same signed answer does not sign in twice.
    let response = finish_sign_in(&app, &ceremony, authenticator.get(&options)).await;
    assert_problem(response, StatusCode::BAD_REQUEST).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn sign_in_returns_to_authorization_requests_only(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let mut authenticator = Authenticator::new();
    register(&app, &cookie, &mut authenticator).await;
    for (return_to, status) in [
        (
            json!("https://evil.example/"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (json!("/account/grants"), StatusCode::UNPROCESSABLE_ENTITY),
        (json!("/oauth/authorize?client_id=x"), StatusCode::OK),
        (Value::Null, StatusCode::OK),
    ] {
        let (ceremony, options) = sign_in_options(&app).await;
        let response = app
            .send(post_json(
                "/auth/passkey",
                &json!({
                    "ceremony": ceremony,
                    "credential": authenticator.get(&options),
                    "return_to": return_to,
                }),
                None,
                Some(ORIGIN),
            ))
            .await;
        assert_eq!(response.status(), status, "{return_to}");
        if status == StatusCode::OK {
            let expected = return_to.as_str().unwrap_or("/account").to_owned();
            assert_eq!(json(response).await["redirect"], expected);
        }
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn refuses_answers_that_do_not_verify(pool: PgPool) {
    let app = App::new(pool).await;
    let mario = app.signed_in("mario@example.it").await;
    let luigi = app.signed_in("luigi@example.it").await;
    let mut authenticator = Authenticator::new();
    register(&app, &mario, &mut authenticator).await;

    // Signed for another site.
    let mut phished = Authenticator::new();
    register(&app, &mario, &mut phished).await;
    phished.origin = "https://evil.example".to_owned();
    assert_problem(sign_in(&app, &phished).await, StatusCode::BAD_REQUEST).await;

    // Claiming to be another account.
    let luigi_id = json(app.account(Some(&luigi)).await).await["id"]
        .as_str()
        .expect("id")
        .to_owned();
    let mut impostor = Authenticator::new();
    impostor.key = authenticator.key;
    impostor.credential_id = authenticator.credential_id;
    impostor.user_handle = Some(
        uuid::Uuid::parse_str(&luigi_id)
            .expect("uuid")
            .as_bytes()
            .to_vec(),
    );
    assert_problem(sign_in(&app, &impostor).await, StatusCode::BAD_REQUEST).await;

    // An unknown credential, an unknown ceremony and an expired one.
    assert_problem(
        sign_in(&app, &Authenticator::new()).await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    let (_, options) = sign_in_options(&app).await;
    let unknown = json!(uuid::Uuid::nil());
    assert_problem(
        finish_sign_in(&app, &unknown, phished.get(&options)).await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    let (ceremony, options) = sign_in_options(&app).await;
    sqlx::query("UPDATE webauthn_ceremonies SET expires_at = now()")
        .execute(app.db.write())
        .await
        .expect("expire");
    phished.origin = ORIGIN.to_owned();
    assert_problem(
        finish_sign_in(&app, &ceremony, phished.get(&options)).await,
        StatusCode::BAD_REQUEST,
    )
    .await;

    // Garbage in place of a credential.
    let (ceremony, _) = sign_in_options(&app).await;
    assert_problem(
        finish_sign_in(&app, &ceremony, json!({ "id": "nope" })).await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(sign_in(&app, &phished).await.status(), StatusCode::OK);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_registration_belongs_to_the_account_that_started_it(pool: PgPool) {
    let app = App::new(pool).await;
    let mario = app.signed_in("mario@example.it").await;
    let luigi = app.signed_in("luigi@example.it").await;
    let mut authenticator = Authenticator::new();
    let (ceremony, options) = register_options(&app, &mario).await;
    let credential = authenticator.create(&options);
    let response = finish_registration(&app, &luigi, &ceremony, "Phone", credential.clone()).await;
    assert_problem(response, StatusCode::BAD_REQUEST).await;
    assert_eq!(passkeys(&app, &luigi).await, Vec::<Value>::new());
    // Nor could the other account spend the challenge.
    let response = finish_registration(&app, &mario, &ceremony, "Phone", credential).await;
    assert_eq!(response.status(), StatusCode::CREATED);

    // An answer signed for another site.
    let mut phished = Authenticator::new();
    phished.origin = "https://evil.example".to_owned();
    let (ceremony, options) = register_options(&app, &mario).await;
    let credential = phished.create(&options);
    let response = finish_registration(&app, &mario, &ceremony, "Phone", credential).await;
    assert_problem(response, StatusCode::BAD_REQUEST).await;
    assert_eq!(passkeys(&app, &mario).await.len(), 1);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_credential_registers_once(pool: PgPool) {
    let app = App::new(pool).await;
    let mario = app.signed_in("mario@example.it").await;
    let luigi = app.signed_in("luigi@example.it").await;
    let mut authenticator = Authenticator::new();
    register(&app, &mario, &mut authenticator).await;

    let (ceremony, options) = register_options(&app, &mario).await;
    let excluded = options["publicKey"]["excludeCredentials"]
        .as_array()
        .expect("excluded");
    assert_eq!(excluded.len(), 1);
    assert_eq!(unb64(&excluded[0]["id"]), authenticator.credential_id);
    // An authenticator that ignores the exclusion list.
    let credential = authenticator.create(&options);
    let response = finish_registration(&app, &mario, &ceremony, "Again", credential).await;
    assert_problem(response, StatusCode::BAD_REQUEST).await;

    let (ceremony, options) = register_options(&app, &luigi).await;
    let credential = authenticator.create(&options);
    let response = finish_registration(&app, &luigi, &ceremony, "Stolen", credential).await;
    assert_problem(response, StatusCode::CONFLICT).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn names_and_numbers_of_passkeys_are_bounded(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    for name in ["", "   ", &"x".repeat(101)] {
        let (ceremony, options) = register_options(&app, &cookie).await;
        let credential = Authenticator::new().create(&options);
        let response = finish_registration(&app, &cookie, &ceremony, name, credential).await;
        assert_problem(response, StatusCode::UNPROCESSABLE_ENTITY).await;
    }
    for _ in 0..fantasma_store::MAX_PASSKEYS {
        register(&app, &cookie, &mut Authenticator::new()).await;
    }
    let (ceremony, options) = register_options(&app, &cookie).await;
    let credential = Authenticator::new().create(&options);
    let response = finish_registration(&app, &cookie, &ceremony, "One more", credential).await;
    assert_problem(response, StatusCode::CONFLICT).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn passkey_endpoints_refuse_other_sites_and_strangers(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let evil = Some("https://evil.example");
    for uri in [
        "/auth/passkey/options",
        "/auth/passkey",
        "/account/passkeys/options",
        "/account/passkeys",
    ] {
        let response = app
            .send(post_json(uri, &json!({}), Some(&cookie), evil))
            .await;
        assert_problem(response, StatusCode::FORBIDDEN).await;
    }
    let response = app
        .send(
            Request::delete(format!("/account/passkeys/{}", uuid::Uuid::nil()))
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_problem(response, StatusCode::FORBIDDEN).await;

    for uri in ["/account/passkeys/options", "/account/passkeys"] {
        let response = app
            .send(post_json(uri, &json!({}), None, Some(ORIGIN)))
            .await;
        assert_problem(response, StatusCode::UNAUTHORIZED).await;
    }
    assert_problem(
        app.get("/account/passkeys", None).await,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    let response = app
        .send(post_json(
            "/auth/passkey",
            &json!({ "nope": true }),
            None,
            Some(ORIGIN),
        ))
        .await;
    assert_problem(response, StatusCode::UNPROCESSABLE_ENTITY).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_account_starts_no_registration_as_it_is_deleted(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let options = || {
        post_json(
            "/account/passkeys/options",
            &json!({}),
            Some(&cookie),
            Some(ORIGIN),
        )
    };
    let response = app.send_as_it_goes("accounts", options()).await;
    assert_eq!(
        assert_problem(response, StatusCode::UNAUTHORIZED).await,
        json(app.send(options()).await).await
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_account_adds_no_passkey_as_it_is_deleted(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let (ceremony, options) = register_options(&app, &cookie).await;
    let credential = Authenticator::new().create(&options);
    let register = || {
        post_json(
            "/account/passkeys",
            &json!({ "ceremony": ceremony, "name": "Phone", "credential": credential }),
            Some(&cookie),
            Some(ORIGIN),
        )
    };
    let response = app.send_as_it_goes("accounts", register()).await;
    assert_eq!(
        assert_problem(response, StatusCode::UNAUTHORIZED).await,
        json(app.send(register()).await).await
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn removing_a_passkey_stops_it_signing_in(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let luigi = app.signed_in("luigi@example.it").await;
    let mut phone = Authenticator::new();
    let mut laptop = Authenticator::new();
    let phone_id = register(&app, &cookie, &mut phone).await["id"].clone();
    register(&app, &cookie, &mut laptop).await;

    let delete = |id: &Value, cookie: &str| {
        Request::delete(format!(
            "/account/passkeys/{}",
            id.as_str().unwrap_or("nope")
        ))
        .header(header::COOKIE, cookie)
        .header(header::ORIGIN, ORIGIN)
        .body(Body::empty())
        .expect("request")
    };
    assert_problem(
        app.send(delete(&phone_id, &luigi)).await,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(
        app.send(delete(&phone_id, &cookie)).await.status(),
        StatusCode::NO_CONTENT
    );
    assert_problem(
        app.send(delete(&phone_id, &cookie)).await,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_problem(
        app.send(delete(&json!("nope"), &cookie)).await,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_problem(sign_in(&app, &phone).await, StatusCode::BAD_REQUEST).await;

    // The account page's remove button.
    let html = text(page(&app, "/account", Some(&cookie)).await).await;
    let id = field(&html, "id");
    let token = field(&html, "token");
    let remove = |body: String, origin: &str| {
        let mut request = form("/account/passkeys/remove", &body);
        request
            .headers_mut()
            .insert(header::COOKIE, cookie.parse().expect("cookie"));
        request
            .headers_mut()
            .insert(header::ORIGIN, origin.parse().expect("origin"));
        request
    };
    for (body, origin) in [
        (format!("id={id}&token={token}"), "https://evil.example"),
        (format!("id={id}&token=x"), ORIGIN),
        (format!("id={}&token={token}", uuid::Uuid::nil()), ORIGIN),
        (format!("id=nope&token={token}"), ORIGIN),
        ("id=".to_owned(), ORIGIN),
    ] {
        assert_problem(app.send(remove(body, origin)).await, StatusCode::FORBIDDEN).await;
    }
    assert_eq!(sign_in(&app, &laptop).await.status(), StatusCode::OK);
    let response = app
        .send(remove(format!("id={id}&token={token}"), ORIGIN))
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response).path(), "/account");
    assert_eq!(passkeys(&app, &cookie).await, Vec::<Value>::new());
    assert_problem(sign_in(&app, &laptop).await, StatusCode::BAD_REQUEST).await;
}

async fn page(app: &App, uri: &str, cookie: Option<&str>) -> Response {
    let mut request = Request::get(uri).header(header::ACCEPT, "text/html");
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    app.send(request.body(Body::empty()).expect("request"))
        .await
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn pages_offer_passkeys_with_our_script_only(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let scripted = "default-src 'none'; script-src 'self'; connect-src 'self'; \
                    form-action 'self'; frame-ancestors 'none'";

    let response = app.get(&common::authorize_uri(&client, ""), None).await;
    assert_eq!(
        response.headers()[header::CONTENT_SECURITY_POLICY],
        scripted
    );
    let html = text(response).await;
    assert!(
        html.contains("<script src=\"/passkeys.js\" defer></script>"),
        "{html}"
    );
    assert!(
        html.contains("id=\"passkey-sign-in\" data-return-to=\"/oauth/authorize?"),
        "{html}"
    );

    let response = page(&app, "/account", None).await;
    assert_eq!(
        response.headers()[header::CONTENT_SECURITY_POLICY],
        scripted
    );
    assert!(text(response).await.contains("data-return-to=\"/account\""));

    let cookie = app.signed_in("mario@example.it").await;
    let html = text(page(&app, "/account", Some(&cookie)).await).await;
    assert!(html.contains("You have no passkeys yet."), "{html}");
    assert!(html.contains("id=\"passkey-add\""), "{html}");
    let mut authenticator = Authenticator::new();
    let (ceremony, options) = register_options(&app, &cookie).await;
    let credential = authenticator.create(&options);
    let response = finish_registration(&app, &cookie, &ceremony, "<b>Phone</b>", credential).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let html = text(page(&app, "/account", Some(&cookie)).await).await;
    assert!(html.contains("<h3>&lt;b&gt;Phone&lt;/b&gt;</h3>"), "{html}");
    assert!(html.contains("never used"), "{html}");

    let response = app.get("/passkeys.js", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/javascript; charset=utf-8"
    );
    let etag = response.headers()[header::ETAG].clone();
    assert!(text(response).await.contains("navigator.credentials.get"));
    let response = app
        .send(
            Request::get("/passkeys.js")
                .header(header::IF_NONE_MATCH, etag)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn without_a_domain_there_are_no_passkeys(pool: PgPool) {
    let mut config = common::config(std::time::Duration::from_secs(5));
    config.public_url = url::Url::parse("http://127.0.0.1:8080").expect("url");
    let app = router(
        fantasma_store::Db::from_pool(pool),
        Arc::new(Unconfigured),
        Keys::default(),
        Limits::default(),
        &config,
    );
    let response = app
        .oneshot(post_json(
            "/auth/passkey/options",
            &json!({}),
            None,
            Some("http://127.0.0.1:8080"),
        ))
        .await
        .expect("response");
    assert_problem(response, StatusCode::NOT_FOUND).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn adding_a_passkey_needs_a_recent_sign_in(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let (ceremony, options) = register_options(&app, &cookie).await;
    sqlx::query("UPDATE sessions SET created_at = created_at - make_interval(secs => $1)")
        .bind((fantasma_api::RECENT_SIGN_IN + std::time::Duration::from_secs(1)).as_secs_f64())
        .execute(app.db.write())
        .await
        .expect("age");

    let response = app
        .send(post_json(
            "/account/passkeys/options",
            &json!({}),
            Some(&cookie),
            Some(ORIGIN),
        ))
        .await;
    let problem = assert_problem(response, StatusCode::FORBIDDEN).await;
    assert!(
        problem["detail"]
            .as_str()
            .expect("detail")
            .contains("sign in again"),
        "{problem}"
    );
    // A challenge fetched in time cannot be finished once the sign-in is too old.
    let credential = Authenticator::new().create(&options);
    let response = finish_registration(&app, &cookie, &ceremony, "Phone", credential).await;
    assert_problem(response, StatusCode::FORBIDDEN).await;

    let html = text(page(&app, "/account", Some(&cookie)).await).await;
    assert!(!html.contains("id=\"passkey-add\""), "{html}");
    assert!(
        html.contains("To add a passkey, sign out and sign in again"),
        "{html}"
    );
    // Signing in with a passkey already held still works.
    assert_eq!(passkeys(&app, &cookie).await, Vec::<Value>::new());
}
