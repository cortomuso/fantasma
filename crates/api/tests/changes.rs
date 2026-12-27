mod common;

use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use common::{App, access_token, assert_problem, claims, json, text};
use fantasma_store::{
    AddedSeason, Db, Error, Joined, MyLeague, Processed, Results, Scored, ScoringInputs, TeamResult,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tokio::sync::oneshot;
use uuid::Uuid;

const LEAGUES: &str = "leagues:read leagues:write";
/// A well-formed id that names nothing.
const MISSING: &str = "01a276f3-0000-7000-8000-000000000000";
/// Its document divides by zero for a fantavoto of 6.13.
const FRAGILE: &str = "players.map(p, p.fantavoto + 0 / (p.fantavoto - 613)).sum()";

fn classic() -> Value {
    serde_json::to_value(fantasma_domain::classic()).expect("rules")
}

fn sub(token: &str) -> Uuid {
    Uuid::parse_str(claims(token)["sub"].as_str().expect("sub")).expect("uuid")
}

struct Team {
    id: Uuid,
    /// Three goalkeepers, eight defenders, eight midfielders and six forwards.
    players: Vec<Uuid>,
}

impl Team {
    /// A 4-4-2 with one substitute for each role, whose first forward is the `nth`.
    fn lineup(&self, nth: usize) -> Value {
        let starters = [0, 3, 4, 5, 6, 11, 12, 13, 14, 20, 19 + nth].map(|n| self.players[n]);
        let bench = [1, 10, 18, 24].map(|n| self.players[n]);
        json!({"starters": starters, "bench": bench})
    }
}

/// Mario owns a league and plays a team in it, as Luigi does; Daisy is a member without one, and
/// Peach is not in it. It plays Classic. Matchday 1 started a month ago and matchdays 2 and 3 have
/// not.
struct Setup {
    app: App,
    pool: PgPool,
    mario: String,
    luigi: String,
    daisy: String,
    peach: String,
    bowser: String,
    league: MyLeague,
    uri: String,
    season: String,
    league_season_id: Uuid,
    season_id: Uuid,
    marios: Team,
    luigis: Team,
    luigi_member: Uuid,
    daisy_member: Uuid,
}

async fn registry(pool: &PgPool) -> Uuid {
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
async fn full_team(pool: &PgPool, league_season_id: Uuid, member_id: Uuid) -> Team {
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

/// A new league of `owner`, named after them, that admits anyone with the code hashed as
/// `[code; 32]`.
async fn league(app: &App, owner: &str, code: u8) -> MyLeague {
    let league = app
        .db
        .create_league(sub(owner), "Fantacalcio del bar", "Mario")
        .await
        .expect("league")
        .expect("account");
    app.db
        .create_invite(
            sub(owner),
            league.id,
            &[code; 32],
            Duration::from_hours(1),
            None,
        )
        .await
        .expect("invite")
        .expect("allowed");
    league
}

/// The id of the new member.
async fn join(app: &App, code: u8, token: &str, name: &str) -> Uuid {
    let Joined::Joined(joined) = app
        .db
        .accept_invite(&[code; 32], sub(token), name)
        .await
        .expect("join")
    else {
        panic!("not joined");
    };
    joined.member_id
}

async fn setup(pool: PgPool) -> Setup {
    let season_id = registry(&pool).await;
    let app = App::new(pool.clone()).await;
    let client = app.public_client().await;
    let mario = access_token(&app, &client, "mario@example.it", LEAGUES).await;
    let luigi = access_token(&app, &client, "luigi@example.it", LEAGUES).await;
    let daisy = access_token(&app, &client, "daisy@example.it", LEAGUES).await;
    let peach = access_token(&app, &client, "peach@example.it", LEAGUES).await;
    let bowser = access_token(&app, &client, "bowser@example.it", "fantavoti:write").await;
    let league = league(&app, &mario, 1).await;
    let luigi_member = join(&app, 1, &luigi, "Luigi").await;
    let daisy_member = join(&app, 1, &daisy, "Daisy").await;
    let Ok(AddedSeason::Added(season)) = app
        .db
        .add_season(sub(&mario), league.id, season_id, 1, &classic().to_string())
        .await
        .expect("season")
    else {
        panic!("season not added");
    };
    Setup {
        marios: full_team(&pool, season.id, league.member_id).await,
        luigis: full_team(&pool, season.id, luigi_member).await,
        app,
        pool,
        mario,
        luigi,
        daisy,
        peach,
        bowser,
        uri: format!("/v1/leagues/{}", league.id),
        season: format!("/v1/leagues/{}/seasons/{}", league.id, season.id),
        league,
        league_season_id: season.id,
        season_id,
        luigi_member,
        daisy_member,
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

    /// The body of a call that works, null when it has none.
    async fn done(&self, method: Method, uri: &str, token: &str, body: Option<Value>) -> Value {
        let response = self.call(method, uri, token, body).await;
        let status = response.status();
        let body = text(response).await;
        assert!(status.is_success(), "{uri}: {status} {body}");
        if body.is_empty() {
            return Value::Null;
        }
        serde_json::from_str(&body).expect("json")
    }

    /// The status of a call the league refuses.
    async fn refused(
        &self,
        method: Method,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> StatusCode {
        let status = self.call(method, uri, token, body).await.status();
        assert!(status.is_client_error(), "{uri}: {status}");
        status
    }

    /// The number of the league's newest change, as the list of Mario's leagues has it.
    async fn last_change(&self) -> i64 {
        let page = self
            .done(Method::GET, "/v1/leagues", &self.mario, None)
            .await;
        page["leagues"][0]["last_change"].as_i64().expect("number")
    }

    async fn feed(&self, token: &str, query: &str) -> Response {
        let uri = format!("{}/changes{query}", self.uri);
        self.call(Method::GET, &uri, token, None).await
    }

    /// The changes after number `after`, which must follow each other up to the league's newest,
    /// without their numbers and times.
    async fn changes(&self, after: i64) -> Vec<Value> {
        let response = self.feed(&self.mario, &format!("?after={after}")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let page = json(response).await;
        let mut changes = page["changes"].as_array().expect("changes").clone();
        let mut seq = after;
        for change in &mut changes {
            seq += 1;
            let change = change.as_object_mut().expect("change");
            assert_eq!(change.remove("seq"), Some(json!(seq)));
            assert!(change.remove("at").is_some_and(|at| at.is_string()));
        }
        assert_eq!(page["last_change"], seq);
        assert_eq!(self.last_change().await, seq);
        changes
    }

    async fn submit(&self, token: &str, team: &Team, matchday: i16, lineup: Value) {
        let uri = format!("{}/teams/{}/lineups/{matchday}", self.season, team.id);
        self.done(Method::PUT, &uri, token, Some(lineup)).await;
    }

    /// Makes the league season follow a new publisher of Bowser's, and returns its id.
    async fn follow_new(&self) -> String {
        let created = self
            .done(
                Method::POST,
                "/v1/publishers",
                &self.bowser,
                Some(json!({"name": "Voti"})),
            )
            .await;
        let publisher_id = created["id"].as_str().expect("id").to_owned();
        self.follow(&publisher_id).await;
        publisher_id
    }

    async fn follow(&self, publisher_id: &str) {
        let uri = format!("{}/publisher", self.season);
        let publisher = json!({"publisher_id": publisher_id});
        self.done(Method::PUT, &uri, &self.mario, Some(publisher))
            .await;
    }

    /// A final set for matchday 1 where everyone has `hundredths`.
    async fn publish(&self, publisher_id: &str, hundredths: i32) -> String {
        let fantavoti: Vec<_> = [&self.marios, &self.luigis]
            .iter()
            .flat_map(|team| &team.players)
            .map(|player_id| json!({"player_id": player_id, "fantavoto": hundredths}))
            .collect();
        let uri = format!(
            "/v1/publishers/{publisher_id}/seasons/{}/matchdays/1/fantavoti",
            self.season_id
        );
        let set = json!({
            "formula": classic()["fantavoto"],
            "final": true,
            "fantavoti": fantavoti,
        });
        let set = self.done(Method::PUT, &uri, &self.bowser, Some(set)).await;
        set["id"].as_str().expect("id").to_owned()
    }

    async fn rewrite_rules(&self, document: &Value) {
        sqlx::query("UPDATE league_rules SET document = $2::jsonb WHERE league_season_id = $1")
            .bind(self.league_season_id)
            .bind(document.to_string())
            .execute(&self.pool)
            .await
            .expect("rules");
    }

    /// Asks for a run of matchday 1.
    async fn request(&self, set_id: &str) -> StatusCode {
        let uri = format!("{}/matchdays/1/runs", self.season);
        let set = json!({"fantavoti_set_id": set_id});
        self.call(Method::POST, &uri, &self.mario, Some(set))
            .await
            .status()
    }

    /// Takes the matchday waiting in the queue and scores it as `score` says.
    async fn score_next<F>(&self, score: impl FnOnce(ScoringInputs) -> F) -> Processed
    where
        F: Future<Output = Result<Scored, Error>>,
    {
        while self.app.db.queue_final_set().await.expect("queue") {}
        let queued = self.app.db.take_queued_matchday().await.expect("take");
        let queued = queued.expect("a matchday waits");
        self.app
            .db
            .score_queued_matchday(&queued, score, async |_| Ok(Ok(Vec::new())))
            .await
            .expect("score")
    }

    async fn delete_account(&self, token: &str) {
        assert!(
            self.app
                .db
                .delete_account(sub(token), &[0; 32])
                .await
                .expect("delete account")
        );
    }

    /// Waits until `n` connections to the database are blocked on a lock.
    async fn wait_for_lock_waiters(&self, n: i64) {
        let waits = async {
            while sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(&self.pool)
            .await
            .expect("waiters")
                < n
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), waits)
            .await
            .expect("they wait");
    }
}

/// Nobody plays and every team gets nothing.
fn nothing(inputs: &ScoringInputs) -> Results {
    let teams = inputs
        .teams
        .iter()
        .map(|team| TeamResult {
            total: 0,
            home_total: None,
            fielded: team
                .lineup
                .as_ref()
                .map(|lineup| vec![None; lineup.starters.len()]),
        })
        .collect();
    Results {
        teams,
        matches: Vec::new(),
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn members_coming_going_and_changing_role_are_changes(pool: PgPool) {
    let s = setup(pool).await;
    let owner = s.league.member_id;
    let mut changes = s.changes(0).await;
    assert_eq!(
        changes.drain(..2).collect::<Vec<_>>(),
        [
            json!({"type": "member.joined", "member_ids": [s.luigi_member]}),
            json!({"type": "member.joined", "member_ids": [s.daisy_member]}),
        ]
    );

    let after = s.last_change().await;
    let invites = format!("{}/invites", s.uri);
    let invite = s
        .done(Method::POST, &invites, &s.mario, Some(json!({})))
        .await;
    let accept = json!({"code": invite["code"], "display_name": "Peach"});
    let accepted = s
        .done(
            Method::POST,
            "/v1/invites/accept",
            &s.peach,
            Some(accept.clone()),
        )
        .await;
    let peach = &accepted["member_id"];
    assert_eq!(accepted["last_change"], after + 1);
    s.refused(Method::POST, "/v1/invites/accept", &s.peach, Some(accept))
        .await;

    let member = |id: &str| format!("{}/members/{id}", s.uri);
    let luigi = member(&s.luigi_member.to_string());
    let admin = json!({"role": "admin"});
    for _ in 0..2 {
        s.done(Method::PATCH, &luigi, &s.mario, Some(admin.clone()))
            .await;
    }
    s.refused(Method::PATCH, &luigi, &s.daisy, Some(admin))
        .await;
    let new_owner = json!({"member_id": s.luigi_member});
    let handover = format!("{}/owner", s.uri);
    s.done(Method::POST, &handover, &s.mario, Some(new_owner))
        .await;
    s.refused(Method::DELETE, &luigi, &s.luigi, None).await;
    let peachs = member(peach.as_str().expect("id"));
    s.done(Method::DELETE, &peachs, &s.mario, None).await;
    let daisy = member(&s.daisy_member.to_string());
    s.done(Method::DELETE, &daisy, &s.daisy, None).await;

    assert_eq!(
        s.changes(after).await,
        [
            json!({"type": "member.joined", "member_ids": [peach]}),
            json!({"type": "member.changed", "member_ids": [s.luigi_member]}),
            json!({"type": "member.changed", "member_ids": [owner, s.luigi_member]}),
            json!({"type": "member.left", "member_ids": [peach]}),
            json!({"type": "member.left", "member_ids": [s.daisy_member]}),
        ]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_new_name_season_rules_or_publisher_is_a_change(pool: PgPool) {
    let s = setup(pool).await;
    let after = s.last_change().await;
    let season = json!({"league_season_id": s.league_season_id});
    assert_eq!(
        s.changes(after - 1).await,
        [json!({"type": "season.added", "league_season_id": s.league_season_id})]
    );

    let again = json!({"season_id": s.season_id});
    let seasons = format!("{}/seasons", s.uri);
    s.refused(Method::POST, &seasons, &s.mario, Some(again))
        .await;
    for _ in 0..2 {
        let renamed = json!({"name": "Lega dei campioni"});
        let league = s.done(Method::PATCH, &s.uri, &s.mario, Some(renamed)).await;
        assert_eq!(league["last_change"], after + 1);
    }
    let other = json!({"name": "Lega di Luigi"});
    s.refused(Method::PATCH, &s.uri, &s.luigi, Some(other))
        .await;

    let rules = format!("{}/rules", s.season);
    let from = |matchday: i16| json!({"effective_from_matchday": matchday, "rules": classic()});
    s.done(Method::POST, &rules, &s.mario, Some(from(2))).await;
    s.refused(Method::POST, &rules, &s.mario, Some(from(1)))
        .await;

    let publisher_id = s.follow_new().await;
    s.follow(&publisher_id).await;
    let followed = format!("{}/publisher", s.season);
    for _ in 0..2 {
        s.done(Method::DELETE, &followed, &s.mario, None).await;
    }

    let of_season = |r#type: &str| {
        let mut change = season.clone();
        change["type"] = json!(r#type);
        change
    };
    let mut published = of_season("rules.published");
    published["version"] = json!(2);
    assert_eq!(
        s.changes(after).await,
        [
            json!({"type": "league.renamed"}),
            published,
            of_season("publisher.changed"),
            of_season("publisher.changed"),
        ]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_new_team_and_every_move_of_players_are_changes(pool: PgPool) {
    let s = setup(pool).await;
    let after = s.last_change().await;
    let teams = format!("{}/teams", s.season);
    let team = json!({"name": "Daisy United"});
    let daisys = s
        .done(Method::POST, &teams, &s.daisy, Some(team.clone()))
        .await;
    s.refused(Method::POST, &teams, &s.daisy, Some(team)).await;

    let trades = format!("{}/trades", s.season);
    let trade = |players: Value| json!({"teams": [s.marios.id, s.luigis.id], "players": players});
    let swap = trade(json!([s.marios.players[24], s.luigis.players[24]]));
    s.done(Method::POST, &trades, &s.mario, Some(swap)).await;
    let lopsided = trade(json!([s.marios.players[23]]));
    s.refused(Method::POST, &trades, &s.mario, Some(lopsided))
        .await;

    let player = s.marios.players[23];
    let marios = format!("{teams}/{}/players", s.marios.id);
    let held = format!("{marios}/{player}");
    let purchase = json!({"player_id": player, "price": 1});
    s.refused(Method::POST, &marios, &s.mario, Some(purchase.clone()))
        .await;
    s.done(Method::DELETE, &held, &s.mario, None).await;
    s.refused(Method::DELETE, &held, &s.mario, None).await;
    s.done(Method::POST, &marios, &s.mario, Some(purchase))
        .await;
    let roster = |team_ids: Value| {
        json!({
            "type": "roster.changed",
            "league_season_id": s.league_season_id,
            "team_ids": team_ids,
        })
    };
    assert_eq!(
        s.changes(after).await,
        [
            json!({
                "type": "team.created",
                "league_season_id": s.league_season_id,
                "team_ids": [daisys["id"]],
            }),
            roster(json!([s.marios.id, s.luigis.id])),
            roster(json!([s.marios.id])),
            roster(json!([s.marios.id])),
        ]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_lineup_is_a_change_that_tells_no_player(pool: PgPool) {
    let s = setup(pool).await;
    let after = s.last_change().await;
    for nth in [0, 0, 2] {
        s.submit(&s.mario, &s.marios, 2, s.marios.lineup(nth)).await;
    }
    let lineup = format!("{}/teams/{}/lineups/2", s.season, s.marios.id);
    s.refused(Method::PUT, &lineup, &s.luigi, Some(s.marios.lineup(3)))
        .await;

    let submitted = |version: i32| {
        json!({
            "type": "lineup.submitted",
            "league_season_id": s.league_season_id,
            "team_id": s.marios.id,
            "matchday": 2,
            "version": version,
        })
    };
    assert_eq!(s.changes(after).await, [submitted(1), submitted(2)]);
    let seen = text(s.feed(&s.luigi, "?after=0").await).await;
    assert!(seen.contains("lineup.submitted"));
    for player in &s.marios.players {
        assert!(!seen.contains(&player.to_string()), "{seen}");
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_scored_or_failed_matchday_is_a_change(pool: PgPool) {
    let s = setup(pool).await;
    let publisher_id = s.follow_new().await;
    s.submit(&s.mario, &s.marios, 1, s.marios.lineup(0)).await;
    let after = s.last_change().await;
    let failed = json!({
        "type": "matchday.failed",
        "league_season_id": s.league_season_id,
        "matchday": 1,
    });
    let scored = |version: i32| {
        json!({
            "type": "matchday.scored",
            "league_season_id": s.league_season_id,
            "matchday": 1,
            "version": version,
        })
    };

    s.publish(&publisher_id, 600).await;
    let processed = s
        .score_next(async |_| Ok(Err("no reason".to_owned())))
        .await;
    assert_eq!(processed, Processed::Failed("no reason".to_owned()));
    let set_id = s.publish(&publisher_id, 613).await;
    assert_eq!(s.request(MISSING).await, StatusCode::CONFLICT);
    let mut fragile = classic();
    fragile["team_score"] = json!(FRAGILE);
    s.rewrite_rules(&fragile).await;
    // Another reason than the one shown, then the same.
    for _ in 0..2 {
        assert_eq!(s.request(&set_id).await, StatusCode::CONFLICT);
    }
    assert_eq!(s.changes(after).await, [failed.clone(), failed]);

    s.rewrite_rules(&classic()).await;
    let after = s.last_change().await;
    assert!(matches!(
        s.score_next(async |inputs| Ok(Ok(nothing(&inputs)))).await,
        Processed::Scored(_)
    ));
    assert_eq!(s.changes(after).await, [scored(1)]);

    // The same run again, then one for a lineup handed in late.
    assert_eq!(s.request(&set_id).await, StatusCode::OK);
    assert_eq!(s.changes(after + 1).await, Vec::<Value>::new());
    s.submit(&s.mario, &s.marios, 1, s.marios.lineup(2)).await;
    assert_eq!(s.request(&set_id).await, StatusCode::OK);
    assert_eq!(s.changes(after + 2).await, [scored(2)]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_account_deleted_leaves_each_of_its_leagues(pool: PgPool) {
    let s = setup(pool).await;
    let alone = league(&s.app, &s.luigi, 2).await;
    let left = league(&s.app, &s.luigi, 3).await;
    let marios = join(&s.app, 3, &s.mario, "Mario").await;
    let former = join(&s.app, 3, &s.daisy, "Daisy").await;
    let uri = format!("/v1/leagues/{}", left.id);
    s.done(
        Method::DELETE,
        &format!("{uri}/members/{former}"),
        &s.daisy,
        None,
    )
    .await;

    let after = s.last_change().await;
    s.delete_account(&s.luigi).await;
    s.delete_account(&s.daisy).await;

    assert_eq!(
        s.changes(after).await,
        [
            json!({"type": "member.left", "member_ids": [s.luigi_member]}),
            json!({"type": "member.left", "member_ids": [s.daisy_member]}),
        ]
    );
    let page = s
        .done(
            Method::GET,
            &format!("{uri}/changes?after=2"),
            &s.mario,
            None,
        )
        .await;
    let changes: Vec<_> = page["changes"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|change| (&change["type"], &change["member_ids"]))
        .collect();
    assert_eq!(
        changes,
        [
            (&json!("member.left"), &json!([former])),
            (&json!("member.left"), &json!([left.member_id])),
            (&json!("member.changed"), &json!([marios])),
        ]
    );
    let of_alone: i64 =
        sqlx::query_scalar("SELECT count(*) FROM league_changes WHERE league_id = $1")
            .bind(alone.id)
            .fetch_one(&s.pool)
            .await
            .expect("changes");
    assert_eq!(of_alone, 0);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_change_shows_only_after_the_ones_before_it(pool: PgPool) {
    let s = setup(pool).await;
    let after = s.last_change().await;
    // Stops the next change as its transaction commits.
    sqlx::raw_sql(
        "CREATE FUNCTION pause() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN PERFORM pg_advisory_xact_lock_shared(1); RETURN NULL; END $$;
         CREATE CONSTRAINT TRIGGER pause AFTER INSERT ON league_changes
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION pause();",
    )
    .execute(&s.pool)
    .await
    .expect("trigger");
    let mut pause = s.pool.begin().await.expect("begin");
    sqlx::query("SELECT pg_advisory_xact_lock(1)")
        .execute(&mut *pause)
        .await
        .expect("pause");

    tokio::join!(
        s.submit(&s.mario, &s.marios, 2, s.marios.lineup(0)),
        async {
            s.wait_for_lock_waiters(1).await;
            s.submit(&s.luigi, &s.luigis, 2, s.luigis.lineup(0)).await;
        },
        async {
            s.wait_for_lock_waiters(2).await;
            assert_eq!(s.changes(after).await, Vec::<Value>::new());
            pause.commit().await.expect("commit");
        }
    );

    let teams: Vec<_> = s
        .changes(after)
        .await
        .into_iter()
        .map(|change| change["team_id"].clone())
        .collect();
    assert_eq!(teams, [json!(s.marios.id), json!(s.luigis.id)]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deletion_meets_a_lineup_and_a_run(pool: PgPool) {
    let s = setup(pool).await;
    let publisher_id = s.follow_new().await;
    s.publish(&publisher_id, 600).await;
    let after = s.last_change().await;

    let (scoring, started) = oneshot::channel();
    let (go_on, wait) = oneshot::channel();
    let (processed, ()) = tokio::join!(
        s.score_next(async |inputs| {
            scoring.send(()).expect("the others wait");
            wait.await.expect("go on");
            Ok(Ok(nothing(&inputs)))
        }),
        async {
            // The run holds the league when the others come.
            started.await.expect("scoring");
            tokio::join!(
                s.delete_account(&s.daisy),
                async {
                    s.wait_for_lock_waiters(1).await;
                    s.submit(&s.mario, &s.marios, 2, s.marios.lineup(0)).await;
                },
                async {
                    s.wait_for_lock_waiters(2).await;
                    go_on.send(()).expect("scoring");
                },
            );
        },
    );
    assert!(matches!(processed, Processed::Scored(_)));
    let changes = s.changes(after).await;
    assert_eq!(changes.len(), 3);
    assert_eq!(changes[0]["type"], "matchday.scored");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_write_that_rolls_back_leaves_no_change(pool: PgPool) {
    let s = setup(pool).await;
    let after = s.last_change().await;
    sqlx::raw_sql(
        "CREATE FUNCTION fail() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE 'the commit fails'; END $$;
         CREATE CONSTRAINT TRIGGER fail AFTER INSERT ON league_changes
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION fail();",
    )
    .execute(&s.pool)
    .await
    .expect("trigger");
    let renamed = json!({"name": "Lega dei campioni"});
    let failed = s
        .call(Method::PATCH, &s.uri, &s.mario, Some(renamed.clone()))
        .await;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    sqlx::query("DROP TRIGGER fail ON league_changes")
        .execute(&s.pool)
        .await
        .expect("drop");

    assert_eq!(s.changes(after).await, Vec::<Value>::new());
    s.done(Method::PATCH, &s.uri, &s.mario, Some(renamed)).await;
    assert_eq!(s.changes(after).await, [json!({"type": "league.renamed"})]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_change_of_a_type_this_server_does_not_know_is_sent_as_stored(pool: PgPool) {
    let s = setup(pool).await;
    let after = s.last_change().await;
    let rename = async |name: &str| {
        let name = json!({"name": name});
        s.done(Method::PATCH, &s.uri, &s.mario, Some(name)).await;
    };
    rename("Lega").await;
    sqlx::query(
        "WITH league AS (
             UPDATE leagues SET last_change = last_change + 1 WHERE id = $1
             RETURNING id, last_change
         )
         INSERT INTO league_changes (league_id, seq, kind, subject)
         SELECT id, last_change, 'coin.tossed', $2::jsonb FROM league",
    )
    .bind(s.league.id)
    .bind(json!({"league_season_id": s.league_season_id, "toss_ids": [MISSING]}).to_string())
    .execute(&s.pool)
    .await
    .expect("change");
    rename("Lega del bar").await;

    assert_eq!(
        s.changes(after).await,
        [
            json!({"type": "league.renamed"}),
            json!({
                "type": "coin.tossed",
                "league_season_id": s.league_season_id,
                "toss_ids": [MISSING],
            }),
            json!({"type": "league.renamed"}),
        ]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_league_keeps_its_last_500_changes(pool: PgPool) {
    let s = setup(pool).await;
    for n in s.last_change().await..501 {
        s.app
            .db
            .rename_league(sub(&s.mario), s.league.id, &format!("Lega {n}"))
            .await
            .expect("rename")
            .expect("allowed");
    }

    assert_problem(s.feed(&s.luigi, "?after=0").await, StatusCode::GONE).await;
    let mut read = 1;
    let mut pages = 0;
    while read < 501 {
        let response = s.feed(&s.luigi, &format!("?after={read}")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let page = json(response).await;
        assert_eq!(page["last_change"], 501);
        let numbers: Vec<_> = page["changes"]
            .as_array()
            .expect("changes")
            .iter()
            .map(|change| change["seq"].as_i64().expect("seq"))
            .collect();
        assert_eq!(numbers, (read + 1..=read + 50).collect::<Vec<_>>());
        read += 50;
        pages += 1;
    }
    assert_eq!(pages, 10);

    for nothing_after in ["?after=501", "?after=502", ""] {
        let response = s.feed(&s.luigi, nothing_after).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            json(response).await,
            json!({"changes": [], "last_change": 501})
        );
    }
    for wrong in ["?after=-1", "?after=last", "?after="] {
        assert_problem(s.feed(&s.luigi, wrong).await, StatusCode::BAD_REQUEST).await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn only_current_members_read_the_changes(pool: PgPool) {
    let s = setup(pool).await;
    assert_eq!(s.feed(&s.luigi, "?after=0").await.status(), StatusCode::OK);
    let daisy = format!("{}/members/{}", s.uri, s.daisy_member);
    s.done(Method::DELETE, &daisy, &s.mario, None).await;
    s.delete_account(&s.luigi).await;
    for token in [&s.peach, &s.daisy, &s.luigi] {
        assert_problem(s.feed(token, "?after=0").await, StatusCode::NOT_FOUND).await;
    }
    for league in [MISSING, "bar"] {
        let uri = format!("/v1/leagues/{league}/changes");
        let response = s.call(Method::GET, &uri, &s.mario, None).await;
        assert_problem(response, StatusCode::NOT_FOUND).await;
    }
    let client = s.app.public_client().await;
    let writer = access_token(&s.app, &client, "mario@example.it", "leagues:write").await;
    assert_eq!(s.feed(&writer, "").await.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        s.feed("nobody", "").await.status(),
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_list_of_leagues_is_new_only_when_one_changed(pool: PgPool) {
    let s = setup(pool).await;
    league(&s.app, &s.mario, 2).await;
    let list = async |known: &str| {
        let request = Request::get("/v1/leagues")
            .header(header::AUTHORIZATION, format!("Bearer {}", s.mario))
            .header(header::IF_NONE_MATCH, known)
            .body(Body::empty());
        let response = s.app.send(request.expect("request")).await;
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-cache"
        );
        let tag = response.headers()[header::ETAG].to_str().expect("tag");
        (response.status(), tag.to_owned())
    };
    let (status, first) = list("\"none\"").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        list(&first).await,
        (StatusCode::NOT_MODIFIED, first.clone())
    );

    s.submit(&s.luigi, &s.luigis, 2, s.luigis.lineup(0)).await;
    let (status, second) = list(&first).await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(second, first);
    s.submit(&s.luigi, &s.luigis, 2, s.luigis.lineup(0)).await;
    assert_eq!(list(&second).await.0, StatusCode::NOT_MODIFIED);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn changes_wait_for_the_replica(pool: PgPool) {
    sqlx::raw_sql(
        "CREATE SCHEMA stalled;
         CREATE TABLE stalled.leagues (LIKE public.leagues);
         CREATE TABLE stalled.league_changes (LIKE public.league_changes);",
    )
    .execute(&pool)
    .await
    .expect("schema");
    let options = (*pool.connect_options())
        .clone()
        .options([("search_path", "stalled")]);
    let replica = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("replica");
    let mut s = setup(pool.clone()).await;
    s.app.db = Db::with_replica(pool.clone(), replica);

    let changes = async |query: &str| json(s.feed(&s.mario, query).await).await;
    assert_eq!(s.last_change().await, 3);
    let nothing = json!({"changes": [], "last_change": 0});
    assert_eq!(changes("").await, nothing);
    assert_eq!(changes("?after=3").await, nothing);

    sqlx::raw_sql(
        "INSERT INTO stalled.leagues SELECT * FROM leagues;
         INSERT INTO stalled.league_changes SELECT * FROM league_changes;",
    )
    .execute(&pool)
    .await
    .expect("catch up");
    let page = changes("?after=2").await;
    assert_eq!(page["last_change"], 3);
    assert_eq!(page["changes"][0]["type"], "season.added");
}
