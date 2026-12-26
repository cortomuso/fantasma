mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use common::{
    App, ORIGIN, VERIFIER, access_token, assert_problem, authorize, authorize_uri, claims, field,
    form, json, location, query, text, token_request,
};
use fantasma_api::{RECENT_SIGN_IN, SESSION_COOKIE};
use fantasma_store::{AddedSeason, Client, CreatedPublisher, CreatedTeam};
use serde_json::json;
use sqlx::PgPool;

const OFFLINE: &str = "scope=openid%20email%20offline_access";

/// Signs `cookie`'s user in to `client` with `offline_access`; returns the token response.
async fn connect(app: &App, client: &Client, cookie: &str) -> serde_json::Value {
    let uri = authorize_uri(client, "").replace("scope=openid%20email", OFFLINE);
    let response = authorize(app, &uri, cookie).await;
    let code = query(&location(&response), "code").expect("code");
    let response = app
        .send(form(
            "/oauth/token",
            &token_request(client, &code, VERIFIER),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    json(response).await
}

async fn account_id(app: &App, cookie: &str) -> uuid::Uuid {
    let account = json(app.account(Some(cookie)).await).await;
    uuid::Uuid::parse_str(account["id"].as_str().expect("id")).expect("uuid")
}

/// Makes every session look as if it signed in `RECENT_SIGN_IN` and a minute ago.
async fn age_sessions(app: &App) {
    sqlx::query("UPDATE sessions SET created_at = created_at - make_interval(secs => $1)")
        .bind((RECENT_SIGN_IN + std::time::Duration::from_mins(1)).as_secs_f64())
        .execute(app.db.write())
        .await
        .expect("age");
}

fn delete(cookie: Option<&str>, origin: Option<&str>) -> Request<Body> {
    let mut request = Request::delete("/account");
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    if let Some(origin) = origin {
        request = request.header(header::ORIGIN, origin);
    }
    request.body(Body::empty()).expect("request")
}

fn delete_form(body: &str, cookie: &str, origin: &str) -> Request<Body> {
    let mut request = form("/account/delete", body);
    request
        .headers_mut()
        .insert(header::COOKIE, cookie.parse().expect("cookie"));
    request
        .headers_mut()
        .insert(header::ORIGIN, origin.parse().expect("origin"));
    request
}

async fn account_page(app: &App, cookie: &str) -> String {
    let response = app
        .send(
            Request::get("/account")
                .header(header::ACCEPT, "text/html")
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    text(response).await
}

fn assert_cleared(response: &Response) {
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .expect("cookie");
    assert!(
        cookie.starts_with(&format!("{SESSION_COOKIE}=;")) && cookie.contains("Max-Age=0"),
        "{cookie}"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn exports_everything_but_secrets(pool: PgPool) {
    let app = App::new(pool).await;
    assert_problem(
        app.get("/account/export", None).await,
        StatusCode::UNAUTHORIZED,
    )
    .await;

    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let tokens = connect(&app, &client, &cookie).await;
    let account_id = json(app.account(Some(&cookie)).await).await["id"].clone();
    let mario = uuid::Uuid::parse_str(account_id.as_str().expect("id")).expect("uuid");
    app.db
        .add_passkey(
            mario,
            b"phone",
            "Phone",
            r#"{"cred": {"secret-ish": true}}"#,
        )
        .await
        .expect("passkey");
    let league = app
        .db
        .create_league(mario, "Fantacalcio del bar", "Mario")
        .await
        .expect("league")
        .expect("account");
    let season_id: uuid::Uuid = sqlx::query_scalar(
        "WITH serie_a AS (
             INSERT INTO competitions (name, source, source_id, licence)
             VALUES ('Serie A', 'wikidata', 'Q15804', 'CC0-1.0') RETURNING id
         )
         INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
         SELECT id, '2026-27', '2026-08-23', '2027-05-30', 'wikidata', 'Q1', 'CC0-1.0' FROM serie_a
         RETURNING id",
    )
    .fetch_one(app.db.write())
    .await
    .expect("season");
    let Ok(AddedSeason::Added(league_season)) = app
        .db
        .add_season(mario, league.id, season_id, 1, "{}")
        .await
        .expect("add season")
    else {
        panic!("season not added");
    };
    let Ok(CreatedTeam::Created(team)) = app
        .db
        .create_team(mario, league.id, league_season.id, None, "Real Mario")
        .await
        .expect("create team")
    else {
        panic!("team not created");
    };
    let player = uuid::Uuid::from_u128(7);
    sqlx::query(
        "INSERT INTO lineups (team_id, matchday, version, starters, bench, rules_version, late,
                              submitted_by, submitted_at)
         VALUES ($1, 3, 1, ARRAY[$2], '{}', 1, false, $3, '2026-09-12T10:00:00Z')",
    )
    .bind(team.id)
    .bind(player)
    .bind(league.member_id)
    .execute(app.db.write())
    .await
    .expect("lineup");
    let Ok(CreatedPublisher::Created(publisher)) =
        app.db.create_publisher(mario, "Voti del bar").await
    else {
        panic!("publisher not created");
    };
    let set_id: uuid::Uuid = sqlx::query_scalar(
        "WITH matchday AS (
             INSERT INTO matchdays (season_id, number, source, licence)
             VALUES ($2, 3, 'openfootball', 'CC0-1.0')
         ), formula AS (
             INSERT INTO fantavoto_formulas (hash, source) VALUES (sha256('vote'), 'vote')
         )
         INSERT INTO fantavoti_sets (publisher_id, season_id, matchday, formula_hash, version,
                                     players, fantavoti, final, published_at)
         VALUES ($1, $2, 3, sha256('vote'), 1, ARRAY[$3], '{650}', true, '2026-09-15T10:00:00Z')
         RETURNING id",
    )
    .bind(publisher.id)
    .bind(season_id)
    .bind(player)
    .fetch_one(app.db.write())
    .await
    .expect("set");

    sqlx::query(
        "WITH run AS (
             INSERT INTO scoring_runs (league_season_id, matchday, version, set_id, rules_version,
                                       deadline, requested_by, scored_at)
             VALUES ($1, 3, 1, $2, 1, '2026-09-12T18:00:00Z', $3, '2026-09-15T10:05:00Z')
             RETURNING league_season_id, matchday, version
         )
         INSERT INTO team_scores (league_season_id, matchday, version, team_id, lineup_matchday,
                                  lineup_version, fielded, fantavoti, total)
         SELECT league_season_id, matchday, version, $4, 3, 1, ARRAY[$5], '{650}', 650 FROM run",
    )
    .bind(league_season.id)
    .bind(set_id)
    .bind(league.member_id)
    .bind(team.id)
    .bind(player)
    .execute(app.db.write())
    .await
    .expect("run");

    let response = app.get("/account/export", Some(&cookie)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        response.headers()[header::CONTENT_DISPOSITION],
        "attachment; filename=\"fantasma-account.json\""
    );
    let raw = text(response).await;
    let export: serde_json::Value = serde_json::from_str(&raw).expect("json");
    assert_eq!(export["format"], "fantasma.account-export");
    assert_eq!(export["version"], 1);
    assert_eq!(export["account"]["id"], account_id);
    assert_eq!(export["account"]["email"], "mario@example.it");
    assert_eq!(export["sessions"].as_array().expect("sessions").len(), 1);
    assert_eq!(export["passkeys"][0]["name"], "Phone");
    assert_eq!(export["grants"][0]["client_name"], "Fanta App");
    assert_eq!(
        export["refresh_tokens"][0]["scope"],
        "openid email offline_access"
    );
    assert_eq!(
        export["memberships"],
        json!([{
            "league_id": league.id,
            "league_name": "Fantacalcio del bar",
            "member_id": league.member_id,
            "display_name": "Mario",
            "role": "owner",
            "joined_at": export["memberships"][0]["joined_at"],
        }])
    );
    assert_eq!(
        export["teams"],
        json!([{
            "team_id": team.id,
            "league_id": league.id,
            "league_season_id": league_season.id,
            "name": "Real Mario",
            "created_at": export["teams"][0]["created_at"],
        }])
    );
    assert_eq!(
        export["lineups"],
        json!([{
            "team_id": team.id,
            "league_id": league.id,
            "league_season_id": league_season.id,
            "matchday": 3,
            "version": 1,
            "starters": [player],
            "bench": [],
            "rules_version": 1,
            "late": false,
            "submitted_by": league.member_id,
            "submitted_at": "2026-09-12T10:00:00Z",
        }])
    );
    assert_eq!(
        export["scoring_runs"],
        json!([{
            "league_id": league.id,
            "league_season_id": league_season.id,
            "matchday": 3,
            "version": 1,
            "fantavoti_set_id": set_id,
            "imported": false,
            "rules_version": 1,
            "deadline": "2026-09-12T18:00:00Z",
            "requested_by": league.member_id,
            "scored_at": "2026-09-15T10:05:00Z",
        }])
    );
    assert_eq!(
        export["team_scores"],
        json!([{
            "team_id": team.id,
            "matchday": 3,
            "run_version": 1,
            "fantavoti_set_id": set_id,
            "lineup_matchday": 3,
            "lineup_version": 1,
            "total": 650,
            "scored_at": "2026-09-15T10:05:00Z",
        }])
    );
    assert_eq!(
        export["publishers"],
        json!([{
            "id": publisher.id,
            "name": "Voti del bar",
            "created_at": export["publishers"][0]["created_at"],
        }])
    );
    assert_eq!(
        export["fantavoti_sets"],
        json!([{
            "id": set_id,
            "publisher_id": publisher.id,
            "season_id": season_id,
            "matchday": 3,
            "formula": "vote",
            "version": 1,
            "final": true,
            "published_at": "2026-09-15T10:00:00Z",
        }])
    );
    let session = cookie.split_once('=').expect("cookie").1;
    let refresh = tokens["refresh_token"].as_str().expect("refresh");
    for secret in [session, refresh, "secret-ish", "token_hash", "credential"] {
        assert!(!raw.contains(secret), "{secret} leaked: {raw}");
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn deleting_the_account_cuts_everything_off(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let other_browser = app.signed_in("mario@example.it").await;
    let luigi = app.signed_in("luigi@example.it").await;
    let tokens = connect(&app, &client, &cookie).await;
    let access = tokens["access_token"].as_str().expect("access").to_owned();
    let old_id = json(app.account(Some(&cookie)).await).await["id"].clone();
    // A link requested but not yet followed.
    app.request_link("mario@example.it").await;
    let pending = app.outbox.token();

    let response = app.send(delete(Some(&cookie), Some(ORIGIN))).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_cleared(&response);

    for session in [&cookie, &other_browser] {
        assert_problem(app.account(Some(session)).await, StatusCode::UNAUTHORIZED).await;
    }
    let userinfo = app
        .send(
            Request::get("/oauth/userinfo")
                .header(header::AUTHORIZATION, format!("Bearer {access}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(userinfo.status(), StatusCode::UNAUTHORIZED);
    let refreshed = app
        .send(form(
            "/oauth/token",
            &format!(
                "grant_type=refresh_token&refresh_token={}&client_id={}",
                tokens["refresh_token"].as_str().expect("refresh"),
                client.id
            ),
        ))
        .await;
    assert_eq!(json(refreshed).await["error"], "invalid_grant");
    assert_problem(app.sign_in(&pending).await, StatusCode::BAD_REQUEST).await;
    assert_eq!(app.account(Some(&luigi)).await.status(), StatusCode::OK);

    // The address is free again, for a new account.
    let fresh = app.signed_in("mario@example.it").await;
    assert_ne!(json(app.account(Some(&fresh)).await).await["id"], old_id);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deleted_owner_leaves_the_league_and_its_players_to_its_members(pool: PgPool) {
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let cookie = app.signed_in("mario@example.it").await;
    let mario = account_id(&app, &cookie).await;
    let luigi_token = access_token(
        &app,
        &client,
        "luigi@example.it",
        "leagues:read leagues:write",
    )
    .await;
    let luigi =
        uuid::Uuid::parse_str(claims(&luigi_token)["sub"].as_str().expect("sub")).expect("uuid");
    let league = app
        .db
        .create_league(mario, "Fantacalcio del bar", "Mario")
        .await
        .expect("league")
        .expect("account");
    app.db
        .create_invite(
            mario,
            league.id,
            &[7; 32],
            std::time::Duration::from_hours(1),
            None,
        )
        .await
        .expect("invite")
        .expect("allowed");
    app.db
        .accept_invite(&[7; 32], luigi, "Luigi")
        .await
        .expect("join");
    let (season_id, lautaro): (uuid::Uuid, uuid::Uuid) = sqlx::query_as(
        "WITH serie_a AS (
             INSERT INTO competitions (name, source, source_id, licence)
             VALUES ('Serie A', 'wikidata', 'Q15804', 'CC0-1.0') RETURNING id
         ), season AS (
             INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id,
                                  licence)
             SELECT id, '2026-27', '2026-08-23', '2027-05-30', 'wikidata', 'Q1', 'CC0-1.0'
             FROM serie_a
             RETURNING id
         ), inter AS (
             INSERT INTO clubs (name, source, source_id, licence)
             VALUES ('Inter', 'wikidata', 'Q631', 'CC0-1.0') RETURNING id
         ), entered AS (
             INSERT INTO season_clubs (season_id, club_id, source, licence)
             SELECT season.id, inter.id, 'wikidata', 'CC0-1.0' FROM season, inter
             RETURNING season_id, club_id
         ), lautaro AS (
             INSERT INTO players (name, source, source_id, licence)
             VALUES ('Lautaro', 'wikidata', 'Q25929326', 'CC0-1.0') RETURNING id
         )
         INSERT INTO squad_members (season_id, club_id, player_id, role, revision_id, source,
                                    licence)
         SELECT season_id, club_id, lautaro.id, 'forward', 1, 'wikidata', 'CC0-1.0'
         FROM entered, lautaro
         RETURNING season_id, player_id",
    )
    .fetch_one(app.db.write())
    .await
    .expect("season");
    let rules = serde_json::to_string(&fantasma_domain::classic()).expect("rules");
    let Ok(AddedSeason::Added(league_season)) = app
        .db
        .add_season(mario, league.id, season_id, 1, &rules)
        .await
        .expect("add season")
    else {
        panic!("season not added");
    };
    let mut teams = Vec::new();
    for account_id in [mario, luigi] {
        let Ok(CreatedTeam::Created(team)) = app
            .db
            .create_team(account_id, league.id, league_season.id, None, "Team")
            .await
            .expect("create team")
        else {
            panic!("team not created");
        };
        teams.push(team.id);
    }
    let [marios, luigis] = teams[..] else {
        panic!("two teams");
    };
    sqlx::query(
        "INSERT INTO roster_entries (team_id, league_season_id, player_id, role, price)
         VALUES ($1, $2, $3, 'forward', 120)",
    )
    .bind(marios)
    .bind(league_season.id)
    .bind(lautaro)
    .execute(app.db.write())
    .await
    .expect("Mario holds Lautaro");

    let response = app.send(delete(Some(&cookie), Some(ORIGIN))).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let bearer = format!("Bearer {luigi_token}");
    let get = |uri: String| {
        Request::get(uri)
            .header(header::AUTHORIZATION, &bearer)
            .body(Body::empty())
            .expect("request")
    };
    let seen = json(app.send(get(format!("/v1/leagues/{}", league.id))).await).await;
    assert_eq!(seen["role"], "owner");
    let members = json(
        app.send(get(format!("/v1/leagues/{}/members", league.id)))
            .await,
    )
    .await;
    assert_eq!(members["members"].as_array().expect("members").len(), 1);
    assert_eq!(members["members"][0]["display_name"], "Luigi");

    let teams = format!(
        "/v1/leagues/{}/seasons/{}/teams",
        league.id, league_season.id
    );
    let marios_team = json(app.send(get(format!("{teams}/{marios}"))).await).await;
    assert_eq!(marios_team["roster"], json!([]));
    assert_eq!(marios_team["credits"], 500 - 120);
    let bought = app
        .send(
            Request::post(format!("{teams}/{luigis}/players"))
                .header(header::AUTHORIZATION, &bearer)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"player_id": lautaro, "price": 1}).to_string(),
                ))
                .expect("request"),
        )
        .await;
    assert_eq!(
        bought.status(),
        StatusCode::CREATED,
        "Lautaro is back in the pool"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn deleting_needs_a_recent_sign_in_from_this_site(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    assert_problem(
        app.send(delete(None, Some(ORIGIN))).await,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    assert_problem(
        app.send(delete(Some(&cookie), Some("https://evil.example")))
            .await,
        StatusCode::FORBIDDEN,
    )
    .await;
    age_sessions(&app).await;
    let problem = assert_problem(
        app.send(delete(Some(&cookie), Some(ORIGIN))).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert!(
        problem["detail"]
            .as_str()
            .expect("detail")
            .contains("sign in again"),
        "{problem}"
    );
    assert_eq!(app.account(Some(&cookie)).await.status(), StatusCode::OK);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_page_deletes_the_account(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let html = account_page(&app, &cookie).await;
    assert!(html.contains("href=\"/account/export\""), "{html}");
    let token = html
        .split("action=\"/account/delete\"")
        .nth(1)
        .map(|rest| field(rest, "token"))
        .expect("delete form");

    let unconfirmed = app
        .send(delete_form(&format!("token={token}"), &cookie, ORIGIN))
        .await;
    assert_eq!(unconfirmed.status(), StatusCode::OK);
    assert!(text(unconfirmed).await.contains("Nothing was deleted"));
    assert_eq!(app.account(Some(&cookie)).await.status(), StatusCode::OK);

    let luigi = app.signed_in("luigi@example.it").await;
    for (body, cookie, origin) in [
        (
            format!("confirm=yes&token={token}"),
            &cookie,
            "https://evil.example",
        ),
        ("confirm=yes&token=nope".to_owned(), &cookie, ORIGIN),
        ("confirm=yes".to_owned(), &cookie, ORIGIN),
        // Luigi's session cannot use Mario's form.
        (format!("confirm=yes&token={token}"), &luigi, ORIGIN),
    ] {
        let response = app.send(delete_form(&body, cookie, origin)).await;
        assert_problem(response, StatusCode::FORBIDDEN).await;
    }
    assert_eq!(app.account(Some(&cookie)).await.status(), StatusCode::OK);

    let response = app
        .send(delete_form(
            &format!("confirm=yes&token={token}"),
            &cookie,
            ORIGIN,
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_cleared(&response);
    assert!(text(response).await.contains("Your account is deleted"));
    assert_problem(app.account(Some(&cookie)).await, StatusCode::UNAUTHORIZED).await;
    assert_eq!(app.account(Some(&luigi)).await.status(), StatusCode::OK);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_page_asks_for_a_fresh_sign_in_first(pool: PgPool) {
    let app = App::new(pool).await;
    let cookie = app.signed_in("mario@example.it").await;
    let html = account_page(&app, &cookie).await;
    let token = html
        .split("action=\"/account/delete\"")
        .nth(1)
        .map(|rest| field(rest, "token"))
        .expect("delete form");
    age_sessions(&app).await;
    let response = app
        .send(delete_form(
            &format!("confirm=yes&token={token}"),
            &cookie,
            ORIGIN,
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = text(response).await;
    assert!(html.contains("Sign in again"), "{html}");
    assert_eq!(field(&html, "return_to"), "/account");
    assert_eq!(app.account(Some(&cookie)).await.status(), StatusCode::OK);
}
