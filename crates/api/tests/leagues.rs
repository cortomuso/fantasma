mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use common::{App, access_token, assert_problem, json};
use fantasma_store::Client;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const READ_WRITE: &str = "leagues:read leagues:write";
/// A well-formed id that names nothing.
const MISSING: &str = "01a276f3-0000-7000-8000-000000000000";

struct Player {
    token: String,
}

impl Player {
    async fn new(app: &App, client: &Client, email: &str) -> Self {
        Self {
            token: access_token(app, client, email, READ_WRITE).await,
        }
    }
}

async fn call(
    app: &App,
    method: Method,
    uri: &str,
    player: &Player,
    body: Option<Value>,
) -> Response {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", player.token));
    let request = match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    };
    app.send(request.expect("request")).await
}

async fn ok(response: Response, status: StatusCode) -> Value {
    assert_eq!(response.status(), status);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    json(response).await
}

/// Mario's league, which Luigi joins through an invite. Returns the league as Mario sees it and
/// as Luigi sees it.
async fn league_with_two(app: &App, mario: &Player, luigi: &Player) -> (Value, Value) {
    let league = ok(
        call(
            app,
            Method::POST,
            "/v1/leagues",
            mario,
            Some(json!({"name": "Fantacalcio del bar", "display_name": "Mario"})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    let id = league["id"].as_str().expect("id");
    let invite = ok(
        call(
            app,
            Method::POST,
            &format!("/v1/leagues/{id}/invites"),
            mario,
            Some(json!({})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    let joined = ok(
        call(
            app,
            Method::POST,
            "/v1/invites/accept",
            luigi,
            Some(json!({"code": invite["code"], "display_name": "Luigi"})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    (league, joined)
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_user_creates_lists_and_renames_a_league(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let mario = Player::new(&app, &client, "mario@example.it").await;

    let created = ok(
        call(
            &app,
            Method::POST,
            "/v1/leagues",
            &mario,
            Some(json!({"name": "  Fantacalcio del bar ", "display_name": "Mario"})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(created["name"], "Fantacalcio del bar");
    assert_eq!(created["role"], "owner");
    let id = created["id"].as_str().expect("id");

    let page = ok(
        call(&app, Method::GET, "/v1/leagues", &mario, None).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(page["leagues"], json!([created]));
    assert!(page.get("next").is_none());

    let renamed = ok(
        call(
            &app,
            Method::PATCH,
            &format!("/v1/leagues/{id}"),
            &mario,
            Some(json!({"name": "Lega dei campioni"})),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(renamed["name"], "Lega dei campioni");
    let read = ok(
        call(
            &app,
            Method::GET,
            &format!("/v1/leagues/{id}"),
            &mario,
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(read, renamed);

    let members = ok(
        call(
            &app,
            Method::GET,
            &format!("/v1/leagues/{id}/members"),
            &mario,
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(members["members"][0]["display_name"], "Mario");
    assert_eq!(members["members"][0]["id"], created["member_id"]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn names_must_fit(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let mario = Player::new(&app, &client, "mario@example.it").await;
    for body in [
        json!({"name": "   ", "display_name": "Mario"}),
        json!({"name": "x".repeat(81), "display_name": "Mario"}),
        json!({"name": "Lega", "display_name": "x".repeat(41)}),
        json!({"name": "Le\0ga", "display_name": "Mario"}),
        json!({"name": "Lega"}),
    ] {
        assert_problem(
            call(&app, Method::POST, "/v1/leagues", &mario, Some(body)).await,
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn league_routes_need_a_token_with_the_scope(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let unauthenticated = app
        .send(
            Request::get("/v1/leagues")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        unauthenticated.headers()[header::WWW_AUTHENTICATE],
        "Bearer"
    );

    let reader = Player {
        token: access_token(&app, &client, "mario@example.it", "leagues:read").await,
    };
    assert_eq!(
        call(&app, Method::GET, "/v1/leagues", &reader, None)
            .await
            .status(),
        StatusCode::OK
    );
    let refused = call(
        &app,
        Method::POST,
        "/v1/leagues",
        &reader,
        Some(json!({"name": "Lega", "display_name": "Mario"})),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        refused.headers()[header::WWW_AUTHENTICATE],
        "Bearer error=\"insufficient_scope\""
    );

    let forged = Player {
        token: "not-a-token".into(),
    };
    assert_eq!(
        call(&app, Method::GET, "/v1/leagues", &forged, None)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn outsiders_find_nothing(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let mario = Player::new(&app, &client, "mario@example.it").await;
    let luigi = Player::new(&app, &client, "luigi@example.it").await;
    let peach = Player::new(&app, &client, "peach@example.it").await;
    let (league, joined) = league_with_two(&app, &mario, &luigi).await;
    let id = league["id"].as_str().expect("id");
    let member = joined["member_id"].as_str().expect("member");

    for (method, uri) in [
        (Method::GET, format!("/v1/leagues/{id}")),
        (Method::GET, format!("/v1/leagues/{MISSING}")),
        (Method::GET, "/v1/leagues/not-an-id".to_owned()),
        (Method::DELETE, format!("/v1/leagues/{id}")),
        (Method::GET, format!("/v1/leagues/{id}/members")),
        (Method::DELETE, format!("/v1/leagues/{id}/members/{member}")),
        (Method::GET, format!("/v1/leagues/{id}/invites")),
        (Method::GET, format!("/v1/leagues/{id}/seasons")),
    ] {
        assert_eq!(
            call(&app, method.clone(), &uri, &peach, None)
                .await
                .status(),
            StatusCode::NOT_FOUND,
            "{method} {uri}"
        );
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn plain_members_cannot_run_the_league(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let mario = Player::new(&app, &client, "mario@example.it").await;
    let luigi = Player::new(&app, &client, "luigi@example.it").await;
    let (league, joined) = league_with_two(&app, &mario, &luigi).await;
    assert_eq!(joined["role"], "member");
    let id = league["id"].as_str().expect("id");
    let owner = league["member_id"].as_str().expect("owner");

    for (method, uri, body) in [
        (
            Method::PATCH,
            format!("/v1/leagues/{id}"),
            Some(json!({"name": "Mine"})),
        ),
        (Method::DELETE, format!("/v1/leagues/{id}"), None),
        (
            Method::POST,
            format!("/v1/leagues/{id}/invites"),
            Some(json!({})),
        ),
        (Method::GET, format!("/v1/leagues/{id}/invites"), None),
        (
            Method::DELETE,
            format!("/v1/leagues/{id}/members/{owner}"),
            None,
        ),
        (
            Method::PATCH,
            format!("/v1/leagues/{id}/members/{owner}"),
            Some(json!({"role": "member"})),
        ),
        (
            Method::POST,
            format!("/v1/leagues/{id}/owner"),
            Some(json!({"member_id": joined["member_id"]})),
        ),
        (
            Method::POST,
            format!("/v1/leagues/{id}/seasons"),
            Some(json!({"season_id": MISSING})),
        ),
    ] {
        assert_problem(
            call(&app, method.clone(), &uri, &luigi, body).await,
            StatusCode::FORBIDDEN,
        )
        .await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_owner_appoints_admins_who_remove_members(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let mario = Player::new(&app, &client, "mario@example.it").await;
    let luigi = Player::new(&app, &client, "luigi@example.it").await;
    let peach = Player::new(&app, &client, "peach@example.it").await;
    let (league, joined) = league_with_two(&app, &mario, &luigi).await;
    let id = league["id"].as_str().expect("id");
    let luigi_id = joined["member_id"].as_str().expect("luigi");

    let promoted = ok(
        call(
            &app,
            Method::PATCH,
            &format!("/v1/leagues/{id}/members/{luigi_id}"),
            &mario,
            Some(json!({"role": "admin"})),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(promoted["role"], "admin");
    assert_problem(
        call(
            &app,
            Method::PATCH,
            &format!("/v1/leagues/{id}/members/{luigi_id}"),
            &mario,
            Some(json!({"role": "owner"})),
        )
        .await,
        StatusCode::BAD_REQUEST,
    )
    .await;

    let invite = ok(
        call(
            &app,
            Method::POST,
            &format!("/v1/leagues/{id}/invites"),
            &luigi,
            Some(json!({})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    let peach_joined = ok(
        call(
            &app,
            Method::POST,
            "/v1/invites/accept",
            &peach,
            Some(json!({"code": invite["code"], "display_name": "Peach"})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    let peach_id = peach_joined["member_id"].as_str().expect("peach");
    let owner = league["member_id"].as_str().expect("owner");
    assert_problem(
        call(
            &app,
            Method::DELETE,
            &format!("/v1/leagues/{id}/members/{owner}"),
            &luigi,
            None,
        )
        .await,
        StatusCode::FORBIDDEN,
    )
    .await;
    let removed = call(
        &app,
        Method::DELETE,
        &format!("/v1/leagues/{id}/members/{peach_id}"),
        &luigi,
        None,
    )
    .await;
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        call(
            &app,
            Method::GET,
            &format!("/v1/leagues/{id}"),
            &peach,
            None
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_owner_hands_over_before_leaving(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let mario = Player::new(&app, &client, "mario@example.it").await;
    let luigi = Player::new(&app, &client, "luigi@example.it").await;
    let (league, joined) = league_with_two(&app, &mario, &luigi).await;
    let id = league["id"].as_str().expect("id");
    let owner = league["member_id"].as_str().expect("owner");

    assert_problem(
        call(
            &app,
            Method::DELETE,
            &format!("/v1/leagues/{id}/members/{owner}"),
            &mario,
            None,
        )
        .await,
        StatusCode::CONFLICT,
    )
    .await;
    assert_problem(
        call(
            &app,
            Method::POST,
            &format!("/v1/leagues/{id}/owner"),
            &mario,
            Some(json!({"member_id": MISSING})),
        )
        .await,
        StatusCode::NOT_FOUND,
    )
    .await;
    let handed = call(
        &app,
        Method::POST,
        &format!("/v1/leagues/{id}/owner"),
        &mario,
        Some(json!({"member_id": joined["member_id"]})),
    )
    .await;
    assert_eq!(handed.status(), StatusCode::NO_CONTENT);
    let left = call(
        &app,
        Method::DELETE,
        &format!("/v1/leagues/{id}/members/{owner}"),
        &mario,
        None,
    )
    .await;
    assert_eq!(left.status(), StatusCode::NO_CONTENT);
    let seen = ok(
        call(
            &app,
            Method::GET,
            &format!("/v1/leagues/{id}"),
            &luigi,
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(seen["role"], "owner");

    let deleted = call(
        &app,
        Method::DELETE,
        &format!("/v1/leagues/{id}"),
        &luigi,
        None,
    )
    .await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        call(
            &app,
            Method::GET,
            &format!("/v1/leagues/{id}"),
            &luigi,
            None
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn invite_codes_show_once_and_stop_when_revoked(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let mario = Player::new(&app, &client, "mario@example.it").await;
    let luigi = Player::new(&app, &client, "luigi@example.it").await;
    let created = ok(
        call(
            &app,
            Method::POST,
            "/v1/leagues",
            &mario,
            Some(json!({"name": "Lega", "display_name": "Mario"})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    let id = created["id"].as_str().expect("id");
    for body in [
        json!({"expires_in_hours": 0}),
        json!({"expires_in_hours": 721}),
        json!({"max_uses": 0}),
    ] {
        assert_problem(
            call(
                &app,
                Method::POST,
                &format!("/v1/leagues/{id}/invites"),
                &mario,
                Some(body),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    let invite = ok(
        call(
            &app,
            Method::POST,
            &format!("/v1/leagues/{id}/invites"),
            &mario,
            Some(json!({"expires_in_hours": 2, "max_uses": 5})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(invite["max_uses"], 5);
    assert_eq!(invite["uses"], 0);
    let listed = ok(
        call(
            &app,
            Method::GET,
            &format!("/v1/leagues/{id}/invites"),
            &mario,
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(listed["invites"].as_array().expect("invites").len(), 1);
    assert!(listed["invites"][0].get("code").is_none());

    let invite_id = invite["id"].as_str().expect("invite");
    let revoked = call(
        &app,
        Method::DELETE,
        &format!("/v1/leagues/{id}/invites/{invite_id}"),
        &mario,
        None,
    )
    .await;
    assert_eq!(revoked.status(), StatusCode::NO_CONTENT);
    for code in [invite["code"].clone(), json!("garbage")] {
        assert_problem(
            call(
                &app,
                Method::POST,
                "/v1/invites/accept",
                &luigi,
                Some(json!({"code": code, "display_name": "Luigi"})),
            )
            .await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn members_cannot_join_twice(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let mario = Player::new(&app, &client, "mario@example.it").await;
    let luigi = Player::new(&app, &client, "luigi@example.it").await;
    let (league, _) = league_with_two(&app, &mario, &luigi).await;
    let id = league["id"].as_str().expect("id");
    let invite = ok(
        call(
            &app,
            Method::POST,
            &format!("/v1/leagues/{id}/invites"),
            &mario,
            Some(json!({})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    assert_problem(
        call(
            &app,
            Method::POST,
            "/v1/invites/accept",
            &luigi,
            Some(json!({"code": invite["code"], "display_name": "Luigi"})),
        )
        .await,
        StatusCode::CONFLICT,
    )
    .await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_league_enters_registry_seasons(pool: PgPool) {
    let app = App::new(pool.clone()).await;
    let client = app.public_client().await;
    let mario = Player::new(&app, &client, "mario@example.it").await;
    let season: Uuid = sqlx::query_scalar(
        "WITH serie_a AS (
             INSERT INTO competitions (name, source, source_id, licence)
             VALUES ('Serie A', 'wikidata', 'Q15804', 'CC0-1.0') RETURNING id
         )
         INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
         SELECT id, '2026-27', '2026-08-23', '2027-05-30', 'wikidata', 'Q1', 'CC0-1.0' FROM serie_a
         RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("season");
    let created = ok(
        call(
            &app,
            Method::POST,
            "/v1/leagues",
            &mario,
            Some(json!({"name": "Lega", "display_name": "Mario"})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    let seasons = format!(
        "/v1/leagues/{}/seasons",
        created["id"].as_str().expect("id")
    );

    let added = ok(
        call(
            &app,
            Method::POST,
            &seasons,
            &mario,
            Some(json!({"season_id": season})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(added["season_id"], season.to_string());
    assert_problem(
        call(
            &app,
            Method::POST,
            &seasons,
            &mario,
            Some(json!({"season_id": season})),
        )
        .await,
        StatusCode::CONFLICT,
    )
    .await;
    assert_problem(
        call(
            &app,
            Method::POST,
            &seasons,
            &mario,
            Some(json!({"season_id": MISSING})),
        )
        .await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    let page = ok(
        call(&app, Method::GET, &seasons, &mario, None).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(page["seasons"], json!([added]));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn browser_apps_on_any_origin_reach_leagues(pool: PgPool) {
    let app = App::new(pool).await;
    let preflight = app
        .send(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/v1/leagues/abc/members/def")
                .header(header::ORIGIN, "https://app.example")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "DELETE")
                .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(preflight.status(), StatusCode::OK);
    assert_eq!(
        preflight.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://app.example"
    );
    let methods = preflight.headers()[header::ACCESS_CONTROL_ALLOW_METHODS]
        .to_str()
        .expect("methods");
    for method in ["PUT", "PATCH", "DELETE"] {
        assert!(methods.contains(method), "{methods}");
    }
    let account = app
        .send(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/account")
                .header(header::ORIGIN, "https://app.example")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "DELETE")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert!(
        account
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );
}
