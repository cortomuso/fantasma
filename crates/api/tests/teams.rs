mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use common::{App, access_token, assert_problem, claims, json};
use fantasma_store::{AddedSeason, Joined, MyLeague};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const READ_WRITE: &str = "leagues:read leagues:write";
/// A well-formed id that names nothing.
const MISSING: &str = "01a276f3-0000-7000-8000-000000000000";

fn classic() -> Value {
    serde_json::to_value(fantasma_domain::classic()).expect("rules")
}

struct Setup {
    app: App,
    owner: String,
    member: String,
    outsider: String,
    league: MyLeague,
    luigi_member: Uuid,
    league_season_id: Uuid,
    teams: String,
}

/// Mario's league plays a season under Classic, whose matchday 2 has not started; Luigi is a
/// plain member and Peach an outsider.
async fn setup(pool: PgPool) -> Setup {
    sqlx::raw_sql(
        "INSERT INTO competitions (name, source, source_id, licence)
         VALUES ('Serie A', 'wikidata', 'Q15804', 'CC0-1.0');
         INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
         SELECT id, '2026-27', '2026-08-23', '2027-05-30', 'wikidata', 'Q1', 'CC0-1.0'
         FROM competitions;
         INSERT INTO matchdays (season_id, number, starts_at, source, licence)
         SELECT id, n, starts_at, 'openfootball', 'CC0-1.0'
         FROM seasons, (VALUES (1, now() - interval '30 days'), (2, now() + interval '1 day'))
                       AS m (n, starts_at);",
    )
    .execute(&pool)
    .await
    .expect("season");
    let season_id: Uuid = sqlx::query_scalar("SELECT id FROM seasons")
        .fetch_one(&pool)
        .await
        .expect("season id");
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let owner = access_token(&app, &client, "mario@example.it", READ_WRITE).await;
    let member = access_token(&app, &client, "luigi@example.it", READ_WRITE).await;
    let outsider = access_token(&app, &client, "peach@example.it", READ_WRITE).await;
    let sub =
        |token: &str| Uuid::parse_str(claims(token)["sub"].as_str().expect("sub")).expect("uuid");
    let league = app
        .db
        .create_league(sub(&owner), "Fantacalcio del bar", "Mario")
        .await
        .expect("league")
        .expect("account");
    app.db
        .create_invite(
            sub(&owner),
            league.id,
            &[1; 32],
            std::time::Duration::from_hours(1),
            None,
        )
        .await
        .expect("invite")
        .expect("allowed");
    let Joined::Joined(joined) = app
        .db
        .accept_invite(&[1; 32], sub(&member), "Luigi")
        .await
        .expect("join")
    else {
        panic!("not joined");
    };
    let Ok(AddedSeason::Added(season)) = app
        .db
        .add_season(sub(&owner), league.id, season_id, 1, &classic().to_string())
        .await
        .expect("season")
    else {
        panic!("season not added");
    };
    let teams = format!("/v1/leagues/{}/seasons/{}/teams", league.id, season.id);
    Setup {
        app,
        owner,
        member,
        outsider,
        league,
        luigi_member: joined.member_id,
        league_season_id: season.id,
        teams,
    }
}

impl Setup {
    async fn call(&self, method: Method, uri: &str, token: &str, body: Option<Value>) -> Response {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        };
        self.app.send(request.expect("request")).await
    }

    async fn create(&self, token: &str, body: Value) -> Response {
        self.call(Method::POST, &self.teams, token, Some(body))
            .await
    }

    async fn team(&self, token: &str, team_id: &str) -> Value {
        let response = self
            .call(
                Method::GET,
                &format!("{}/{team_id}", self.teams),
                token,
                None,
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        json(response).await
    }

    /// Gives the team a full Classic roster, bought at 20 credits a player.
    async fn fill(&self, team_id: &str) {
        sqlx::raw_sql(
            "INSERT INTO players (name, position, source, source_id, licence)
             SELECT 'Player ' || n,
                    CASE WHEN n <= 3 THEN 'goalkeeper' WHEN n <= 11 THEN 'defender'
                         WHEN n <= 19 THEN 'midfielder' ELSE 'forward' END::player_position,
                    'wikidata', 'P' || n, 'CC0-1.0'
             FROM generate_series(1, 25) n",
        )
        .execute(self.app.db.write())
        .await
        .expect("players");
        sqlx::query(
            "INSERT INTO roster_entries (team_id, league_season_id, player_id, role, price)
             SELECT $1, $2, id, position, 20 FROM players",
        )
        .bind(Uuid::parse_str(team_id).expect("team id"))
        .bind(self.league_season_id)
        .execute(self.app.db.write())
        .await
        .expect("roster");
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_member_creates_one_team_and_reads_where_it_stands(pool: PgPool) {
    let s = setup(pool).await;
    let response = s.create(&s.member, json!({"name": " Luigi United "})).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let created = json(response).await;
    assert_eq!(created["member_id"], s.luigi_member.to_string());
    assert_eq!(created["name"], "Luigi United");
    let team_id = created["id"].as_str().expect("id");
    let again = assert_problem(
        s.create(&s.member, json!({"name": "Luigi City"})).await,
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(
        again["detail"],
        "the member already has a team for this league season"
    );

    let empty = s.team(&s.owner, team_id).await;
    assert_eq!(empty["id"], created["id"]);
    assert_eq!(empty["name"], "Luigi United");
    assert_eq!(empty["roster"], json!([]));
    assert_eq!(empty["rules_version"], 1);
    assert_eq!(empty["credits"], 500);
    assert_eq!(
        empty["roles"],
        json!({"goalkeeper": 0, "defender": 0, "midfielder": 0, "forward": 0})
    );
    assert_eq!(empty["complete"], false);

    s.fill(team_id).await;
    let full = s.team(&s.member, team_id).await;
    let roster = full["roster"].as_array().expect("roster");
    assert_eq!(roster.len(), 25);
    assert_eq!(
        roster
            .iter()
            .filter(|entry| entry["role"] == "forward" && entry["price"] == 20)
            .count(),
        6
    );
    assert_eq!(full["credits"], 0);
    assert_eq!(
        full["roles"],
        json!({"goalkeeper": 3, "defender": 8, "midfielder": 8, "forward": 6})
    );
    assert_eq!(full["complete"], true);

    let sold = roster
        .iter()
        .find(|entry| entry["role"] == "forward")
        .and_then(|entry| entry["player_id"].as_str())
        .expect("a forward");
    sqlx::query("UPDATE roster_entries SET released_at = now() WHERE player_id = $1")
        .bind(Uuid::parse_str(sold).expect("uuid"))
        .execute(s.app.db.write())
        .await
        .expect("release");
    let mut richer = classic();
    richer["roster"]["budget"] = json!(600);
    let published = s
        .call(
            Method::POST,
            &format!(
                "/v1/leagues/{}/seasons/{}/rules",
                s.league.id, s.league_season_id
            ),
            &s.owner,
            Some(json!({"effective_from_matchday": 2, "rules": richer})),
        )
        .await;
    assert_eq!(published.status(), StatusCode::CREATED);
    let after = s.team(&s.member, team_id).await;
    assert_eq!(after["roster"].as_array().expect("roster").len(), 24);
    assert_eq!(after["roles"]["forward"], 5);
    assert_eq!(after["complete"], false);
    assert_eq!(after["rules_version"], 2, "the newest version");
    assert_eq!(after["credits"], 600 - 24 * 20);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_owner_creates_teams_for_members_and_lists_them(pool: PgPool) {
    let s = setup(pool).await;
    let refused = assert_problem(
        s.create(
            &s.member,
            json!({"name": "Real Mario", "member_id": s.league.member_id}),
        )
        .await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(
        refused["detail"],
        "the caller's role in the league does not allow this"
    );
    let response = s
        .create(
            &s.owner,
            json!({"name": "Luigi United", "member_id": s.luigi_member}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let luigis = json(response).await;
    assert_eq!(luigis["member_id"], s.luigi_member.to_string());
    let response = s.create(&s.owner, json!({"name": "Real Mario"})).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let marios = json(response).await;
    assert_eq!(marios["member_id"], s.league.member_id.to_string());

    let response = s.call(Method::GET, &s.teams, &s.member, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(json(response).await, json!({"teams": [luigis, marios]}));
    let rest = s
        .call(
            Method::GET,
            &format!("{}?after={}", s.teams, luigis["id"].as_str().expect("id")),
            &s.member,
            None,
        )
        .await;
    assert_eq!(json(rest).await, json!({"teams": [marios]}));
    assert_problem(
        s.call(
            Method::GET,
            &format!("{}?after=x", s.teams),
            &s.member,
            None,
        )
        .await,
        StatusCode::BAD_REQUEST,
    )
    .await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn only_the_league_sees_its_teams(pool: PgPool) {
    let s = setup(pool).await;
    let created = json(s.create(&s.member, json!({"name": "Luigi United"})).await).await;
    let team = format!("{}/{}", s.teams, created["id"].as_str().expect("id"));
    assert_problem(
        s.create(&s.outsider, json!({"name": "Peach FC"})).await,
        StatusCode::NOT_FOUND,
    )
    .await;
    for uri in [&s.teams, &team] {
        assert_problem(
            s.call(Method::GET, uri, &s.outsider, None).await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
    let elsewhere = format!("/v1/leagues/{}/seasons/{MISSING}/teams", s.league.id);
    for uri in [
        elsewhere.clone(),
        format!("{}/{MISSING}", s.teams),
        format!("{}/x", s.teams),
    ] {
        assert_problem(
            s.call(Method::GET, &uri, &s.owner, None).await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
    assert_problem(
        s.call(
            Method::POST,
            &elsewhere,
            &s.owner,
            Some(json!({"name": "Real Mario"})),
        )
        .await,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_problem(
        s.create(&s.owner, json!({"name": "Nobody FC", "member_id": MISSING}))
            .await,
        StatusCode::NOT_FOUND,
    )
    .await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn names_and_scopes_are_checked(pool: PgPool) {
    let s = setup(pool).await;
    for name in ["", "   ", &"x".repeat(41)] {
        assert_problem(
            s.create(&s.member, json!({"name": name})).await,
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    let client = s.app.public_client().await;
    let reader = access_token(&s.app, &client, "luigi@example.it", "leagues:read").await;
    assert_eq!(
        s.create(&reader, json!({"name": "Luigi United"}))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        s.call(Method::GET, &s.teams, &reader, None).await.status(),
        StatusCode::OK
    );
}
