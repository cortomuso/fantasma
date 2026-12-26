//! A league whose matchdays are scored; each test binary uses a different part of it.
#![allow(dead_code)]

pub mod many;
pub mod played;

use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use fantasma_api::start_scoring;
use fantasma_store::{AddedSeason, Joined};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::watch;
use uuid::Uuid;

use crate::common::{App, access_token, assert_problem, claims, json, text};

pub const LEAGUES: &str = "leagues:read leagues:write";
/// A well-formed id that names nothing.
pub const MISSING: &str = "01a276f3-0000-7000-8000-000000000000";

pub fn classic() -> Value {
    serde_json::to_value(fantasma_domain::classic()).expect("rules")
}

pub fn sub(token: &str) -> Uuid {
    Uuid::parse_str(claims(token)["sub"].as_str().expect("sub")).expect("uuid")
}

pub struct Team {
    pub id: Uuid,
    /// Three goalkeepers, eight defenders, eight midfielders and six forwards.
    pub players: Vec<Uuid>,
}

impl Team {
    /// A 4-4-2 with one substitute for each role.
    pub fn lineup(&self) -> Value {
        self.lineup_with([0, 3, 4, 5, 6, 11, 12, 13, 14, 19, 20])
    }

    pub fn lineup_with(&self, starters: [usize; 11]) -> Value {
        let starters = starters.map(|n| self.players[n]);
        let bench = [1, 10, 18, 24].map(|n| self.players[n]);
        json!({"starters": starters, "bench": bench})
    }
}

/// Mario owns a league and plays a team in it, as Luigi does; Daisy is an admin without one, and
/// Peach is not in it. It plays Classic and follows Bowser's fantavoti. Matchday 1 started a month
/// ago and matchdays 2 and 3 have not.
pub struct Setup {
    pub app: App,
    pub pool: PgPool,
    pub owner: String,
    pub manager: String,
    pub admin: String,
    pub outsider: String,
    pub bowser: String,
    pub league: String,
    pub season: String,
    pub league_season_id: Uuid,
    pub season_id: Uuid,
    pub publisher_id: String,
    pub marios: Team,
    pub luigis: Team,
    pub luigi_member: Uuid,
}

pub async fn registry(pool: &PgPool) -> Uuid {
    sqlx::raw_sql(
        "INSERT INTO competitions (name, source, source_id, licence)
         VALUES ('Serie A', 'wikidata', 'Q15804', 'CC0-1.0');
         INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
         SELECT id, '2026-27', '2026-08-23', '2027-05-30', 'wikidata', 'Q1', 'CC0-1.0'
         FROM competitions;
         INSERT INTO matchdays (season_id, number, starts_at, source, licence)
         SELECT id, n, now() + days * interval '1 day', 'openfootball', 'CC0-1.0'
         FROM seasons, (VALUES (1, -30), (2, 1), (3, 8)) AS m (n, days);
         INSERT INTO clubs (name, source, source_id, licence)
         VALUES ('Inter', 'wikidata', 'Q631', 'CC0-1.0');
         INSERT INTO season_clubs (season_id, club_id, source, licence)
         SELECT seasons.id, clubs.id, 'wikidata', 'CC0-1.0' FROM seasons, clubs;",
    )
    .execute(pool)
    .await
    .expect("season");
    sqlx::query_scalar("SELECT id FROM seasons")
        .fetch_one(pool)
        .await
        .expect("season id")
}

/// A team for the member and its full Classic roster, by role, held since before the season.
pub async fn full_team(pool: &PgPool, league_season_id: Uuid, member_id: Uuid) -> Team {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO teams (league_season_id, member_id, name)
         SELECT $1, id, display_name || ' United' FROM league_members WHERE id = $2
         RETURNING id",
    )
    .bind(league_season_id)
    .bind(member_id)
    .fetch_one(pool)
    .await
    .expect("team");
    sqlx::query(
        "WITH signed AS (
             INSERT INTO players (name, position, source, source_id, licence)
             SELECT 'Player ' || n,
                    CASE WHEN n <= 3 THEN 'goalkeeper' WHEN n <= 11 THEN 'defender'
                         WHEN n <= 19 THEN 'midfielder' ELSE 'forward' END::player_position,
                    'wikidata', 'P' || n || ' of ' || $1, 'CC0-1.0'
             FROM generate_series(1, 25) n
             RETURNING id, position
         ), squad AS (
             INSERT INTO squad_members (season_id, club_id, player_id, role, revision_id, source,
                                        licence)
             SELECT season_id, club_id, signed.id, position, 1, 'wikidata', 'CC0-1.0'
             FROM signed, season_clubs
         )
         INSERT INTO roster_entries (team_id, league_season_id, player_id, role, price,
                                     acquired_at)
         SELECT $1, $2, id, position, 20, now() - interval '60 days' FROM signed",
    )
    .bind(id)
    .bind(league_season_id)
    .execute(pool)
    .await
    .expect("roster");
    let players = sqlx::query_scalar(
        "SELECT player_id FROM roster_entries WHERE team_id = $1 ORDER BY role, player_id",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .expect("players");
    Team { id, players }
}

pub async fn setup(pool: PgPool) -> Setup {
    let season_id = registry(&pool).await;
    let app = App::new(pool.clone()).await;
    let client = app.public_client().await;
    let owner = access_token(&app, &client, "mario@example.it", LEAGUES).await;
    let manager = access_token(&app, &client, "luigi@example.it", LEAGUES).await;
    let admin = access_token(&app, &client, "daisy@example.it", LEAGUES).await;
    let outsider = access_token(&app, &client, "peach@example.it", LEAGUES).await;
    let bowser = access_token(&app, &client, "bowser@example.it", "fantavoti:write").await;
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
            Duration::from_hours(1),
            None,
        )
        .await
        .expect("invite")
        .expect("allowed");
    let mut members = Vec::new();
    for (token, name) in [(&manager, "Luigi"), (&admin, "Daisy")] {
        let Joined::Joined(joined) = app
            .db
            .accept_invite(&[1; 32], sub(token), name)
            .await
            .expect("join")
        else {
            panic!("not joined");
        };
        members.push(joined.member_id);
    }
    app.db
        .set_role(
            sub(&owner),
            league.id,
            members[1],
            fantasma_store::Role::Admin,
        )
        .await
        .expect("promote")
        .expect("allowed");
    let Ok(AddedSeason::Added(season)) = app
        .db
        .add_season(sub(&owner), league.id, season_id, 1, &classic().to_string())
        .await
        .expect("season")
    else {
        panic!("season not added");
    };
    let mut s = Setup {
        marios: full_team(&pool, season.id, league.member_id).await,
        luigis: full_team(&pool, season.id, members[0]).await,
        app,
        pool,
        owner,
        manager,
        admin,
        outsider,
        bowser,
        league: format!("/v1/leagues/{}", league.id),
        season: format!("/v1/leagues/{}/seasons/{}", league.id, season.id),
        league_season_id: season.id,
        season_id,
        publisher_id: String::new(),
        luigi_member: members[0],
    };
    let created = s
        .call(
            Method::POST,
            "/v1/publishers",
            &s.bowser,
            Some(json!({"name": "Voti"})),
        )
        .await;
    json(created).await["id"]
        .as_str()
        .expect("id")
        .clone_into(&mut s.publisher_id);
    s.follow(&s.owner, &s.season).await;
    s
}

impl Setup {
    pub async fn call(
        &self,
        method: Method,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> Response {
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

    /// The body of a call that works.
    pub async fn done(&self, method: Method, uri: &str, token: &str, body: Value) -> Value {
        let response = self.call(method, uri, token, Some(body)).await;
        let status = response.status();
        let body = text(response).await;
        assert!(status.is_success(), "{uri}: {status} {body}");
        serde_json::from_str(&body).expect("json")
    }

    pub async fn follow(&self, token: &str, season: &str) {
        let publisher = json!({"publisher_id": self.publisher_id});
        self.done(
            Method::PUT,
            &format!("{season}/publisher"),
            token,
            publisher,
        )
        .await;
    }

    pub async fn submit(&self, token: &str, team: &Team, matchday: i16, lineup: Value) {
        let uri = format!("{}/teams/{}/lineups/{matchday}", self.season, team.id);
        self.done(Method::PUT, &uri, token, lineup).await;
    }

    /// Both teams' lineups for `matchday`.
    pub async fn submit_both(&self, matchday: i16) {
        self.submit(&self.owner, &self.marios, matchday, self.marios.lineup())
            .await;
        self.submit(&self.manager, &self.luigis, matchday, self.luigis.lineup())
            .await;
    }

    pub async fn starts_in(&self, matchday: i16, hours: i32) {
        sqlx::query(
            "UPDATE matchdays SET starts_at = now() + make_interval(hours => $2)
             WHERE number = $1",
        )
        .bind(matchday)
        .bind(hours)
        .execute(&self.pool)
        .await
        .expect("kick-off");
    }

    /// Everyone's fantavoto is `hundredths`, but `others`' are theirs and absentees have none.
    pub async fn publish(
        &self,
        matchday: i16,
        hundredths: i32,
        others: &[(Uuid, Option<i32>)],
        r#final: bool,
    ) -> String {
        let mut fantavoti: BTreeMap<Uuid, i32> = [&self.marios, &self.luigis]
            .iter()
            .flat_map(|team| &team.players)
            .map(|player_id| (*player_id, hundredths))
            .collect();
        for (player_id, points) in others {
            match points {
                Some(points) => fantavoti.insert(*player_id, *points),
                None => fantavoti.remove(player_id),
            };
        }
        let fantavoti: Vec<Value> = fantavoti
            .iter()
            .map(|(player_id, points)| json!({"player_id": player_id, "fantavoto": points}))
            .collect();
        let uri = format!(
            "/v1/publishers/{}/seasons/{}/matchdays/{matchday}/fantavoti",
            self.publisher_id, self.season_id
        );
        let set = json!({
            "formula": classic()["fantavoto"],
            "final": r#final,
            "fantavoti": fantavoti,
        });
        let set = self.done(Method::PUT, &uri, &self.bowser, set).await;
        set["id"].as_str().expect("id").to_owned()
    }

    /// Runs the workers until there is nothing to score, then stops them.
    pub async fn settle(&self) {
        while self.app.db.queue_final_set().await.expect("queue") {}
        let (stop, stopping) = watch::channel(false);
        let workers = start_scoring(&self.app.db, 2, &stopping);
        within_ten_seconds(async || {
            sqlx::query_scalar(
                "SELECT NOT EXISTS (SELECT FROM scoring_queue WHERE failure IS NULL)",
            )
            .fetch_one(&self.pool)
            .await
            .expect("queue")
        })
        .await;
        stop.send(true).expect("workers");
        workers.join_all().await;
    }

    pub async fn get(&self, token: &str, uri: &str) -> Value {
        let response = self.call(Method::GET, uri, token, None).await;
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        json(response).await
    }

    pub async fn results(&self, token: &str, matchday: i16) -> Value {
        self.get(
            token,
            &format!("{}/matchdays/{matchday}/results", self.season),
        )
        .await
    }

    pub async fn standings(&self) -> Value {
        self.get(&self.owner, &format!("{}/standings", self.season))
            .await
    }

    pub fn runs(&self, matchday: i16) -> String {
        format!("{}/matchdays/{matchday}/runs", self.season)
    }

    pub async fn request(&self, token: &str, matchday: i16, set_id: &str) -> Response {
        self.call(
            Method::POST,
            &self.runs(matchday),
            token,
            Some(json!({"fantavoti_set_id": set_id})),
        )
        .await
    }

    /// The run a request for one returned.
    pub async fn requested(&self, token: &str, matchday: i16, set_id: &str) -> Value {
        let response = self.request(token, matchday, set_id).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        json(response).await
    }

    /// Why a request for a run was refused.
    pub async fn refused(&self, matchday: i16, set_id: &str) -> Value {
        let response = self.request(&self.owner, matchday, set_id).await;
        assert_problem(response, StatusCode::CONFLICT).await["detail"].clone()
    }

    pub fn competitions(&self) -> String {
        format!("{}/competitions", self.season)
    }

    /// Creates the competition and returns its path.
    pub async fn compete(&self, competition: Value) -> String {
        let uri = self.competitions();
        let created = self
            .done(Method::POST, &uri, &self.owner, competition)
            .await;
        format!("{uri}/{}", created["id"].as_str().expect("id"))
    }

    /// Why the call was refused, which has to be with `status`.
    pub async fn denied(
        &self,
        method: Method,
        uri: &str,
        token: &str,
        body: Option<Value>,
        status: StatusCode,
    ) -> String {
        let response = self.call(method, uri, token, body).await;
        let detail = assert_problem(response, status).await["detail"].clone();
        detail.as_str().unwrap_or_default().to_owned()
    }

    pub async fn rounds(&self, competition: &str) -> Vec<Value> {
        let page = self
            .get(&self.manager, &format!("{competition}/rounds"))
            .await;
        page["rounds"].as_array().expect("rounds").clone()
    }

    pub async fn table(&self, competition: &str) -> Value {
        self.get(&self.manager, &format!("{competition}/table"))
            .await
    }

    pub async fn publish_rules(&self, from: i16, rules: Value) {
        self.done(
            Method::POST,
            &format!("{}/rules", self.season),
            &self.owner,
            json!({"effective_from_matchday": from, "rules": rules}),
        )
        .await;
    }

    /// Replaces the document of the league season's rules, which publishing them would refuse.
    pub async fn rewrite_rules(&self, league_season_id: Uuid, document: &Value) {
        sqlx::query("UPDATE league_rules SET document = $2::jsonb WHERE league_season_id = $1")
            .bind(league_season_id)
            .bind(document.to_string())
            .execute(&self.pool)
            .await
            .expect("rules");
    }
}

pub async fn within_ten_seconds(done: impl AsyncFn() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("it took more than ten seconds");
}
