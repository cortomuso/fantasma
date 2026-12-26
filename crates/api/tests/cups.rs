mod common;
mod league;

use axum::http::{Method, StatusCode};
use common::json;
use league::{Setup, Team, classic, full_team, setup};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

/// Two points more at home.
const HOME_BONUS: &str = "players.map(p, p.fantavoto).sum() + (home ? 200 : 0)";
/// The home side wins 5-0, but it divides by zero with 67 points.
const FIVE_AT_HOME: &str = "{'home': home_total == 6700 ? 1 / (home_total - 6700) : 5, 'away': 0}";
const INVALID: StatusCode = StatusCode::UNPROCESSABLE_ENTITY;

/// A league where every team's lineup for matchday 2 counts until the last matchday, the tenth.
/// Teams go by their place in `teams`, where Mario's is the first and Luigi's the second.
struct League {
    s: Setup,
    teams: Vec<Team>,
}

fn pairs(pairs: &[(usize, usize)]) -> Vec<(usize, Option<usize>)> {
    pairs.iter().map(|(one, two)| (*one, Some(*two))).collect()
}

async fn league(pool: PgPool, teams: usize) -> League {
    let s = setup(pool).await;
    sqlx::query(
        "INSERT INTO matchdays (season_id, number, starts_at, source, licence)
         SELECT $1, n, now() + n * interval '7 days', 'openfootball', 'CC0-1.0'
         FROM generate_series(4, 10) n",
    )
    .bind(s.season_id)
    .execute(&s.pool)
    .await
    .expect("matchdays");
    let mut added = Vec::new();
    for n in 2..teams {
        let member_id: Uuid = sqlx::query_scalar(
            "INSERT INTO league_members (league_id, display_name, role)
             SELECT league_id, $2, 'member' FROM league_seasons WHERE id = $1 RETURNING id",
        )
        .bind(s.league_season_id)
        .bind(format!("Toad {n}"))
        .fetch_one(&s.pool)
        .await
        .expect("member");
        let team = full_team(&s.pool, s.league_season_id, member_id).await;
        let ids = |ids: &Value| serde_json::from_value::<Vec<Uuid>>(ids.clone()).expect("ids");
        let lineup = team.lineup();
        sqlx::query(
            "INSERT INTO lineups (team_id, matchday, version, starters, bench, rules_version, late,
                                  submitted_by, submitted_at)
             VALUES ($1, 2, 1, $2, $3, 1, false, $4, now() - interval '2 days')",
        )
        .bind(team.id)
        .bind(ids(&lineup["starters"]))
        .bind(ids(&lineup["bench"]))
        .bind(member_id)
        .execute(&s.pool)
        .await
        .expect("lineup");
        added.push(team);
    }
    s.submit_both(2).await;
    sqlx::query("UPDATE lineups SET submitted_at = now() - interval '2 days'")
        .execute(&s.pool)
        .await
        .expect("submitted");
    let clone = |team: &Team| Team {
        id: team.id,
        players: team.players.clone(),
    };
    let teams = [clone(&s.marios), clone(&s.luigis)]
        .into_iter()
        .chain(added);
    League {
        teams: teams.collect(),
        s,
    }
}

impl League {
    /// The ids of the first `count` teams, the best seed first.
    fn seeds(&self, count: usize) -> Vec<Uuid> {
        self.teams[..count].iter().map(|team| team.id).collect()
    }

    fn cup(&self, legs: u8, groups: &Value, matchdays: &[i16]) -> Value {
        let mut format = json!({"kind": "cup", "legs": legs});
        if !groups.is_null() {
            format["groups"] = groups.clone();
        }
        json!({
            "name": "Coppa",
            "format": format,
            "team_ids": self.seeds(self.teams.len()),
            "matchdays": matchdays,
        })
    }

    /// Publishes fantavoti that give each team its total in hundredths, 6000 at least.
    async fn publish(&self, matchday: i16, totals: &[i32]) -> String {
        assert_eq!(totals.len(), self.teams.len());
        let mut fantavoti = Vec::new();
        for (team, total) in self.teams.iter().zip(totals) {
            fantavoti.extend(team.players.iter().map(|id| (*id, Some(600))));
            fantavoti.push((team.players[3], Some(total - 6000)));
        }
        self.s.publish(matchday, 600, &fantavoti, true).await
    }

    async fn score(&self, matchday: i16, totals: &[i32]) -> String {
        self.s.starts_in(matchday, -1).await;
        let set_id = self.publish(matchday, totals).await;
        self.s.settle().await;
        let results = self.s.results(&self.s.owner, matchday).await;
        assert_eq!(results["status"], "scored", "{results}");
        set_id
    }

    async fn correct(&self, matchday: i16, totals: &[i32]) {
        let set_id = self.publish(matchday, totals).await;
        self.s.settle().await;
        self.s.requested(&self.s.owner, matchday, &set_id).await;
    }

    fn nth(&self, team_id: &Value) -> Option<usize> {
        self.teams
            .iter()
            .position(|team| *team_id == json!(team.id))
    }

    fn pairings(&self, round: &Value) -> Vec<(usize, Option<usize>)> {
        let matches = round["matches"].as_array().expect("matches").iter();
        matches
            .map(|game| {
                let home = self.nth(&game["home_team_id"]).expect("home team");
                (home, self.nth(&game["away_team_id"]))
            })
            .collect()
    }

    /// The winner of each tie of the round and why, such as `0 by goals`.
    fn winners(&self, round: &Value) -> Vec<String> {
        let matches = round["matches"].as_array().expect("matches").iter();
        matches
            .map(|game| match self.nth(&game["winner_team_id"]) {
                Some(winner) => {
                    format!("{winner} by {}", game["decided_by"].as_str().expect("why"))
                }
                None => "none".to_owned(),
            })
            .collect()
    }

    /// The pairings of each round.
    async fn bracket(&self, cup: &str) -> Vec<Vec<(usize, Option<usize>)>> {
        let rounds = self.s.rounds(cup).await;
        rounds.iter().map(|round| self.pairings(round)).collect()
    }

    /// How many changes of competitions the league's feed has.
    async fn competition_changes(&self) -> usize {
        let feed = format!("{}/changes?after=0", self.s.league);
        let feed = self.s.get(&self.s.owner, &feed).await;
        let changes = feed["changes"].as_array().expect("changes").iter();
        changes
            .filter(|change| change["type"] == "competition.changed")
            .count()
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_cup_of_ten_with_groups_and_two_legs_ends_with_one_winner(pool: PgPool) {
    let l = league(pool, 10).await;
    let groups = json!({"count": 2, "legs": 1, "qualifiers": 2});
    let matchdays: Vec<i16> = (2..=10).collect();
    let uri = l.s.compete(l.cup(2, &groups, &matchdays)).await;
    let rounds = l.s.rounds(&uri).await;
    assert_eq!(rounds[0]["stage"], json!({"kind": "group"}));
    assert_eq!(
        rounds[0]["resting_team_ids"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(rounds[0]["matches"][0].get("slot"), None);
    assert_eq!(
        rounds[6],
        json!({
            "round": 7,
            "matchday": 8,
            "stage": {"kind": "knockout", "teams": 4, "leg": 2},
            "matches": [],
        })
    );

    // Three goals for the worst seed, two for the best, one for two others and none for the rest.
    let totals = [7200, 6600, 6000, 6600, 6000, 6000, 6000, 6000, 6000, 7800];
    for matchday in 2..=5 {
        l.score(matchday, &totals).await;
        assert_eq!(l.bracket(&uri).await[5..], vec![vec![]; 4]);
    }
    l.score(6, &totals).await;
    let first = pairs(&[(1, 0), (3, 9)]);
    let second = pairs(&[(0, 1), (9, 3)]);
    assert_eq!(
        l.bracket(&uri).await[5..],
        [first.clone(), second.clone(), vec![], vec![]]
    );
    let table = l.s.table(&uri).await;
    let order: Vec<Vec<_>> = table["groups"]
        .as_array()
        .expect("groups")
        .iter()
        .map(|group| {
            let teams = group["teams"].as_array().expect("teams").iter();
            teams
                .map(|row| l.nth(&row["team_id"]).expect("team"))
                .collect()
        })
        .collect();
    assert_eq!(order, [[0, 3, 4, 7, 8], [9, 1, 2, 5, 6]]);
    assert_eq!(table["groups"][0]["teams"][0]["points"], 12);

    l.score(7, &totals).await;
    let rounds = l.s.rounds(&uri).await;
    assert_eq!(
        rounds[5]["matches"][0],
        json!({
            "slot": 1,
            "home_team_id": l.teams[1].id,
            "away_team_id": l.teams[0].id,
            "result": {
                "run_version": 1,
                "home_total": 6600,
                "away_total": 7200,
                "home_goals": 1,
                "away_goals": 2,
            },
        })
    );
    assert_eq!(l.winners(&rounds[6]), ["none", "none"]);
    l.score(8, &totals).await;
    let rounds = l.s.rounds(&uri).await;
    assert_eq!(l.winners(&rounds[5]), ["none", "none"], "the first leg");
    assert_eq!(l.winners(&rounds[6]), ["0 by goals", "9 by goals"]);
    l.score(9, &totals).await;
    l.score(10, &totals).await;
    let rounds = l.s.rounds(&uri).await;
    assert_eq!(
        l.bracket(&uri).await[5..],
        [first, second, pairs(&[(9, 0)]), pairs(&[(0, 9)])]
    );
    assert_eq!(l.winners(&rounds[8]), ["9 by goals"]);
    assert_eq!(l.s.table(&uri).await, table, "the knockout is not in it");
    let last = l.s.get(&l.s.owner, &format!("{uri}/rounds?after=8")).await;
    assert_eq!(last, json!({"rounds": [rounds[8]]}));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_level_tie_goes_to_the_total_and_then_to_the_better_seed(pool: PgPool) {
    let l = league(pool, 4).await;
    let uri = l.s.compete(l.cup(1, &Value::Null, &[2, 3])).await;
    assert_eq!(l.bracket(&uri).await, [pairs(&[(0, 3), (1, 2)]), vec![]]);
    l.score(2, &[6600, 6600, 6600, 6700]).await;
    let rounds = l.s.rounds(&uri).await;
    assert_eq!(l.winners(&rounds[0]), ["3 by total", "1 by seed"]);
    assert_eq!(l.pairings(&rounds[1]), pairs(&[(1, 3)]));
    l.score(3, &[6600, 6600, 6600, 7200]).await;
    let rounds = l.s.rounds(&uri).await;
    assert_eq!(l.winners(&rounds[1]), ["3 by goals"]);
    l.s.denied(
        Method::GET,
        &format!("{uri}/table"),
        &l.s.owner,
        None,
        StatusCode::NOT_FOUND,
    )
    .await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn two_level_legs_add_up_before_the_seed_decides(pool: PgPool) {
    let l = league(pool, 4).await;
    let uri = l.s.compete(l.cup(2, &Value::Null, &[2, 3, 4, 5])).await;
    // The first tie is 2-1 and 1-2 on 72 and 66 points each; the second has one more point.
    l.score(2, &[7200, 7200, 6600, 6600]).await;
    l.score(3, &[6600, 6600, 7300, 7200]).await;
    let rounds = l.s.rounds(&uri).await;
    assert_eq!(l.winners(&rounds[1]), ["0 by seed", "2 by total"]);
    assert_eq!(l.pairings(&rounds[2]), pairs(&[(2, 0)]));
    assert_eq!(l.pairings(&rounds[3]), pairs(&[(0, 2)]));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_bye_goes_through_without_a_result(pool: PgPool) {
    let l = league(pool, 3).await;
    let uri = l.s.compete(l.cup(2, &Value::Null, &[2, 3, 4, 5])).await;
    let bye = json!({"slot": 1, "home_team_id": l.teams[0].id});
    l.score(2, &[6000, 6000, 6600]).await;
    l.score(3, &[6000, 6000, 6600]).await;
    let rounds = l.s.rounds(&uri).await;
    for leg in &rounds[..2] {
        assert_eq!(leg["matches"][0], bye);
        assert_eq!(leg.get("resting_team_ids"), None);
    }
    assert_eq!(l.pairings(&rounds[1]), [(0, None), (1, Some(2))]);
    assert_eq!(l.pairings(&rounds[2]), pairs(&[(2, 0)]));
}

/// The quarter-finals come after the final, whose matchdays had other rules.
#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_late_matchday_gives_every_scored_stage_its_teams_and_results(pool: PgPool) {
    let l = league(pool, 8).await;
    let mut rules = classic();
    rules["team_score"] = json!(HOME_BONUS);
    rules["match_result"] = json!(FIVE_AT_HOME);
    l.s.publish_rules(3, rules).await;
    let uri = l.s.compete(l.cup(1, &Value::Null, &[2, 3, 4])).await;
    l.s.starts_in(2, 24 * 60).await;
    let level = [6600; 8];
    l.score(3, &level).await;
    l.score(4, &level).await;
    assert_eq!(l.bracket(&uri).await[1..], [vec![], vec![]]);

    // The worse seeds win, and then the best of them at home.
    l.score(2, &[6000, 6000, 6000, 6000, 7200, 7200, 7200, 7200])
        .await;
    let rounds = l.s.rounds(&uri).await;
    assert_eq!(
        l.pairings(&rounds[0]),
        pairs(&[(0, 7), (3, 4), (1, 6), (2, 5)])
    );
    assert_eq!(l.pairings(&rounds[1]), pairs(&[(4, 7), (5, 6)]));
    assert_eq!(l.pairings(&rounds[2]), pairs(&[(4, 5)]));
    assert_eq!(l.winners(&rounds[2]), ["4 by goals"]);
    assert_eq!(
        rounds[1]["matches"][1]["result"],
        json!({
            "run_version": 1,
            "home_total": 6800,
            "away_total": 6600,
            "home_goals": 5,
            "away_goals": 0,
        })
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_next_stage_the_rules_cannot_score_fails_the_matchday(pool: PgPool) {
    let l = league(pool, 4).await;
    let mut rules = classic();
    rules["match_result"] = json!(FIVE_AT_HOME);
    l.s.publish_rules(3, rules).await;
    let uri = l.s.compete(l.cup(1, &Value::Null, &[2, 3])).await;
    l.s.starts_in(2, 24 * 60).await;
    l.score(3, &[6700, 6600, 6600, 6600]).await;
    l.s.starts_in(2, -1).await;
    l.publish(2, &[6600; 4]).await;
    l.s.settle().await;
    let failed = l.s.results(&l.s.owner, 2).await;
    let reason = failed["reason"].as_str().expect("reason");
    let of_the_final = format!("cup Coppa: match {} against", l.teams[0].id);
    assert!(
        reason.starts_with(&of_the_final) && reason.contains("zero"),
        "{reason}"
    );
    let rounds = l.s.rounds(&uri).await;
    assert_eq!(
        rounds[0]["matches"][0].get("result"),
        None,
        "no run is kept"
    );
    assert_eq!(rounds[1]["matches"], json!([]));

    l.publish(2, &[6600, 6600, 6600, 7200]).await;
    l.s.settle().await;
    assert_eq!(l.bracket(&uri).await[1], pairs(&[(1, 3)]));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_correction_changes_the_next_stage_until_it_has_a_result(pool: PgPool) {
    let l = league(pool, 4).await;
    let uri = l.s.compete(l.cup(1, &Value::Null, &[2, 3])).await;
    l.score(2, &[7200, 7200, 6600, 6600]).await;
    assert_eq!(l.bracket(&uri).await[1], pairs(&[(0, 1)]));
    l.correct(2, &[6600, 7200, 6600, 7200]).await;
    assert_eq!(l.bracket(&uri).await[1], pairs(&[(1, 3)]));

    l.score(3, &[6600, 6600, 6600, 7200]).await;
    l.correct(2, &[7200, 7200, 6600, 6600]).await;
    let rounds = l.s.rounds(&uri).await;
    assert_eq!(l.winners(&rounds[0]), ["0 by goals", "1 by goals"]);
    assert_eq!(l.pairings(&rounds[1]), pairs(&[(1, 3)]), "it was played");
    assert_eq!(l.winners(&rounds[1]), ["3 by goals"]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_correction_in_the_groups_after_the_knockout_began_moves_nobody(pool: PgPool) {
    let l = league(pool, 6).await;
    let groups = json!({"count": 2, "legs": 1, "qualifiers": 2});
    let uri = l.s.compete(l.cup(1, &groups, &[2, 3, 4, 5, 6])).await;
    let strong = [7800, 7800, 7200, 7200, 6000, 6000];
    for matchday in 2..=4 {
        l.score(matchday, &strong).await;
    }
    // The groups are 0, 3, 4 and 1, 2, 5.
    assert_eq!(l.bracket(&uri).await[3], pairs(&[(0, 2), (1, 3)]));
    let upset = [6000, 7800, 7200, 7200, 6600, 6000];
    for matchday in 2..=4 {
        l.correct(matchday, &upset).await;
    }
    let played = pairs(&[(3, 2), (1, 4)]);
    assert_eq!(l.bracket(&uri).await[3], played, "3 won the group");

    l.score(5, &[6000, 7800, 6000, 7200, 6000, 6000]).await;
    assert_eq!(l.bracket(&uri).await[4], pairs(&[(3, 1)]));
    // Now 0 is first in its group and 3 is out.
    for matchday in 2..=4 {
        l.correct(matchday, &[7800, 7800, 7200, 6000, 6600, 6000])
            .await;
    }
    assert_eq!(l.bracket(&uri).await[3..], [played, pairs(&[(3, 1)])]);
    // 4 beats 1 after all, and still has the seed it was drawn with.
    l.correct(5, &[6000, 6000, 6000, 7200, 6600, 6000]).await;
    assert_eq!(l.bracket(&uri).await[4], pairs(&[(3, 4)]));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_repeated_request_writes_the_stage_that_is_missing_once(pool: PgPool) {
    let l = league(pool, 4).await;
    let uri = l.s.compete(l.cup(1, &Value::Null, &[2, 3])).await;
    let set_id = l.score(2, &[7200, 7200, 6600, 6600]).await;
    let run = l.s.requested(&l.s.owner, 2, &set_id).await;
    let bracket = l.bracket(&uri).await;
    assert_eq!(l.competition_changes().await, 0);

    // As an instance that does not know cups leaves it.
    sqlx::query("DELETE FROM league_competition_matches WHERE round = 2")
        .execute(&l.s.pool)
        .await
        .expect("delete");
    for _ in 0..2 {
        assert_eq!(l.s.requested(&l.s.owner, 2, &set_id).await, run);
        assert_eq!(l.bracket(&uri).await, bracket);
        assert_eq!(l.competition_changes().await, 1);
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_cup_the_teams_cannot_play_is_refused(pool: PgPool) {
    let l = league(pool, 5).await;
    let none = &Value::Null;
    let without = |mut competition: Value, field: &str| {
        competition.as_object_mut().expect("object").remove(field);
        competition
    };
    let with = |mut competition: Value, field: &str, value: Value| {
        competition[field] = value;
        competition
    };
    let formula_one = |points: Value| {
        json!({
            "name": "Formula 1",
            "format": {"kind": "formula_one", "points": points},
            "matchdays": [2],
        })
    };
    let bad_points = "a Formula 1 has 1 to 50 points, from 0 to 1000, never increasing";
    let only_rounds = "only a championship takes rounds: send matchdays";
    let groups = |qualifiers| json!({"count": 2, "legs": 1, "qualifiers": qualifiers});
    for (competition, detail) in [
        (
            l.cup(1, none, &[2, 3]),
            "this cup has 3 rounds, so it takes 3 matchdays, not 2",
        ),
        (
            l.cup(2, none, &[2, 3, 4, 5, 6, 7, 8]),
            "this cup has 6 rounds, so it takes 6 matchdays, not 7",
        ),
        (
            l.cup(1, &groups(1), &[2, 3, 4]),
            "this cup has 4 rounds, so it takes 4 matchdays, not 3",
        ),
        (
            l.cup(1, none, &[2, 4, 3]),
            "a cup's matchdays increase, and 3 comes after 4",
        ),
        (
            l.cup(1, none, &[2, 2, 3]),
            "a cup's matchdays increase, and 2 comes after 2",
        ),
        (
            without(l.cup(1, none, &[2, 3, 4]), "team_ids"),
            "send team_ids in seed order, or ask for a draw",
        ),
        (without(l.cup(1, none, &[2]), "matchdays"), only_rounds),
        (
            with(l.cup(1, none, &[2, 3, 4]), "rounds", json!([])),
            only_rounds,
        ),
        (
            with(formula_one(json!([3])), "draw", json!(true)),
            "only a cup has seeds to draw",
        ),
        (formula_one(json!([])), bad_points),
        (formula_one(json!([1, 2])), bad_points),
        (formula_one(json!([1001])), bad_points),
    ] {
        let uri = l.s.competitions();
        let refused =
            l.s.denied(Method::POST, &uri, &l.s.owner, Some(competition), INVALID)
                .await;
        assert_eq!(refused, detail);
    }
    for infeasible in [l.cup(3, none, &[2, 3, 4]), l.cup(1, &groups(3), &[2, 3])] {
        let uri = l.s.competitions();
        l.s.denied(Method::POST, &uri, &l.s.owner, Some(infeasible), INVALID)
            .await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_cup_can_draw_its_seeds(pool: PgPool) {
    let l = league(pool, 5).await;
    let mut draws = Vec::new();
    for n in 0..8 {
        let mut cup = l.cup(1, &Value::Null, &[2, 3, 4]);
        cup["name"] = json!(format!("Coppa {n}"));
        cup["draw"] = json!(true);
        cup.as_object_mut().expect("object").remove("team_ids");
        let uri = l.s.compete(cup).await;
        let cup = l.s.get(&l.s.owner, &uri).await;
        let seeds: Vec<Uuid> = serde_json::from_value(cup["team_ids"].clone()).expect("ids");
        let first = &l.s.rounds(&uri).await[0]["matches"][0];
        assert_eq!(
            first["home_team_id"],
            json!(seeds[0]),
            "a bye for the first"
        );
        let mut entered = seeds.clone();
        entered.sort_unstable();
        let mut everyone = l.seeds(5);
        everyone.sort_unstable();
        assert_eq!(entered, everyone);
        draws.push(seeds);
    }
    assert!(draws.iter().any(|draw| *draw != draws[0]));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_cup_round_moves_within_the_order_and_keeps_its_teams(pool: PgPool) {
    let l = league(pool, 4).await;
    let uri = l.s.compete(l.cup(1, &Value::Null, &[3, 5])).await;
    let put = async |round: i16, body: Value| {
        let uri = format!("{uri}/rounds/{round}");
        l.s.call(Method::PUT, &uri, &l.s.owner, Some(body)).await
    };
    let refusal = async |round: i16, body: Value| {
        let response = put(round, body).await;
        assert_eq!(response.status(), INVALID);
        json(response).await["detail"].clone()
    };
    let bracket = l.bracket(&uri).await;
    let moved = put(1, json!({"matchday": 4})).await;
    assert_eq!(moved.status(), StatusCode::OK);
    assert_eq!(json(moved).await, l.s.rounds(&uri).await[0]);
    assert_eq!(l.bracket(&uri).await, bracket);
    for matchday in [6, 7] {
        assert_eq!(
            refusal(1, json!({"matchday": matchday})).await,
            format!("a cup's matchdays increase, and 5 comes after {matchday}")
        );
    }
    assert_eq!(
        refusal(2, json!({"matchday": 3})).await,
        "a cup's matchdays increase, and 3 comes after 4"
    );
    assert_eq!(
        refusal(1, json!({"matchday": 3, "matches": []})).await,
        "only a championship's matches can be changed"
    );
    assert_eq!(l.s.rounds(&uri).await[0]["matchday"], 4);

    let championship = json!({
        "name": "Campionato", "format": {"kind": "championship"}, "matchdays": [3],
    });
    let championship = l.s.compete(championship).await;
    let body = Some(json!({"matchday": 4}));
    let first = format!("{championship}/rounds/1");
    assert_eq!(
        l.s.denied(Method::PUT, &first, &l.s.owner, body, INVALID)
            .await,
        "send the matches of the round"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_formula_one_places_the_totals_of_the_newest_run(pool: PgPool) {
    let l = league(pool, 5).await;
    sqlx::query("DELETE FROM lineups WHERE team_id = $1")
        .bind(l.teams[4].id)
        .execute(&l.s.pool)
        .await
        .expect("lineups");
    let uri =
        l.s.compete(json!({
            "name": "Formula 1",
            "format": {"kind": "formula_one", "points": [10, 6, 3]},
            "team_ids": l.seeds(5),
            "matchdays": [4, 2],
        }))
        .await;
    let row = |rank: usize, team: usize, points: i64, total: i64| json!({"rank": rank, "team_id": l.teams[team].id, "points": points, "total": total});
    assert_eq!(
        l.s.rounds(&uri).await[0],
        json!({"round": 1, "matchday": 4, "matches": [], "placings": []})
    );
    let started: Vec<_> = (0..5).map(|team| row(1, team, 0, 0)).collect();
    assert_eq!(l.s.table(&uri).await, json!({"teams": started}));
    let first = format!("{uri}/rounds/1");
    l.s.done(Method::PUT, &first, &l.s.owner, json!({"matchday": 3}))
        .await;

    l.score(2, &[6600, 7000, 6600, 6500, 6000]).await;
    let placings = json!([
        row(1, 1, 10, 7000),
        row(2, 0, 6, 6600),
        row(2, 2, 6, 6600),
        row(4, 3, 0, 6500),
        row(5, 4, 0, 0),
    ]);
    assert_eq!(l.s.rounds(&uri).await[1]["placings"], placings);
    assert_eq!(l.s.table(&uri).await, json!({"teams": placings}));

    l.score(3, &[6600, 6000, 6700, 7000, 6000]).await;
    let correction = [6600, 6000, 6600, 6500, 6000];
    l.correct(2, &correction).await;
    assert_eq!(
        l.s.rounds(&uri).await[1]["placings"],
        json!([
            row(1, 0, 10, 6600),
            row(1, 2, 10, 6600),
            row(3, 3, 3, 6500),
            row(4, 1, 0, 6000),
            row(5, 4, 0, 0),
        ])
    );
    assert_eq!(
        l.s.table(&uri).await["teams"],
        json!([
            row(1, 2, 16, 13300),
            row(2, 3, 13, 13500),
            row(3, 0, 13, 13200),
            row(4, 1, 0, 12000),
            row(5, 4, 0, 0),
        ])
    );

    let cookie = l.s.app.signed_in("luigi@example.it").await;
    let export = json(l.s.app.get("/account/export", Some(&cookie)).await).await;
    let placing = |round: i16, matchday: i16, version: i32, rank: i64, points: i32, total: i64| {
        json!({
            "team_id": l.teams[1].id,
            "competition_id": uri.rsplit('/').next(),
            "competition_name": "Formula 1",
            "round": round,
            "matchday": matchday,
            "run_version": version,
            "rank": rank,
            "points": points,
            "total": total,
        })
    };
    assert_eq!(
        export["formula_one_placings"],
        json!([
            placing(1, 3, 1, 4, 0, 6000),
            placing(2, 2, 1, 1, 10, 7000),
            placing(2, 2, 2, 4, 0, 6000),
        ])
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn one_lineup_counts_in_a_championship_a_cup_and_a_formula_one(pool: PgPool) {
    let l = league(pool, 2).await;
    let mut rules = classic();
    rules["team_score"] = json!(HOME_BONUS);
    l.s.publish_rules(2, rules).await;
    let championship =
        l.s.compete(json!({
            "name": "Campionato",
            "format": {"kind": "championship"},
            "rounds": [{"matchday": 2, "matches": [
                {"home_team_id": l.teams[1].id, "away_team_id": l.teams[0].id},
            ]}],
        }))
        .await;
    let cup = l.s.compete(l.cup(1, &Value::Null, &[2])).await;
    let formula_one =
        l.s.compete(json!({
            "name": "Formula 1",
            "format": {"kind": "formula_one", "points": [2, 1]},
            "matchdays": [2],
        }))
        .await;
    l.score(2, &[7050, 6600]).await;
    let totals = async |uri: &str| {
        let result = l.s.rounds(uri).await[0]["matches"][0]["result"].clone();
        (result["home_total"].clone(), result["away_total"].clone())
    };
    assert_eq!(totals(&championship).await, (json!(6800), json!(7050)));
    assert_eq!(totals(&cup).await, (json!(7250), json!(6600)));
    let table = l.s.table(&formula_one).await;
    assert_eq!(
        (&table["teams"][0]["total"], &table["teams"][1]["total"]),
        (&json!(7050), &json!(6600))
    );
}
