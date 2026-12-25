mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use common::{App, access_token, assert_problem, claims, json};
use fantasma_store::{AddedSeason, Joined, Role};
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
    owner_member: Uuid,
    /// Plays the team the lineups are for.
    manager: String,
    manager_member: Uuid,
    admin: String,
    admin_member: Uuid,
    member: String,
    plain_member: Uuid,
    outsider: String,
    league_season_id: Uuid,
    /// The path of the league season.
    season: String,
    /// The path of the league.
    league: String,
    team_id: Uuid,
    /// The manager's: three goalkeepers, eight defenders, eight midfielders, six forwards.
    players: Vec<Uuid>,
}

/// A registry season whose matchday 1 started a month ago and whose matchdays 2 and 3 have not
/// started, and a player no team holds.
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
         INSERT INTO players (name, position, source, source_id, licence)
         VALUES ('Free agent', 'forward', 'wikidata', 'P0', 'CC0-1.0');",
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
async fn full_team(pool: &PgPool, league_season_id: Uuid, member_id: Uuid) -> (Uuid, Vec<Uuid>) {
    let team_id: Uuid = sqlx::query_scalar(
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
         )
         INSERT INTO roster_entries (team_id, league_season_id, player_id, role, price,
                                     acquired_at)
         SELECT $1, $2, id, position, 20, now() - interval '60 days' FROM signed",
    )
    .bind(team_id)
    .bind(league_season_id)
    .execute(pool)
    .await
    .expect("roster");
    let players = sqlx::query_scalar(
        "SELECT player_id FROM roster_entries WHERE team_id = $1 ORDER BY role, player_id",
    )
    .bind(team_id)
    .fetch_all(pool)
    .await
    .expect("players");
    (team_id, players)
}

/// Mario's league plays the registry season under Classic. Luigi plays a team with a full roster;
/// Daisy is an admin, Toad a plain member and Peach an outsider.
async fn setup(pool: PgPool) -> Setup {
    let season_id = registry(&pool).await;
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let mut tokens = Vec::new();
    for name in ["mario", "luigi", "daisy", "toad", "peach"] {
        let email = format!("{name}@example.it");
        tokens.push(access_token(&app, &client, &email, READ_WRITE).await);
    }
    let sub =
        |token: &str| Uuid::parse_str(claims(token)["sub"].as_str().expect("sub")).expect("uuid");
    let owner = sub(&tokens[0]);
    let league = app
        .db
        .create_league(owner, "Fantacalcio del bar", "Mario")
        .await
        .expect("league")
        .expect("account");
    app.db
        .create_invite(
            owner,
            league.id,
            &[1; 32],
            std::time::Duration::from_hours(1),
            None,
        )
        .await
        .expect("invite")
        .expect("allowed");
    let mut members = Vec::new();
    for (token, name) in tokens[1..4].iter().zip(["Luigi", "Daisy", "Toad"]) {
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
        .set_role(owner, league.id, members[1], Role::Admin)
        .await
        .expect("promote")
        .expect("allowed");
    let Ok(AddedSeason::Added(season)) = app
        .db
        .add_season(owner, league.id, season_id, 1, &classic().to_string())
        .await
        .expect("season")
    else {
        panic!("season not added");
    };
    let (team_id, players) = full_team(app.db.write(), season.id, members[0]).await;
    let [owner, manager, admin, member, outsider] = tokens.try_into().expect("five tokens");
    Setup {
        app,
        owner,
        owner_member: league.member_id,
        manager,
        manager_member: members[0],
        admin,
        admin_member: members[1],
        member,
        plain_member: members[2],
        outsider,
        league_season_id: season.id,
        season: format!("/v1/leagues/{}/seasons/{}", league.id, season.id),
        league: format!("/v1/leagues/{}", league.id),
        team_id,
        players,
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

    /// Turns to a new team, played by the member, in place of the current one.
    async fn turn_to_team_of(&mut self, member_id: Uuid) -> Uuid {
        (self.team_id, self.players) =
            full_team(self.app.db.write(), self.league_season_id, member_id).await;
        self.team_id
    }

    fn uri(&self, matchday: i16) -> String {
        format!("{}/teams/{}/lineups/{matchday}", self.season, self.team_id)
    }

    async fn put(&self, token: &str, matchday: i16, lineup: &Value) -> Response {
        self.call(
            Method::PUT,
            &self.uri(matchday),
            token,
            Some(lineup.clone()),
        )
        .await
    }

    /// The lineup as the response to submitting it returns it.
    async fn submit(&self, token: &str, matchday: i16, lineup: &Value) -> Value {
        let response = self.put(token, matchday, lineup).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        json(response).await
    }

    async fn get(&self, token: &str, uri: &str) -> Value {
        let response = self.call(Method::GET, uri, token, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        json(response).await
    }

    /// The team's lineup, which the matchday's list has too.
    async fn read(&self, token: &str, matchday: i16) -> Value {
        let lineup = self.get(token, &self.uri(matchday)).await;
        let page = self.get(token, &self.matchday(matchday)).await;
        assert!(
            page["lineups"]
                .as_array()
                .expect("lineups")
                .contains(&entry(self.team_id, &lineup)),
            "{lineup} is not in {page}"
        );
        lineup
    }

    /// The path of every team's lineup for the matchday.
    fn matchday(&self, matchday: i16) -> String {
        format!("{}/matchdays/{matchday}/lineups", self.season)
    }

    /// The team's `matchday` lineup, by version.
    async fn versions(&self, token: &str, matchday: i16) -> Value {
        self.get(token, &format!("{}/versions", self.uri(matchday)))
            .await
    }

    /// Publishes `rules` as the league season's newest version.
    async fn publish(&self, matchday: i16, rules: Value) {
        let published = self
            .call(
                Method::POST,
                &format!("{}/rules", self.season),
                &self.owner,
                Some(json!({"effective_from_matchday": matchday, "rules": rules})),
            )
            .await;
        assert_eq!(published.status(), StatusCode::CREATED);
    }

    async fn kick_off(&self, matchday: i16) {
        sqlx::query("UPDATE matchdays SET starts_at = now() WHERE number = $1")
            .bind(matchday)
            .execute(self.app.db.write())
            .await
            .expect("kick-off");
    }

    /// The manager's first players in the formation, with the players at `bench` behind them.
    fn lineup(&self, formation: [usize; 3], bench: &[usize]) -> Value {
        let [defenders, midfielders, forwards] = formation;
        let starters: Vec<Uuid> = [(0, 1), (3, defenders), (11, midfielders), (19, forwards)]
            .iter()
            .flat_map(|&(first, count)| &self.players[first..first + count])
            .copied()
            .collect();
        let bench: Vec<Uuid> = bench.iter().map(|&n| self.players[n]).collect();
        json!({"starters": starters, "bench": bench})
    }
}

/// `lineup` as a caller who sees it reads it.
fn visible(lineup: &Value) -> Value {
    let mut lineup = lineup.clone();
    lineup["status"] = json!("visible");
    lineup
}

/// `lineup`, as a read of the team returns it, in the list of its matchday.
fn entry(team_id: Uuid, lineup: &Value) -> Value {
    let mut lineup = lineup.clone();
    lineup["team_id"] = json!(team_id);
    lineup
}

fn sorted(ids: &Value) -> Vec<&str> {
    let mut ids: Vec<&str> = ids
        .as_array()
        .expect("ids")
        .iter()
        .map(|id| id.as_str().expect("id"))
        .collect();
    ids.sort_unstable();
    ids
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_league_sees_a_lineup_once_its_matchday_starts(pool: PgPool) {
    let s = setup(pool).await;
    for token in [&s.manager, &s.owner] {
        assert_eq!(s.read(token, 2).await, json!({"status": "none"}));
    }

    let sent = s.lineup([4, 3, 3], &[2, 1, 24, 9]);
    let submitted = s.submit(&s.manager, 2, &sent).await;
    assert_eq!(submitted["matchday"], 2);
    assert_eq!(submitted["version"], 1);
    assert_eq!(sorted(&submitted["starters"]), sorted(&sent["starters"]));
    assert_eq!(submitted["bench"], sent["bench"], "in the order sent");
    assert_eq!(submitted["rules_version"], 1);
    assert_eq!(submitted["late"], false);
    assert_eq!(submitted["submitted_by"], s.manager_member.to_string());
    assert!(submitted["submitted_at"].is_string());

    assert_eq!(s.read(&s.manager, 2).await, visible(&submitted));
    for token in [&s.owner, &s.admin, &s.member] {
        assert_eq!(s.read(token, 2).await, json!({"status": "hidden"}));
    }

    s.kick_off(2).await;
    for token in [&s.manager, &s.owner, &s.admin, &s.member] {
        assert_eq!(s.read(token, 2).await, visible(&submitted));
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_current_lineup_sent_again_is_returned_as_it_was(pool: PgPool) {
    let s = setup(pool).await;
    let sent = s.lineup([3, 4, 3], &[1, 9]);
    let first = s.submit(&s.manager, 2, &sent).await;
    let mut shuffled = sent.clone();
    shuffled["starters"]
        .as_array_mut()
        .expect("starters")
        .reverse();
    assert_eq!(s.submit(&s.manager, 2, &shuffled).await, first);

    let mut rebenched = sent.clone();
    rebenched["bench"].as_array_mut().expect("bench").reverse();
    let second = s.submit(&s.manager, 2, &rebenched).await;
    assert_eq!(second["version"], 2, "the order of the bench counts");
    assert_eq!(second["bench"], rebenched["bench"]);
    assert_eq!(s.read(&s.manager, 2).await, visible(&second));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_lineup_the_rules_turn_down_says_what_is_wrong(pool: PgPool) {
    let s = setup(pool).await;
    let stranger: Uuid = sqlx::query_scalar("SELECT id FROM players WHERE name = 'Free agent'")
        .fetch_one(s.app.db.write())
        .await
        .expect("stranger");
    let goalkeeper = s.players[0];
    let mut twice = s.lineup([4, 3, 3], &[1]);
    twice["bench"] = json!([goalkeeper]);
    let mut unknown = s.lineup([4, 3, 3], &[1]);
    unknown["bench"] = json!([stranger]);
    let mut two_goalkeepers = s.lineup([4, 3, 2], &[]);
    two_goalkeepers["starters"]
        .as_array_mut()
        .expect("starters")
        .push(json!(s.players[1]));
    for (lineup, detail) in [
        (
            s.lineup([4, 3, 2], &[]),
            "a lineup has 11 starters, not 10".to_owned(),
        ),
        (
            s.lineup([4, 3, 3], &[1, 2, 8, 9, 10, 16, 17, 18]),
            "the rules allow 7 players on the bench, not 8".to_owned(),
        ),
        (twice, format!("player {goalkeeper} is in the lineup twice")),
        (
            unknown,
            format!("the team does not hold player {stranger} for this matchday"),
        ),
        (
            two_goalkeepers,
            "a lineup starts exactly one goalkeeper, not 2".to_owned(),
        ),
        (
            s.lineup([2, 5, 3], &[]),
            "the rules do not allow the formation 2-5-3".to_owned(),
        ),
    ] {
        let refused =
            assert_problem(s.put(&s.manager, 2, &lineup).await, StatusCode::BAD_REQUEST).await;
        assert_eq!(refused["detail"], detail);
    }
    for malformed in [
        json!({"starters": []}),
        json!({"starters": ["x"], "bench": []}),
    ] {
        assert_problem(
            s.put(&s.manager, 2, &malformed).await,
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    assert_eq!(s.read(&s.manager, 2).await, json!({"status": "none"}));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_plain_member_submits_for_their_own_team_only(pool: PgPool) {
    let s = setup(pool).await;
    let lineup = s.lineup([4, 4, 2], &[1]);
    assert_problem(s.put(&s.member, 2, &lineup).await, StatusCode::FORBIDDEN).await;
    let client = s.app.public_client().await;
    let read_only = access_token(&s.app, &client, "luigi@example.it", "leagues:read").await;
    assert_eq!(
        s.put(&read_only, 2, &lineup).await.status(),
        StatusCode::FORBIDDEN
    );

    let missing_team = format!("{}/teams/{MISSING}/lineups/2", s.season);
    let missing_season = format!(
        "{}/seasons/{MISSING}/teams/{}/lineups/2",
        s.league, s.team_id
    );
    let unnumbered = format!("{}/teams/{}/lineups/first", s.season, s.team_id);
    for (token, uri) in [
        (&s.outsider, &s.uri(2)),
        (&s.manager, &s.uri(99)),
        (&s.owner, &missing_team),
        (&s.owner, &missing_season),
        (&s.manager, &unnumbered),
    ] {
        for (method, body) in [(Method::PUT, Some(lineup.clone())), (Method::GET, None)] {
            assert_problem(
                s.call(method, uri, token, body).await,
                StatusCode::NOT_FOUND,
            )
            .await;
        }
    }
    assert_eq!(s.read(&s.manager, 2).await, json!({"status": "none"}));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn after_the_deadline_the_owner_and_admins_enter_late_lineups(pool: PgPool) {
    let s = setup(pool).await;
    let lineup = s.lineup([4, 4, 2], &[1]);
    let refused = assert_problem(s.put(&s.manager, 1, &lineup).await, StatusCode::CONFLICT).await;
    assert_eq!(
        refused["detail"],
        "the matchday has started: only the owner and admins still enter lineups"
    );

    let entered = s.submit(&s.admin, 1, &lineup).await;
    assert_eq!(entered["late"], true);
    assert_eq!(entered["submitted_by"], s.admin_member.to_string());
    for token in [&s.manager, &s.member, &s.admin] {
        assert_eq!(s.read(token, 1).await, visible(&entered));
    }

    let promoted = s
        .call(
            Method::PATCH,
            &format!("{}/members/{}", s.league, s.manager_member),
            &s.owner,
            Some(json!({"role": "admin"})),
        )
        .await;
    assert_eq!(promoted.status(), StatusCode::OK);
    let own = s.submit(&s.manager, 1, &s.lineup([3, 4, 3], &[1])).await;
    assert_eq!(own["late"], true, "an admin's own team is no exception");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_lineup_submitted_hidden_stays_hidden_until_the_deadline(pool: PgPool) {
    let s = setup(pool).await;
    let hidden = json!({"status": "hidden"});
    s.submit(&s.manager, 2, &s.lineup([4, 4, 2], &[1])).await;
    let replaced = s.submit(&s.admin, 2, &s.lineup([4, 3, 3], &[1])).await;
    assert_eq!(replaced["version"], 2);
    assert_eq!(replaced["late"], false);
    for token in [&s.owner, &s.admin, &s.member] {
        assert_eq!(s.read(token, 2).await, hidden);
    }
    assert_eq!(s.read(&s.manager, 2).await, visible(&replaced));

    let mut open = classic();
    open["lineup"]["visibility"] = json!("on_submission");
    s.publish(2, open).await;
    for token in [&s.owner, &s.admin, &s.member] {
        assert_eq!(s.read(token, 2).await, hidden);
    }

    let shown = s.submit(&s.manager, 2, &s.lineup([3, 4, 3], &[1])).await;
    assert_eq!(shown["rules_version"], 2);
    for token in [&s.owner, &s.admin, &s.member, &s.manager] {
        assert_eq!(s.read(token, 2).await, visible(&shown));
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_matchday_without_a_lineup_follows_the_leagues_rule(pool: PgPool) {
    let s = setup(pool).await;
    let second = s.submit(&s.manager, 2, &s.lineup([4, 4, 2], &[1])).await;
    assert_eq!(s.read(&s.manager, 3).await, visible(&second));
    assert_eq!(second["matchday"], 2, "a carried lineup names its own");
    assert_eq!(s.read(&s.member, 3).await, json!({"status": "hidden"}));

    let mut strict = classic();
    strict["lineup"]["missing"] = json!("none");
    s.publish(3, strict).await;
    for token in [&s.manager, &s.member] {
        assert_eq!(s.read(token, 3).await, json!({"status": "none"}));
    }
    assert_eq!(s.read(&s.manager, 2).await, visible(&second));

    let third = s.submit(&s.manager, 3, &s.lineup([3, 4, 3], &[1])).await;
    assert_eq!(third["version"], 1);
    assert_eq!(s.read(&s.manager, 3).await, visible(&third));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_team_whose_member_left_takes_no_lineup(pool: PgPool) {
    let s = setup(pool).await;
    let submitted = s.submit(&s.manager, 2, &s.lineup([4, 4, 2], &[1])).await;
    let removed = s
        .call(
            Method::DELETE,
            &format!("{}/members/{}", s.league, s.manager_member),
            &s.owner,
            None,
        )
        .await;
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);

    for matchday in [1, 2] {
        let refused = assert_problem(
            s.put(&s.owner, matchday, &s.lineup([4, 3, 3], &[1])).await,
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(
            refused["detail"],
            format!(
                "the member who plays team {} has left the league",
                s.team_id
            )
        );
    }
    s.kick_off(2).await;
    assert_eq!(s.read(&s.member, 2).await, visible(&submitted));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_matchday_lists_what_each_team_has_as_the_caller_may_see_it(pool: PgPool) {
    let mut s = setup(pool).await;
    let luigis = s.team_id;
    let hidden = s.submit(&s.manager, 3, &s.lineup([4, 4, 2], &[1])).await;
    let mut open = classic();
    open["lineup"]["visibility"] = json!("on_submission");
    s.publish(3, open).await;
    let marios = s.turn_to_team_of(s.owner_member).await;
    let shown = s.submit(&s.owner, 3, &s.lineup([4, 3, 3], &[])).await;
    let daisys = s.turn_to_team_of(s.admin_member).await;
    let carried = s.submit(&s.owner, 1, &s.lineup([3, 4, 3], &[2])).await;
    assert_eq!(carried["matchday"], 1);
    let toads = s.turn_to_team_of(s.plain_member).await;

    let listed = |luigis_lineup: Value| {
        let mut lineups = [
            (luigis, luigis_lineup),
            (marios, visible(&shown)),
            (daisys, visible(&carried)),
            (toads, json!({"status": "none"})),
        ];
        lineups.sort_by_key(|(team_id, _)| *team_id);
        json!({"lineups": lineups.map(|(team_id, lineup)| entry(team_id, &lineup))})
    };
    assert_eq!(
        s.get(&s.manager, &s.matchday(3)).await,
        listed(visible(&hidden)),
        "their own"
    );
    for token in [&s.owner, &s.admin, &s.member] {
        assert_eq!(
            s.get(token, &s.matchday(3)).await,
            listed(json!({"status": "hidden"}))
        );
    }
    s.kick_off(3).await;
    for token in [&s.manager, &s.owner, &s.admin, &s.member] {
        assert_eq!(s.get(token, &s.matchday(3)).await, listed(visible(&hidden)));
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_matchdays_lineups_come_in_pages(pool: PgPool) {
    let s = setup(pool).await;
    let submitted = s.submit(&s.manager, 2, &s.lineup([4, 4, 2], &[1])).await;
    let mut teams: Vec<Uuid> = sqlx::query_scalar(
        "WITH joined AS (
             INSERT INTO league_members (league_id, display_name, role)
             SELECT id, 'Member ' || n, 'member' FROM leagues, generate_series(1, 50) n
             RETURNING id, display_name
         )
         INSERT INTO teams (league_season_id, member_id, name)
         SELECT league_seasons.id, joined.id, display_name FROM league_seasons, joined
         RETURNING id",
    )
    .fetch_all(s.app.db.write())
    .await
    .expect("teams");
    teams.push(s.team_id);
    teams.sort_unstable();
    let expected: Vec<Value> = teams
        .iter()
        .map(|&team_id| {
            if team_id == s.team_id {
                entry(team_id, &visible(&submitted))
            } else {
                entry(team_id, &json!({"status": "none"}))
            }
        })
        .collect();

    assert_eq!(
        s.get(&s.manager, &s.matchday(2)).await,
        json!({"lineups": expected[..50], "next": teams[49]})
    );
    let rest = format!("{}?after={}", s.matchday(2), teams[49]);
    assert_eq!(
        s.get(&s.manager, &rest).await,
        json!({"lineups": expected[50..]})
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn each_version_is_shown_to_those_who_may_see_it(pool: PgPool) {
    let s = setup(pool).await;
    let first = s.submit(&s.manager, 2, &s.lineup([4, 4, 2], &[1])).await;
    let second = s.submit(&s.owner, 2, &s.lineup([4, 3, 3], &[1])).await;
    let hidden = json!({"status": "hidden"});
    assert_eq!(
        s.versions(&s.manager, 2).await,
        json!({"versions": [visible(&first), visible(&second)]})
    );
    for token in [&s.owner, &s.admin, &s.member] {
        assert_eq!(
            s.versions(token, 2).await,
            json!({"versions": [hidden, hidden]})
        );
    }

    let mut open = classic();
    open["lineup"]["visibility"] = json!("on_submission");
    s.publish(2, open).await;
    let third = s.submit(&s.manager, 2, &s.lineup([3, 4, 3], &[1])).await;
    assert_eq!(
        s.versions(&s.owner, 2).await,
        json!({"versions": [hidden, hidden, visible(&third)]})
    );

    s.kick_off(2).await;
    let fourth = s.submit(&s.admin, 2, &s.lineup([5, 3, 2], &[1])).await;
    assert_eq!(fourth["late"], true);
    assert_eq!(fourth["submitted_by"], s.admin_member.to_string());
    for token in [&s.manager, &s.owner, &s.admin, &s.member] {
        assert_eq!(
            s.versions(token, 2).await,
            json!({
                "versions": [
                    visible(&first),
                    visible(&second),
                    visible(&third),
                    visible(&fourth)
                ]
            })
        );
    }
    assert_eq!(
        s.versions(&s.manager, 3).await,
        json!({"versions": []}),
        "a carried lineup is a version of its own matchday's"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_lineups_versions_come_in_pages(pool: PgPool) {
    let s = setup(pool).await;
    s.submit(&s.manager, 2, &s.lineup([4, 4, 2], &[1])).await;
    sqlx::query(
        "INSERT INTO lineups
         SELECT team_id, matchday, n, starters, bench, rules_version, late, submitted_by,
                submitted_at
         FROM lineups, generate_series(2, 51) n",
    )
    .execute(s.app.db.write())
    .await
    .expect("versions");
    let numbers = |page: &Value| -> Vec<i64> {
        page["versions"]
            .as_array()
            .expect("versions")
            .iter()
            .map(|version| version["version"].as_i64().expect("version"))
            .collect()
    };
    let page = s.versions(&s.manager, 2).await;
    assert_eq!(numbers(&page), Vec::from_iter(1..=50));
    assert_eq!(page["next"], 50);
    let rest = s
        .get(&s.manager, &format!("{}/versions?after=50", s.uri(2)))
        .await;
    assert_eq!(numbers(&rest), [51]);
    assert_eq!(rest.get("next"), None);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn lineups_are_listed_to_members_who_name_what_exists(pool: PgPool) {
    let s = setup(pool).await;
    let client = s.app.public_client().await;
    let write_only = access_token(&s.app, &client, "luigi@example.it", "leagues:write").await;
    let versions = format!("{}/versions", s.uri(2));
    for uri in [&s.matchday(2), &versions] {
        assert_problem(
            s.call(Method::GET, &format!("{uri}?after=x"), &s.manager, None)
                .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_problem(
            s.call(Method::GET, uri, &s.outsider, None).await,
            StatusCode::NOT_FOUND,
        )
        .await;
        for (token, status) in [
            (write_only.as_str(), StatusCode::FORBIDDEN),
            ("nope", StatusCode::UNAUTHORIZED),
        ] {
            assert_eq!(s.call(Method::GET, uri, token, None).await.status(), status);
        }
    }
    for uri in [
        s.matchday(99),
        format!("{}/matchdays/first/lineups", s.season),
        format!("{}/seasons/{MISSING}/matchdays/2/lineups", s.league),
        format!("{}/versions", s.uri(99)),
        format!("{}/teams/{}/lineups/first/versions", s.season, s.team_id),
        format!("{}/teams/{MISSING}/lineups/2/versions", s.season),
        format!("{}/teams/nope/lineups/2/versions", s.season),
    ] {
        assert_problem(
            s.call(Method::GET, &uri, &s.manager, None).await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
}
