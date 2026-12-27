use std::time::Duration;

use axum::extract::rejection::{FormRejection, JsonRejection};
use axum::extract::{Form, Json, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use fantasma_auth::Token;
use fantasma_store::{Added, Ceremony, Session};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use url::Url;
use utoipa::ToSchema;
use uuid::Uuid;
use webauthn_rs::prelude::{
    DiscoverableAuthentication, Passkey, PasskeyRegistration, PublicKeyCredential,
    RegisterPublicKeyCredential, Webauthn, WebauthnBuilder,
};

use crate::auth::{
    ACCOUNT_PAGE, NO_STORE, SESSION_TTL, form_token, is_recent, is_return_to, same_origin,
    same_token, session, session_cookies, session_token, unavailable,
};
use crate::pages::PASSKEYS_SCRIPT;
use crate::{AppState, Problem, cached, etag};

/// How long the browser has to answer a challenge, prompt included.
pub const CEREMONY_TTL: Duration = Duration::from_mins(5);
/// What a remove button acts on; its token is bound to this and the passkey.
const REMOVE: &str = "remove passkey";
const SCRIPT_CACHE_CONTROL: HeaderValue = HeaderValue::from_static("public, max-age=300");

/// The relying party is this server's origin, so passkeys work only on its own pages. `None`
/// when the origin has no domain (an IP address), which `WebAuthn` does not allow.
pub fn relying_party(public_url: &Url) -> Option<Webauthn> {
    let domain = public_url.domain()?;
    WebauthnBuilder::new(domain, public_url)
        .ok()?
        .rp_name("Fantasma")
        .timeout(CEREMONY_TTL)
        .build()
        .ok()
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Challenge {
    /// Send back with the browser's answer.
    #[schema(value_type = String, format = "uuid")]
    ceremony: Uuid,
    /// `{"publicKey": …}` for `navigator.credentials`, binary fields as unpadded base64url.
    #[schema(value_type = HashMap<String, Object>, additional_properties)]
    options: serde_json::Value,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct PasskeySignIn {
    #[schema(value_type = String, format = "uuid")]
    ceremony: Uuid,
    /// The `PublicKeyCredential` from `navigator.credentials.get`, binary fields as base64url.
    #[schema(value_type = HashMap<String, Object>, additional_properties)]
    credential: serde_json::Value,
    /// Where to go after signing in: an authorization request starting with `/oauth/authorize?`,
    /// or `/account`.
    #[serde(default)]
    return_to: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SignedIn {
    /// Where the browser goes next.
    redirect: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct NewPasskey {
    #[schema(value_type = String, format = "uuid")]
    ceremony: Uuid,
    /// What the user calls this passkey, to tell it apart from their others.
    #[schema(example = "Phone")]
    name: String,
    /// The `PublicKeyCredential` from `navigator.credentials.create`, binary fields as base64url.
    #[schema(value_type = HashMap<String, Object>, additional_properties)]
    credential: serde_json::Value,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PasskeyView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    name: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    last_used_at: Option<OffsetDateTime>,
}

impl From<fantasma_store::Passkey> for PasskeyView {
    fn from(passkey: fantasma_store::Passkey) -> Self {
        Self {
            id: passkey.id,
            name: passkey.name,
            created_at: passkey.created_at,
            last_used_at: passkey.last_used_at,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Passkeys {
    passkeys: Vec<PasskeyView>,
}

fn relying_party_of(state: &AppState) -> Result<&Webauthn, Problem> {
    state.webauthn.as_deref().ok_or_else(|| {
        Problem::new(StatusCode::NOT_FOUND).with_detail("passkeys need a public URL with a domain")
    })
}

fn rejected(rejection: &JsonRejection) -> Problem {
    Problem::new(rejection.status()).with_detail(rejection.body_text())
}

fn cross_origin() -> Problem {
    Problem::new(StatusCode::FORBIDDEN).with_detail("passkeys must be used from this site's pages")
}

fn not_verified() -> Problem {
    Problem::new(StatusCode::BAD_REQUEST).with_detail("the passkey could not be verified")
}

fn to_json(value: &impl Serialize) -> Result<String, Problem> {
    serde_json::to_string(value).map_err(|error| unavailable(&error))
}

fn from_json<T: DeserializeOwned>(json: &str) -> Result<T, Problem> {
    serde_json::from_str(json).map_err(|error| unavailable(&error))
}

async fn signed_in(state: &AppState, headers: &HeaderMap) -> Result<Session, Problem> {
    session(state, headers)
        .await?
        .ok_or_else(|| Problem::new(StatusCode::UNAUTHORIZED))
}

/// Adding a passkey adds a way into the account, so it needs a recent sign-in.
async fn signed_in_recently(state: &AppState, headers: &HeaderMap) -> Result<Session, Problem> {
    let session = signed_in(state, headers).await?;
    if !is_recent(&session) {
        return Err(Problem::new(StatusCode::FORBIDDEN).with_detail(
            "sign in again; adding a passkey needs a sign-in from the last 10 minutes",
        ));
    }
    Ok(session)
}

/// The script of Fantasma's own pages. Apps do not need it.
#[utoipa::path(
    get,
    path = "/passkeys.js",
    operation_id = "passkeys_script",
    tag = "auth",
    responses(
        (status = 200, description = "The script behind the passkey buttons on Fantasma's own pages", content_type = "text/javascript"),
        (status = 304, description = "The cached script is current")
    )
)]
pub async fn script(headers: HeaderMap) -> Response {
    static ETAG: std::sync::LazyLock<HeaderValue> =
        std::sync::LazyLock::new(|| etag(PASSKEYS_SCRIPT.as_bytes()));
    let mut response = cached(
        &headers,
        PASSKEYS_SCRIPT.into(),
        &ETAG,
        SCRIPT_CACHE_CONTROL,
    );
    if response.status() == StatusCode::OK {
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/javascript; charset=utf-8"),
        );
    }
    response
}

/// Starts a sign-in with whichever passkey the browser offers; nobody is named up front.
#[utoipa::path(
    post,
    path = "/auth/passkey/options",
    operation_id = "sign_in_with_passkey_options",
    tag = "auth",
    responses(
        (status = 200, description = "A challenge for `navigator.credentials.get`", body = Challenge),
        (status = 403, description = "Posted from another site", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "This server cannot use passkeys", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn sign_in_options(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    if !same_origin(&state, &headers) {
        return Err(cross_origin());
    }
    let webauthn = relying_party_of(&state)?;
    let (options, ceremony) = webauthn
        .start_discoverable_authentication()
        .map_err(|error| unavailable(&error))?;
    let mut options = serde_json::to_value(options).map_err(|error| unavailable(&error))?;
    // A button press, not the address field's autofill: the browser asks right away.
    if let Some(options) = options.as_object_mut() {
        options.remove("mediation");
    }
    let id = state
        .db
        .start_sign_in_ceremony(&to_json(&ceremony)?, CEREMONY_TTL)
        .await
        .map_err(|error| unavailable(&error))?;
    Ok((
        [(header::CACHE_CONTROL, NO_STORE)],
        Json(Challenge {
            ceremony: id,
            options,
        }),
    )
        .into_response())
}

/// Finishes a passkey sign-in: verifies the browser's answer and opens a session.
#[utoipa::path(
    post,
    path = "/auth/passkey",
    operation_id = "sign_in_with_passkey",
    tag = "auth",
    request_body = PasskeySignIn,
    responses(
        (status = 200, description = "Signed in; the session cookie is set", body = SignedIn, headers(("set-cookie" = String, description = "The session, and a cookie marking it new for five minutes"))),
        (status = 400, description = "The challenge is unknown, used or expired, or the passkey did not verify", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "Posted from another site", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "This server cannot use passkeys", body = Problem, content_type = "application/problem+json"),
        (status = 422, description = "Not a place to return to", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn sign_in(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Result<Json<PasskeySignIn>, JsonRejection>,
) -> Result<Response, Problem> {
    if !same_origin(&state, &headers) {
        return Err(cross_origin());
    }
    let webauthn = relying_party_of(&state)?;
    let Json(request) = request.map_err(|rejection| rejected(&rejection))?;
    let return_to = request.return_to.filter(|path| !path.is_empty());
    if return_to.as_deref().is_some_and(|path| !is_return_to(path)) {
        return Err(Problem::new(StatusCode::UNPROCESSABLE_ENTITY)
            .with_detail("return_to must be an authorization request or /account"));
    }
    let ceremony = state
        .db
        .take_ceremony(request.ceremony, Ceremony::Authenticate, None)
        .await
        .map_err(|error| unavailable(&error))?
        .ok_or_else(not_verified)?;
    let ceremony: DiscoverableAuthentication = from_json(&ceremony)?;
    let credential: PublicKeyCredential =
        serde_json::from_value(request.credential).map_err(|_| not_verified())?;
    let (account_id, credential_id) = webauthn
        .identify_discoverable_authentication(&credential)
        .map_err(|_| not_verified())?;
    let stored = state
        .db
        .passkey_credential(credential_id)
        .await
        .map_err(|error| unavailable(&error))?
        .filter(|stored| stored.account_id == account_id)
        .ok_or_else(not_verified)?;
    let mut passkey: Passkey = from_json(&stored.credential)?;
    let result = webauthn
        .finish_discoverable_authentication_v2(&credential, ceremony, &passkey)
        .map_err(|_| not_verified())?;
    let updated = match passkey.update_credential(&result) {
        Some(true) => Some(to_json(&passkey)?),
        _ => None,
    };
    let session = Token::generate();
    state
        .db
        .sign_in_with_passkey(stored.id, updated.as_deref(), &session.hash(), SESSION_TTL)
        .await
        .map_err(|error| unavailable(&error))?
        .ok_or_else(not_verified)?;
    Ok((
        session_cookies(&session)?,
        [(header::CACHE_CONTROL, NO_STORE)],
        Json(SignedIn {
            redirect: return_to.unwrap_or_else(|| ACCOUNT_PAGE.to_owned()),
        }),
    )
        .into_response())
}

/// The signed-in user's passkeys, oldest first.
#[utoipa::path(
    get,
    path = "/account/passkeys",
    operation_id = "list_passkeys",
    tag = "auth",
    responses(
        (status = 200, description = "Every passkey on the account; there are at most 20", body = Passkeys),
        (status = 401, description = "No valid session", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn list(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, Problem> {
    let session = signed_in(&state, &headers).await?;
    let passkeys = state
        .db
        .passkeys(session.account.id)
        .await
        .map_err(|error| unavailable(&error))?;
    Ok((
        [(header::CACHE_CONTROL, NO_STORE)],
        Json(Passkeys {
            passkeys: passkeys.into_iter().map(PasskeyView::from).collect(),
        }),
    )
        .into_response())
}

/// Starts adding a passkey to the signed-in account, which must have signed in recently.
#[utoipa::path(
    post,
    path = "/account/passkeys/options",
    operation_id = "register_passkey_options",
    tag = "auth",
    responses(
        (status = 200, description = "A challenge for `navigator.credentials.create`", body = Challenge),
        (status = 401, description = "No valid session", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "Posted from another site, or the sign-in is more than 10 minutes old", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "This server cannot use passkeys", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn register_options(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    if !same_origin(&state, &headers) {
        return Err(cross_origin());
    }
    let webauthn = relying_party_of(&state)?;
    let session = signed_in_recently(&state, &headers).await?;
    let account = &session.account;
    let held = state
        .db
        .passkeys(account.id)
        .await
        .map_err(|error| unavailable(&error))?;
    let exclude = held
        .into_iter()
        .map(|passkey| passkey.credential_id)
        .collect();
    // The user handle is the account id, which the authenticator hands back at sign-in.
    let (options, ceremony) = webauthn
        .start_passkey_registration(account.id, &account.email, &account.email, Some(exclude))
        .map_err(|error| unavailable(&error))?;
    let mut options = serde_json::to_value(options).map_err(|error| unavailable(&error))?;
    // Sign-in names nobody, so only a passkey the authenticator can find by itself will do.
    if let Some(selection) = options
        .pointer_mut("/publicKey/authenticatorSelection")
        .and_then(serde_json::Value::as_object_mut)
    {
        selection.insert("residentKey".into(), "required".into());
        selection.insert("requireResidentKey".into(), true.into());
    }
    let id = state
        .db
        .start_registration_ceremony(account.id, &to_json(&ceremony)?, CEREMONY_TTL)
        .await
        .map_err(|error| unavailable(&error))?
        .ok_or_else(|| Problem::new(StatusCode::UNAUTHORIZED))?;
    Ok((
        [(header::CACHE_CONTROL, NO_STORE)],
        Json(Challenge {
            ceremony: id,
            options,
        }),
    )
        .into_response())
}

/// Finishes adding a passkey: verifies the browser's answer and keeps the credential.
#[utoipa::path(
    post,
    path = "/account/passkeys",
    operation_id = "register_passkey",
    tag = "auth",
    request_body = NewPasskey,
    responses(
        (status = 201, description = "The passkey is on the account", body = PasskeyView),
        (status = 400, description = "The challenge is unknown, used or expired, or the passkey did not verify", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid session", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "Posted from another site, or the sign-in is more than 10 minutes old", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "This server cannot use passkeys", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "The passkey is already registered, or the account holds 20", body = Problem, content_type = "application/problem+json"),
        (status = 422, description = "The name is empty or longer than 100 characters", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn register(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Result<Json<NewPasskey>, JsonRejection>,
) -> Result<Response, Problem> {
    if !same_origin(&state, &headers) {
        return Err(cross_origin());
    }
    let webauthn = relying_party_of(&state)?;
    let session = signed_in_recently(&state, &headers).await?;
    let Json(request) = request.map_err(|rejection| rejected(&rejection))?;
    let name = request.name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(Problem::new(StatusCode::UNPROCESSABLE_ENTITY)
            .with_detail("name a passkey with 1 to 100 characters"));
    }
    let ceremony = state
        .db
        .take_ceremony(
            request.ceremony,
            Ceremony::Register,
            Some(session.account.id),
        )
        .await
        .map_err(|error| unavailable(&error))?
        .ok_or_else(not_verified)?;
    let ceremony: PasskeyRegistration = from_json(&ceremony)?;
    let credential: RegisterPublicKeyCredential =
        serde_json::from_value(request.credential).map_err(|_| not_verified())?;
    let passkey = webauthn
        .finish_passkey_registration(&credential, &ceremony)
        .map_err(|_| not_verified())?;
    let added = state
        .db
        .add_passkey(
            session.account.id,
            passkey.cred_id().as_ref(),
            name,
            &to_json(&passkey)?,
        )
        .await
        .map_err(|error| unavailable(&error))?;
    match added {
        Added::Added(passkey) => Ok((
            StatusCode::CREATED,
            [(header::CACHE_CONTROL, NO_STORE)],
            Json(PasskeyView::from(passkey)),
        )
            .into_response()),
        Added::Duplicate => {
            Err(Problem::new(StatusCode::CONFLICT)
                .with_detail("this passkey is already registered"))
        }
        Added::Full => Err(Problem::new(StatusCode::CONFLICT)
            .with_detail("an account holds at most 20 passkeys; remove one first")),
        Added::NoSuchAccount => Err(Problem::new(StatusCode::UNAUTHORIZED)),
    }
}

/// Removes a passkey from the signed-in account; sessions it opened stay open.
#[utoipa::path(
    delete,
    path = "/account/passkeys/{id}",
    operation_id = "remove_passkey",
    tag = "auth",
    params(("id" = String, Path, format = "uuid", description = "The passkey to remove")),
    responses(
        (status = 204, description = "Removed"),
        (status = 401, description = "No valid session", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "Sent from another site", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "The account holds no such passkey", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn remove(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, Problem> {
    if !same_origin(&state, &headers) {
        return Err(cross_origin());
    }
    let session = signed_in(&state, &headers).await?;
    let id = Uuid::parse_str(&id).map_err(|_| Problem::new(StatusCode::NOT_FOUND))?;
    let removed = state
        .db
        .remove_passkey(session.account.id, id)
        .await
        .map_err(|error| unavailable(&error))?;
    if removed {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(Problem::new(StatusCode::NOT_FOUND))
    }
}

/// A remove button's token, bound to the browser's session and to one passkey.
pub fn remove_token(session: &Token, id: Uuid) -> String {
    form_token(session, REMOVE, &id.to_string())
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct RemoveForm {
    /// The passkey to remove.
    #[schema(format = "uuid")]
    id: String,
    /// The anti-forgery token the account page carried.
    token: String,
}

/// The account page's remove button: what `DELETE /account/passkeys/{id}` does, for a form.
#[utoipa::path(
    post,
    path = "/account/passkeys/remove",
    operation_id = "remove_passkey_form",
    tag = "auth",
    request_body(content = RemoveForm, content_type = "application/x-www-form-urlencoded"),
    responses(
        (status = 303, description = "Removed, or there was none; back to /account"),
        (status = 403, description = "Posted from another site or without this browser's session", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn remove_form(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<RemoveForm>, FormRejection>,
) -> Result<Response, Problem> {
    let forbidden = || {
        Problem::new(StatusCode::FORBIDDEN)
            .with_detail("removals must come from this browser's account page")
    };
    if !same_origin(&state, &headers) {
        return Err(forbidden());
    }
    let Ok(Form(form)) = form else {
        return Err(forbidden());
    };
    let id = Uuid::parse_str(&form.id).map_err(|_| forbidden())?;
    let token = session_token(&headers).ok_or_else(forbidden)?;
    if !same_token(&remove_token(&token, id), &form.token) {
        return Err(forbidden());
    }
    let session = session(&state, &headers).await?.ok_or_else(forbidden)?;
    state
        .db
        .remove_passkey(session.account.id, id)
        .await
        .map_err(|error| unavailable(&error))?;
    Ok((
        [(header::CACHE_CONTROL, NO_STORE)],
        Redirect::to(ACCOUNT_PAGE),
    )
        .into_response())
}
