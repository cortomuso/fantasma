mod common;
mod league;

use std::collections::BTreeSet;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use common::{access_token, assert_problem, json};
use fantasma_domain::round_robin;
use league::{MISSING, Setup, Team, classic, setup};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

/// Classic, and two points more at home.
const HOME_BONUS: &str = "players.map(p, p.fantavoto).sum() + (home ? 200 : 0)";
/// Divides by zero when the home side has 67 points.
const FRAGILE_MATCH: &str = "{'home': 0 / (home_total - 6700), 'away': 0}";

fn round(matchday: i16, matches: &[(&Team, &Team)]) -> Value {
    let matches: Vec<Value> = matches
        .iter()
        .map(|(home, away)| json!({"home_team_id": home.id, "away_team_id": away.id}))
        .collect();
    json!({"matchday": matchday, "matches": matches})
}

fn drawn(name: &str, matchdays: &[i16]) -> Value {
    json!({"name": name, "format": {"kind": "championship"}, "matchdays": matchdays})
}

fn paired(name: &str, rounds: &[Value]) -> Value {
    json!({"name": name, "format": {"kind": "championship"}, "rounds": rounds})
}

impl Setup {
    fn competitions(&self) -> String {
        format!("{}/competitions", self.season)
    }

    /// Creates the competition and returns its path.
    async fn compete(&self, competition: Value) -> String {
        let uri = self.competitions();
        let created = self
            .done(Method::POST, &uri, &self.owner, competition)
            .await;
        format!("{uri}/{}", created["id"].as_str().expect("id"))
    }

    /// Mario at home to Luigi on matchday 2, and Luigi to Mario on matchday 3.
    async fn championship(&self) -> String {
        self.compete(paired(
            "Campionato",
            &[
                round(2, &[(&self.marios, &self.luigis)]),
                round(3, &[(&self.luigis, &self.marios)]),
            ],
        ))
        .await
    }

    /// Why the call was refused, which has to be with `status`.
    async fn denied(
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

    async fn rounds(&self, competition: &str) -> Vec<Value> {
        let page = self
            .get(&self.manager, &format!("{competition}/rounds"))
            .await;
        page["rounds"].as_array().expect("rounds").clone()
    }

    /// The result of the first match of the round.
    async fn result(&self, competition: &str, round: usize) -> Value {
        self.rounds(competition).await[round - 1]["matches"][0]["result"].clone()
    }

    async fn table(&self, competition: &str) -> Value {
        self.get(&self.manager, &format!("{competition}/table"))
            .await
    }

    /// Scores `matchday` with lineups of both teams: every player has 6 points, except one of
    /// Mario's starters.
    async fn play(&self, matchday: i16, marios: i32) -> String {
        self.submit_both(matchday).await;
        self.starts_in(matchday, -1).await;
        let set_id = self
            .publish(
                matchday,
                600,
                &[(self.marios.players[3], Some(marios))],
                true,
            )
            .await;
        self.settle().await;
        set_id
    }

    async fn publish_rules(&self, from: i16, rules: Value) {
        self.done(
            Method::POST,
            &format!("{}/rules", self.season),
            &self.owner,
            json!({"effective_from_matchday": from, "rules": rules}),
        )
        .await;
    }

    async fn stored_results(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM league_competition_results")
            .fetch_one(&self.pool)
            .await
            .expect("results")
    }

    async fn home_totals(&self, matchday: i16) -> Vec<Option<i64>> {
        sqlx::query_scalar(
            "SELECT home_total FROM team_scores WHERE matchday = $1 ORDER BY home_total",
        )
        .bind(matchday)
        .fetch_all(&self.pool)
        .await
        .expect("home totals")
    }

    async fn daisys_team(&self) -> Team {
        let team = self
            .done(
                Method::POST,
                &format!("{}/teams", self.season),
                &self.admin,
                json!({"name": "Daisy Chain"}),
            )
            .await;
        Team {
            id: Uuid::parse_str(team["id"].as_str().expect("id")).expect("uuid"),
            players: Vec::new(),
        }
    }
}

fn row(rank: u8, team: &Team, record: [i64; 7], total: i64) -> Value {
    let [played, won, drawn, lost, points, goals_for, goals_against] = record;
    json!({
        "rank": rank,
        "team_id": team.id,
        "played": played,
        "won": won,
        "drawn": drawn,
        "lost": lost,
        "points": points,
        "goals_for": goals_for,
        "goals_against": goals_against,
        "total": total,
    })
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_drawn_championship_shows_its_calendar_and_an_empty_table(pool: PgPool) {
    let s = setup(pool).await;
    let daisys = s.daisys_team().await;
    let created = s
        .done(
            Method::POST,
            &s.competitions(),
            &s.admin,
            drawn(" Campionato ", &[3, 2]),
        )
        .await;
    assert_eq!(created["name"], "Campionato");
    assert_eq!(created["format"], json!({"kind": "championship"}));
    let team_ids: Vec<Uuid> =
        serde_json::from_value(created["team_ids"].clone()).expect("team ids");
    assert_eq!(
        team_ids.iter().copied().collect::<BTreeSet<_>>(),
        [s.marios.id, s.luigis.id, daisys.id].into(),
        "everyone plays"
    );
    let uri = format!(
        "{}/{}",
        s.competitions(),
        created["id"].as_str().expect("id")
    );
    assert_eq!(s.get(&s.manager, &uri).await, created);
    assert_eq!(
        s.get(&s.manager, &s.competitions()).await,
        json!({"competitions": [created]})
    );

    let expected: Vec<Value> = [3, 2]
        .into_iter()
        .zip(round_robin(&team_ids, 2))
        .enumerate()
        .map(|(n, (matchday, matches))| {
            let [game] = matches[..] else {
                panic!("three teams play one match")
            };
            let resting = team_ids
                .iter()
                .find(|id| ![game.home, game.away].contains(id));
            json!({
                "round": n + 1,
                "matchday": matchday,
                "resting_team_ids": [resting],
                "matches": [{"home_team_id": game.home, "away_team_id": game.away}],
            })
        })
        .collect();
    assert_eq!(
        s.get(&s.manager, &format!("{uri}/rounds")).await,
        json!({"rounds": expected})
    );
    assert_eq!(
        s.get(&s.manager, &format!("{uri}/rounds?after=1")).await,
        json!({"rounds": [expected[1]]})
    );
    let table = s.table(&uri).await;
    assert_eq!(
        table["tie_breakers"],
        json!(["total", "head_to_head", "goal_difference", "goals_scored"])
    );
    for (row, team_id) in table["teams"]
        .as_array()
        .expect("teams")
        .iter()
        .zip(&team_ids)
    {
        assert_eq!(
            (&row["rank"], &row["team_id"]),
            (&json!(1), &json!(team_id))
        );
        assert_eq!((&row["played"], &row["total"]), (&json!(0), &json!(0)));
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_league_season_has_ten_competitions_drawn_apart_with_names_of_their_own(pool: PgPool) {
    let s = setup(pool).await;
    let daisys = s.daisys_team().await;
    let mut draws = BTreeSet::new();
    for n in 0..10 {
        let uri = s.compete(drawn(&format!("Coppa {n}"), &[2])).await;
        draws.insert(s.get(&s.owner, &uri).await["team_ids"].to_string());
        let again = s
            .denied(
                Method::POST,
                &s.competitions(),
                &s.owner,
                Some(drawn("Coppa 0", &[2])),
                StatusCode::CONFLICT,
            )
            .await;
        assert_eq!(again, "the league season has a competition with this name");
    }
    assert!(draws.len() > 1, "ten draws gave one order of {}", daisys.id);
    let eleventh = s
        .denied(
            Method::POST,
            &s.competitions(),
            &s.owner,
            Some(drawn("Coppa 10", &[2])),
            StatusCode::CONFLICT,
        )
        .await;
    assert_eq!(
        eleventh,
        "the league season has 10 competitions, the most it can have"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_calendar_the_teams_cannot_play_is_refused(pool: PgPool) {
    let s = setup(pool).await;
    let daisys = s.daisys_team().await;
    let missing = Team {
        id: Uuid::parse_str(MISSING).expect("uuid"),
        players: Vec::new(),
    };
    let with_teams = |mut competition: Value, teams: &[&Team]| {
        let team_ids: Vec<Uuid> = teams.iter().map(|team| team.id).collect();
        competition["team_ids"] = json!(team_ids);
        competition
    };
    let mut both = drawn("Coppa", &[2]);
    both["rounds"] = json!([]);
    let mut neither = drawn("Coppa", &[2]);
    neither.as_object_mut().expect("object").remove("matchdays");
    let (marios, luigis) = (&s.marios, &s.luigis);
    let one = round(2, &[(marios, luigis)]);
    for (competition, detail) in [
        (both, "send either matchdays or rounds".to_owned()),
        (neither, "send either matchdays or rounds".to_owned()),
        (
            drawn("Coppa", &[]),
            "a competition has at least one round".to_owned(),
        ),
        (
            paired("Coppa", &[]),
            "a competition has at least one round".to_owned(),
        ),
        (
            drawn("Coppa", &[2, 3, 2]),
            "two rounds are on matchday 2".to_owned(),
        ),
        (
            drawn("Coppa", &[2, 4]),
            "the season has no matchday 4".to_owned(),
        ),
        (
            with_teams(drawn("Coppa", &[2]), &[marios]),
            "a competition has 2 to 50 teams, not 1".to_owned(),
        ),
        (
            with_teams(drawn("Coppa", &[2]), &[marios, luigis, marios]),
            format!("team {} is listed twice", marios.id),
        ),
        (
            with_teams(drawn("Coppa", &[2]), &[marios, &missing]),
            format!("the league season has no team {MISSING}"),
        ),
        (
            with_teams(
                paired("Coppa", &[round(2, &[(marios, &daisys)])]),
                &[marios, luigis],
            ),
            format!("team {} does not take part", daisys.id),
        ),
        (
            paired("Coppa", &[round(2, &[(marios, marios)])]),
            format!("team {} plays against itself", marios.id),
        ),
        (
            paired("Coppa", &[round(2, &[(marios, luigis), (&daisys, marios)])]),
            format!("team {} has two matches on matchday 2", marios.id),
        ),
        (
            paired("Coppa", &[one.clone(), one]),
            "two rounds are on matchday 2".to_owned(),
        ),
    ] {
        let refused = s
            .denied(
                Method::POST,
                &s.competitions(),
                &s.owner,
                Some(competition),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await;
        assert_eq!(refused, detail);
    }
    for invalid in [
        drawn(" ", &[2]),
        json!({"name": "Coppa", "format": {"kind": "cup"}, "matchdays": [2]}),
    ] {
        s.denied(
            Method::POST,
            &s.competitions(),
            &s.owner,
            Some(invalid),
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    assert_eq!(
        s.get(&s.owner, &s.competitions()).await,
        json!({"competitions": []})
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_competition_has_fifty_teams_at_most(pool: PgPool) {
    let s = setup(pool).await;
    let add = async |count: i32| {
        sqlx::query(
            "WITH member AS (
                 INSERT INTO league_members (league_id, display_name, role)
                 SELECT league_id, 'Toad', 'member'
                 FROM league_seasons, generate_series(1, $1) WHERE id = $2
                 RETURNING id
             )
             INSERT INTO teams (league_season_id, member_id, name)
             SELECT $2, id, 'Toad' FROM member",
        )
        .bind(count)
        .bind(s.league_season_id)
        .execute(&s.pool)
        .await
        .expect("teams");
    };
    add(48).await;
    let uri = s.compete(drawn("Campionato", &[2, 3])).await;
    assert_eq!(
        s.table(&uri).await["teams"]
            .as_array()
            .expect("teams")
            .len(),
        50
    );
    assert_eq!(
        s.rounds(&uri).await[0]["matches"]
            .as_array()
            .expect("matches")
            .len(),
        25
    );
    add(1).await;
    let refused = s
        .denied(
            Method::POST,
            &s.competitions(),
            &s.owner,
            Some(drawn("Coppa", &[2])),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    assert_eq!(refused, "a competition has 2 to 50 teams, not 51");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_team_at_home_in_one_competition_and_away_in_another_has_two_totals(pool: PgPool) {
    let s = setup(pool).await;
    let mut rules = classic();
    rules["team_score"] = json!(HOME_BONUS);
    s.publish_rules(2, rules).await;
    let league = s.championship().await;
    let cup = s
        .compete(paired("Coppa", &[round(2, &[(&s.luigis, &s.marios)])]))
        .await;
    s.play(2, 1050).await;

    assert_eq!(
        s.result(&league, 1).await,
        json!({
            "run_version": 1,
            "home_total": 7250,
            "away_total": 6600,
            "home_goals": 2,
            "away_goals": 1,
            "home_points": 3,
            "away_points": 0,
        })
    );
    assert_eq!(
        s.result(&cup, 1).await,
        json!({
            "run_version": 1,
            "home_total": 6800,
            "away_total": 7050,
            "home_goals": 1,
            "away_goals": 1,
            "home_points": 1,
            "away_points": 1,
        })
    );
    assert_eq!(
        s.result(&league, 2).await,
        Value::Null,
        "matchday 3 is not scored"
    );
    assert_eq!(
        s.table(&league).await["teams"],
        json!([
            row(1, &s.marios, [1, 1, 0, 0, 3, 2, 1], 7250),
            row(2, &s.luigis, [1, 0, 0, 1, 0, 1, 2], 6600),
        ])
    );
    assert_eq!(
        s.table(&cup).await["teams"],
        json!([
            row(1, &s.marios, [1, 0, 1, 0, 1, 1, 1], 7050),
            row(2, &s.luigis, [1, 0, 1, 0, 1, 1, 1], 6800),
        ])
    );
    assert_eq!(
        s.standings().await,
        json!({"standings": [
            {"team_id": s.marios.id, "total": 7050, "matchdays": 1},
            {"team_id": s.luigis.id, "total": 6600, "matchdays": 1},
        ]})
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_matchday_without_a_round_is_scored_as_before(pool: PgPool) {
    let s = setup(pool).await;
    let mut rules = classic();
    rules["team_score"] = json!(HOME_BONUS);
    s.publish_rules(2, rules).await;
    s.play(2, 1050).await;
    let standings = json!({"standings": [
        {"team_id": s.marios.id, "total": 7050, "matchdays": 1},
        {"team_id": s.luigis.id, "total": 6600, "matchdays": 1},
    ]});
    assert_eq!(s.standings().await, standings);
    assert_eq!(s.home_totals(2).await, [None, None]);

    let refused = s
        .denied(
            Method::POST,
            &s.competitions(),
            &s.owner,
            Some(drawn("Campionato", &[3, 2])),
            StatusCode::CONFLICT,
        )
        .await;
    assert_eq!(refused, "matchday 2 has started or been scored");
    s.compete(drawn("Campionato", &[3])).await;
    s.play(3, 600).await;
    assert_eq!(s.home_totals(3).await, [Some(6800), Some(6800)]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_round_nobody_plays_still_fills_the_home_totals(pool: PgPool) {
    let s = setup(pool).await;
    let uri = s.compete(paired("Campionato", &[round(2, &[])])).await;
    s.play(2, 600).await;
    assert_eq!(s.home_totals(2).await, [Some(6600), Some(6600)]);
    let rounds = s.rounds(&uri).await;
    assert_eq!(rounds[0]["matches"], json!([]));
    assert_eq!(
        rounds[0]["resting_team_ids"]
            .as_array()
            .expect("resting")
            .len(),
        2
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_corrected_run_replaces_results_and_keeps_the_old_ones(pool: PgPool) {
    let s = setup(pool).await;
    let uri = s.championship().await;
    s.play(2, 1200).await;
    let first = s.result(&uri, 1).await;
    assert_eq!(
        (&first["home_goals"], &first["away_goals"]),
        (&json!(2), &json!(1))
    );

    let correction = s
        .publish(2, 600, &[(s.luigis.players[3], Some(1800))], true)
        .await;
    s.settle().await;
    assert_eq!(s.result(&uri, 1).await, first, "until someone accepts it");
    s.requested(&s.admin, 2, &correction).await;
    assert_eq!(
        s.result(&uri, 1).await,
        json!({
            "run_version": 2,
            "home_total": 6600,
            "away_total": 7800,
            "home_goals": 1,
            "away_goals": 3,
            "home_points": 0,
            "away_points": 3,
        })
    );
    assert_eq!(
        s.table(&uri).await["teams"],
        json!([
            row(1, &s.luigis, [1, 1, 0, 0, 3, 3, 1], 7800),
            row(2, &s.marios, [1, 0, 0, 1, 0, 1, 3], 6600),
        ])
    );
    let stored: Vec<(i32, i32, i32)> = sqlx::query_as(
        "SELECT run_version, home_goals, away_goals FROM league_competition_results
         ORDER BY run_version",
    )
    .fetch_all(&s.pool)
    .await
    .expect("results");
    assert_eq!(stored, [(1, 2, 1), (2, 1, 3)]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_match_keeps_the_points_of_its_rules_and_the_newest_order_the_table(pool: PgPool) {
    let s = setup(pool).await;
    let mut rules = classic();
    rules["points"] = json!({"win": 2, "draw": 1, "loss": 0});
    rules["tie_breakers"] = json!(["goal_difference", "total", "head_to_head", "goals_scored"]);
    s.publish_rules(3, rules).await;
    let uri = s.championship().await;
    s.play(2, 1200).await;
    let table = s.table(&uri).await;
    assert_eq!(
        table["tie_breakers"][0], "total",
        "round 1 is under the old"
    );
    assert_eq!(table["teams"][0]["points"], 3);

    s.play(3, 1200).await;
    assert_eq!(s.result(&uri, 2).await["away_points"], 2);
    let table = s.table(&uri).await;
    assert_eq!(
        table["tie_breakers"],
        json!(["goal_difference", "total", "head_to_head", "goals_scored"])
    );
    assert_eq!(table["teams"][0]["points"], 5);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_match_the_rules_cannot_score_fails_the_matchday(pool: PgPool) {
    let s = setup(pool).await;
    let uri = s.championship().await;
    let mut rules = classic();
    rules["match_result"] = json!(FRAGILE_MATCH);
    s.publish_rules(2, rules.clone()).await;
    s.play(2, 700).await;
    let failed = s.results(&s.manager, 2).await;
    assert_eq!(failed["status"], "failed");
    let reason = failed["reason"].as_str().expect("reason");
    assert!(
        reason.starts_with(&format!(
            "match {} against {}: match_result: ",
            s.marios.id, s.luigis.id
        )) && reason.contains("zero"),
        "{reason}"
    );

    rules["match_result"] = json!("{'home': 0, 'away': away_total - 5599}");
    s.rewrite_rules(s.league_season_id, &rules).await;
    s.publish(2, 600, &[], true).await;
    s.settle().await;
    let failed = s.results(&s.manager, 2).await;
    assert_eq!(
        failed["reason"],
        format!(
            "team {}: 1001 goals in a match are beyond 1000",
            s.luigis.id
        )
    );
    assert_eq!(s.stored_results().await, 0);
    assert_eq!(s.home_totals(2).await, [], "no run is stored");
    assert_eq!(s.result(&uri, 1).await, Value::Null);

    rules["match_result"] = json!("{'home': 0, 'away': away_total - 5600}");
    s.rewrite_rules(s.league_season_id, &rules).await;
    s.publish(2, 600, &[(s.marios.players[3], Some(650))], true)
        .await;
    s.settle().await;
    assert_eq!(s.result(&uri, 1).await["away_goals"], 1000);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_member_leaving_and_a_team_joining_change_no_calendar(pool: PgPool) {
    let s = setup(pool).await;
    let uri = s.championship().await;
    let calendar = s.rounds(&uri).await;
    let left = s
        .call(
            Method::DELETE,
            &format!("{}/members/{}", s.league, s.luigi_member),
            &s.owner,
            None,
        )
        .await;
    assert_eq!(left.status(), StatusCode::NO_CONTENT);
    let daisys = s.daisys_team().await;
    let get = async |path: &str| s.get(&s.owner, &format!("{uri}{path}")).await;
    assert_eq!(get("/rounds").await["rounds"], json!(calendar));
    assert_eq!(
        get("").await["team_ids"].as_array().expect("teams").len(),
        2
    );

    s.submit(&s.owner, &s.marios, 2, s.marios.lineup()).await;
    s.starts_in(2, -1).await;
    s.publish(2, 600, &[], true).await;
    s.settle().await;
    assert_eq!(
        get("/table").await["teams"],
        json!([
            row(1, &s.marios, [1, 1, 0, 0, 3, 1, 0], 6600),
            row(2, &s.luigis, [1, 0, 0, 1, 0, 0, 1], 0),
        ])
    );
    let cup = s
        .compete(paired("Coppa", &[round(3, &[(&s.marios, &daisys)])]))
        .await;
    let entered = s.get(&s.owner, &cup).await;
    assert_eq!(entered["team_ids"].as_array().expect("teams").len(), 3);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_postponed_round_keeps_its_matchday_and_counts_once_scored(pool: PgPool) {
    let s = setup(pool).await;
    let uri = s.championship().await;
    s.submit_both(2).await;
    s.starts_in(2, 24 * 30).await;
    s.play(3, 1200).await;
    let table = s.table(&uri).await;
    assert_eq!(table["teams"][0]["played"], 1, "round 1 has no result");
    assert_eq!(s.rounds(&uri).await[0]["matchday"], 2);
    assert_eq!(s.result(&uri, 1).await, Value::Null);

    s.starts_in(2, -1).await;
    s.publish(2, 600, &[], true).await;
    s.settle().await;
    assert_eq!(s.result(&uri, 1).await["home_points"], 1);
    assert_eq!(s.table(&uri).await["teams"][0]["played"], 2);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_round_changes_until_its_matchday_or_the_new_one_starts(pool: PgPool) {
    let s = setup(pool).await;
    let uri = s
        .compete(paired("Campionato", &[round(2, &[(&s.marios, &s.luigis)])]))
        .await;
    let first = format!("{uri}/rounds/1");
    let away = round(3, &[(&s.luigis, &s.marios)]);
    let changed = s.done(Method::PUT, &first, &s.admin, away.clone()).await;
    assert_eq!(
        changed,
        json!({
            "round": 1,
            "matchday": 3,
            "resting_team_ids": [],
            "matches": [{"home_team_id": s.luigis.id, "away_team_id": s.marios.id}],
        })
    );
    assert_eq!(s.rounds(&uri).await, [changed]);
    s.done(Method::PUT, &first, &s.owner, away.clone()).await;

    let refuse = async |uri: &str, round: &Value, status| {
        s.denied(Method::PUT, uri, &s.owner, Some(round.clone()), status)
            .await
    };
    let settled = "has started or been scored";
    assert_eq!(
        refuse(&first, &round(1, &[]), StatusCode::CONFLICT).await,
        format!("matchday 1 {settled}")
    );
    let invalid = StatusCode::UNPROCESSABLE_ENTITY;
    assert_eq!(
        refuse(&first, &round(4, &[]), invalid).await,
        "the season has no matchday 4"
    );
    assert_eq!(
        refuse(&first, &round(3, &[(&s.marios, &s.marios)]), invalid).await,
        format!("team {} plays against itself", s.marios.id)
    );
    let two = s.compete(drawn("Coppa", &[2, 3])).await;
    assert_eq!(
        refuse(&format!("{two}/rounds/1"), &round(3, &[]), invalid).await,
        "another round is on matchday 3"
    );
    for missing in ["2", "0", "x", "70000"] {
        refuse(
            &format!("{uri}/rounds/{missing}"),
            &away,
            StatusCode::NOT_FOUND,
        )
        .await;
    }

    s.play(3, 600).await;
    assert_eq!(
        refuse(&first, &round(2, &[]), StatusCode::CONFLICT).await,
        format!("matchday 3 {settled}"),
        "it leaves a matchday that started"
    );
    // A kick-off put back after the run does not open the round again.
    s.starts_in(3, 24).await;
    assert_eq!(
        refuse(&first, &away, StatusCode::CONFLICT).await,
        format!("matchday 3 {settled}")
    );
    assert_eq!(s.result(&uri, 1).await["home_points"], 1);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_competition_with_results_is_deleted_only_by_the_owner(pool: PgPool) {
    let s = setup(pool).await;
    let scored = s.championship().await;
    let unscored = s.compete(drawn("Coppa", &[3])).await;
    let marked = s.compete(drawn("Supercoppa", &[3])).await;
    s.play(2, 1200).await;
    let standings = s.standings().await;
    let delete =
        async |token: &str, uri: &str| s.call(Method::DELETE, uri, token, None).await.status();
    assert_eq!(delete(&s.manager, &unscored).await, StatusCode::FORBIDDEN);
    assert_eq!(delete(&s.admin, &unscored).await, StatusCode::NO_CONTENT);
    assert_eq!(delete(&s.owner, &marked).await, StatusCode::NO_CONTENT);
    assert_eq!(delete(&s.admin, &scored).await, StatusCode::FORBIDDEN);
    assert_eq!(s.stored_results().await, 1);
    assert_eq!(delete(&s.owner, &scored).await, StatusCode::NO_CONTENT);
    assert_eq!(delete(&s.owner, &scored).await, StatusCode::NOT_FOUND);
    assert_eq!(s.stored_results().await, 0);
    assert_eq!(s.standings().await, standings);
    assert_eq!(s.results(&s.owner, 2).await["status"], "scored");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_league_with_results_is_deleted_whole(pool: PgPool) {
    let s = setup(pool).await;
    s.championship().await;
    s.play(2, 600).await;
    let deleted = s.call(Method::DELETE, &s.league, &s.owner, None).await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    let left: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM league_competitions)
              + (SELECT count(*) FROM league_competition_results)",
    )
    .fetch_one(&s.pool)
    .await
    .expect("count");
    assert_eq!(left, 0);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn every_write_to_a_competition_is_a_change(pool: PgPool) {
    let s = setup(pool).await;
    let feed = format!("{}/changes", s.league);
    let before = s.get(&s.manager, &format!("{feed}?after=0")).await;
    let before = before["changes"].as_array().expect("changes").len();
    let uri = s.championship().await;
    let first = format!("{uri}/rounds/1");
    s.done(Method::PUT, &first, &s.owner, round(2, &[])).await;
    s.call(Method::DELETE, &uri, &s.owner, None).await;
    let after = s.get(&s.manager, &format!("{feed}?after=0")).await;
    let id = uri.rsplit('/').next().expect("id");
    let changes: Vec<Value> = after["changes"].as_array().expect("changes")[before..]
        .iter()
        .map(|change| {
            json!([
                change["type"],
                change["league_season_id"],
                change["competition_id"]
            ])
        })
        .collect();
    assert_eq!(
        changes,
        ["created", "changed", "deleted"].map(|kind| json!([
            format!("competition.{kind}"),
            s.league_season_id,
            id
        ]))
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn members_read_competitions_and_who_runs_the_league_writes_them(pool: PgPool) {
    let s = setup(pool).await;
    let uri = s.championship().await;
    let client = s.app.public_client().await;
    let reads = access_token(&s.app, &client, "mario@example.it", "leagues:read").await;
    let writes = access_token(&s.app, &client, "mario@example.it", "leagues:write").await;
    let first = format!("{uri}/rounds/1");
    for (method, uri, body) in [
        (Method::POST, s.competitions(), Some(drawn("Coppa", &[2]))),
        (Method::PUT, first, Some(round(3, &[]))),
        (Method::DELETE, uri.clone(), None),
    ] {
        for (token, status) in [
            (&s.manager, StatusCode::FORBIDDEN),
            (&s.outsider, StatusCode::NOT_FOUND),
        ] {
            s.denied(method.clone(), &uri, token, body.clone(), status)
                .await;
        }
        let response = s.call(method, &uri, &reads, body).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    let missing = format!("{}/{MISSING}", s.competitions());
    for path in ["", "/rounds", "/table"] {
        let missing = format!("{missing}{path}");
        s.denied(
            Method::GET,
            &missing,
            &s.manager,
            None,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
    s.denied(
        Method::PUT,
        &format!("{missing}/rounds/1"),
        &s.owner,
        Some(round(3, &[])),
        StatusCode::NOT_FOUND,
    )
    .await;
    for uri in [
        s.competitions(),
        uri.clone(),
        format!("{uri}/rounds"),
        format!("{uri}/table"),
    ] {
        s.denied(Method::GET, &uri, &s.outsider, None, StatusCode::NOT_FOUND)
            .await;
        let response = s.call(Method::GET, &uri, &writes, None).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = s.call(Method::GET, &uri, &s.manager, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-cache"
        );
        let etag = response.headers()[header::ETAG].clone();
        assert!(!etag.to_str().expect("etag").starts_with("W/"));
        let again = Request::get(&uri)
            .header(header::AUTHORIZATION, format!("Bearer {}", s.manager))
            .header(header::IF_NONE_MATCH, etag)
            .body(Body::empty())
            .expect("request");
        assert_eq!(s.app.send(again).await.status(), StatusCode::NOT_MODIFIED);
    }
    for page in [
        format!("{}?after=x", s.competitions()),
        format!("{uri}/rounds?after=x"),
    ] {
        s.denied(
            Method::GET,
            &page,
            &s.manager,
            None,
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_account_exports_the_results_of_a_team_it_left(pool: PgPool) {
    let s = setup(pool).await;
    let uri = s.championship().await;
    s.play(2, 1200).await;
    s.play(3, 1200).await;
    s.call(
        Method::DELETE,
        &format!("{}/members/{}", s.league, s.luigi_member),
        &s.manager,
        None,
    )
    .await;
    let cookie = s.app.signed_in("luigi@example.it").await;
    let export = json(s.app.get("/account/export", Some(&cookie)).await).await;
    let result = |round: i16, at_home: bool| {
        json!({
            "team_id": s.luigis.id,
            "competition_id": uri.rsplit('/').next(),
            "competition_name": "Campionato",
            "round": round,
            "matchday": round + 1,
            "run_version": 1,
            "at_home": at_home,
            "goals_for": 1,
            "goals_against": 2,
            "points": 0,
        })
    };
    assert_eq!(
        export["match_results"],
        json!([result(1, false), result(2, true)])
    );
    assert_eq!(export["team_scores"][0]["home_total"], 6600);
    assert!(
        !export["match_results"]
            .to_string()
            .contains(&s.marios.id.to_string())
    );
}
