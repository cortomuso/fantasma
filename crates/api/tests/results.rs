mod common;
mod league;

use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use common::{access_token, assert_problem};
use fantasma_api::{Limits, start_scoring};
use fantasma_domain::{Fielded, Pick, Role, Rules, TeamScore, score_team};
use fantasma_store::{AddedSeason, Position};
use league::{MISSING, Setup, Team, classic, full_team, setup, sub, within_ten_seconds};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use tokio::sync::watch;
use uuid::Uuid;

/// Sums the eleven, but a fantavoto of 6.13 divides by zero.
const FRAGILE: &str = "players.map(p, p.fantavoto + 0 / (p.fantavoto - 613)).sum()";

/// The teams' totals, by team.
fn totals(results: &Value) -> BTreeMap<String, i64> {
    results["scores"]
        .as_array()
        .expect("scores")
        .iter()
        .map(|score| {
            (
                score["team_id"].as_str().expect("team").to_owned(),
                score["total"].as_i64().expect("total"),
            )
        })
        .collect()
}

fn score_of<'a>(results: &'a Value, team: &Team) -> &'a Value {
    results["scores"]
        .as_array()
        .expect("scores")
        .iter()
        .find(|score| score["team_id"] == team.id.to_string())
        .expect("the team")
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_final_set_gives_the_league_its_results_and_standings(pool: PgPool) {
    let s = setup(pool).await;
    s.submit_both(2).await;
    s.starts_in(2, -1).await;
    assert_eq!(
        s.results(&s.manager, 2).await,
        json!({"status": "not_scored"})
    );
    s.publish(2, 600, &[], false).await;
    s.settle().await;
    assert_eq!(
        s.results(&s.manager, 2).await,
        json!({"status": "not_scored"}),
        "the set is not final"
    );

    let (stop, stopping) = watch::channel(false);
    let workers = start_scoring(&s.app.db, 1, &stopping);
    let [absent, substitute, uncovered] = [3, 10, 19].map(|n| s.luigis.players[n]);
    let set_id = s
        .publish(
            2,
            600,
            &[
                (absent, None),
                (substitute, Some(750)),
                (uncovered, None),
                (s.luigis.players[24], None),
            ],
            true,
        )
        .await;
    within_ten_seconds(async || s.results(&s.manager, 2).await["status"] == "scored").await;
    stop.send(true).expect("workers");
    tokio::time::timeout(Duration::from_secs(1), workers.join_all())
        .await
        .expect("idle workers stop at once");

    let results = s.results(&s.manager, 2).await;
    assert_eq!(results["final_fantavoti_set_id"], set_id);
    assert_eq!(results["outdated"], json!([]));
    assert_eq!(results["next"], Value::Null);
    let run = &results["run"];
    assert_eq!(run["version"], 1);
    assert_eq!(run["fantavoti_set_id"], set_id);
    assert_eq!(run["rules_version"], 1);
    assert_eq!(run["requested_by"], Value::Null, "nobody asked for it");
    assert!(run["deadline"].is_string() && run["scored_at"].is_string());

    assert_eq!(score_of(&results, &s.marios)["total"], 6600);
    let luigis = score_of(&results, &s.luigis);
    assert_eq!(luigis["total"], 9 * 600 + 750);
    let lineup = &luigis["lineup"];
    assert_eq!(lineup["status"], "visible");
    assert_eq!(
        (&lineup["matchday"], &lineup["version"]),
        (&json!(2), &json!(1))
    );
    let places = lineup["places"].as_array().expect("places");
    assert_eq!(places.len(), 11);
    for place in [
        json!({"starter": absent, "counted": substitute, "fantavoto": 750}),
        json!({"starter": uncovered}),
        json!({"starter": s.luigis.players[0], "counted": s.luigis.players[0], "fantavoto": 600}),
    ] {
        assert!(places.contains(&place), "{place} is not in {places:?}");
    }

    let standings = s.standings().await;
    assert_eq!(
        standings,
        json!({"standings": [
            {"team_id": s.marios.id, "total": 6600, "matchdays": 1},
            {"team_id": s.luigis.id, "total": 6150, "matchdays": 1},
        ]})
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_correction_changes_nothing_until_the_owner_or_an_admin_accepts_it(pool: PgPool) {
    let s = setup(pool).await;
    s.submit_both(2).await;
    s.starts_in(2, -1).await;
    let first = s.publish(2, 600, &[], true).await;
    s.settle().await;
    let correction = s.publish(2, 650, &[], true).await;
    s.settle().await;

    let results = s.results(&s.manager, 2).await;
    assert_eq!(results["run"]["fantavoti_set_id"], first);
    assert_eq!(results["outdated"], json!(["fantavoti"]));
    assert_eq!(results["final_fantavoti_set_id"], correction);
    assert_eq!(score_of(&results, &s.marios)["total"], 6600);

    assert_problem(
        s.request(&s.manager, 2, &correction).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(
        s.refused(2, &first).await,
        format!("the final set to accept now is {correction}")
    );
    let accepted = s.requested(&s.admin, 2, &correction).await;
    assert_eq!(accepted["version"], 2);
    assert!(accepted["requested_by"].is_string());
    assert_eq!(
        s.requested(&s.owner, 2, &correction).await,
        accepted,
        "asking again returns the run there is"
    );

    let results = s.results(&s.manager, 2).await;
    assert_eq!(results["run"], accepted);
    assert_eq!(results["outdated"], json!([]));
    assert_eq!(score_of(&results, &s.marios)["total"], 7150);
    assert_eq!(s.standings().await["standings"][0]["total"], 7150);

    s.submit(
        &s.admin,
        &s.luigis,
        2,
        s.luigis.lineup_with([0, 3, 4, 5, 6, 7, 11, 12, 13, 14, 19]),
    )
    .await;
    assert_eq!(
        s.results(&s.owner, 2).await["outdated"],
        json!(["lineups"]),
        "an admin entered one late"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_request_that_cannot_be_met_says_why(pool: PgPool) {
    let s = setup(pool).await;
    s.submit_both(2).await;
    assert_eq!(
        s.refused(1, MISSING).await,
        "the league season has no final set for the matchday to accept"
    );
    s.starts_in(2, -1).await;
    let set_id = s.publish(2, 600, &[], true).await;
    s.starts_in(2, 24).await;
    assert_eq!(s.refused(2, &set_id).await, "the matchday has not started");
    assert_eq!(s.results(&s.owner, 2).await["status"], "queued");

    let client = s.app.public_client().await;
    let read_only = access_token(&s.app, &client, "mario@example.it", "leagues:read").await;
    assert_eq!(
        s.request(&read_only, 2, &set_id).await.status(),
        StatusCode::FORBIDDEN
    );
    for body in [None, Some(json!({})), Some(json!({"fantavoti_set_id": 1}))] {
        assert_problem(
            s.call(Method::POST, &s.runs(2), &s.owner, body).await,
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    for (token, matchday) in [(&s.outsider, "2"), (&s.owner, "99"), (&s.owner, "second")] {
        let uri = format!("{}/matchdays/{matchday}/runs", s.season);
        let body = Some(json!({"fantavoti_set_id": set_id}));
        assert_problem(
            s.call(Method::POST, &uri, token, body).await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_account_can_ask_for_only_so_many_runs_and_checks_at_once(pool: PgPool) {
    let s = setup(pool).await;
    let limits = Limits::default();
    let post = async |uri: &str, token: &str, body: &Value| {
        let request = Request::post(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .expect("request");
        s.app
            .send_within(&limits, Duration::from_secs(5), request)
            .await
    };
    let runs = s.runs(1);
    let run = json!({"fantavoti_set_id": MISSING});
    for _ in 0..10 {
        let refused = post(&runs, &s.owner, &run).await;
        assert_eq!(refused.status(), StatusCode::CONFLICT);
    }
    let rules = format!("{}/rules", s.season);
    let publication = json!({"effective_from_matchday": 2, "rules": classic()});
    for (uri, body) in [(&runs, &run), (&rules, &publication)] {
        let limited = post(uri, &s.owner, body).await;
        assert!(limited.headers().contains_key(header::RETRY_AFTER));
        assert_problem(limited, StatusCode::TOO_MANY_REQUESTS).await;
    }
    assert_eq!(
        post(&runs, &s.outsider, &run).await.status(),
        StatusCode::NOT_FOUND,
        "accounts are separate"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_league_whose_rules_fail_says_why_and_holds_nobody_up(pool: PgPool) {
    let s = setup(pool).await;
    let other = s
        .app
        .db
        .create_league(sub(&s.outsider), "Fantacalcio del castello", "Peach")
        .await
        .expect("league")
        .expect("account");
    let Ok(AddedSeason::Added(broken)) = s
        .app
        .db
        .add_season(
            sub(&s.outsider),
            other.id,
            s.season_id,
            1,
            &classic().to_string(),
        )
        .await
        .expect("season")
    else {
        panic!("season not added");
    };
    full_team(&s.pool, broken.id, other.member_id).await;
    let castle = format!("/v1/leagues/{}/seasons/{}", other.id, broken.id);
    s.follow(&s.outsider, &castle).await;
    let mut unreadable = classic();
    unreadable["team_score"] = json!("nonsense(");
    s.rewrite_rules(broken.id, &unreadable).await;
    let mut fragile = classic();
    fragile["team_score"] = json!(FRAGILE);
    let published = json!({"effective_from_matchday": 3, "rules": fragile});
    s.done(
        Method::POST,
        &format!("{}/rules", s.season),
        &s.owner,
        published,
    )
    .await;
    for matchday in [2, 3] {
        s.submit_both(matchday).await;
        s.starts_in(matchday, -1).await;
    }

    let unlucky = [(s.luigis.players[4], Some(613))];
    s.publish(2, 600, &unlucky, true).await;
    let set_id = s.publish(3, 600, &unlucky, true).await;
    s.settle().await;

    assert_eq!(s.results(&s.manager, 2).await["status"], "scored");
    let failed = s.results(&s.manager, 3).await;
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["final_fantavoti_set_id"], set_id);
    let reason = failed["reason"].as_str().expect("reason");
    assert!(
        reason.starts_with(&format!("team {}: team_score: ", s.luigis.id))
            && reason.contains("zero"),
        "{reason}"
    );
    assert_eq!(
        s.refused(3, &set_id).await,
        format!("the rules cannot score it: {reason}")
    );
    let castles = s
        .get(&s.outsider, &format!("{castle}/matchdays/2/results"))
        .await;
    assert_eq!(castles["status"], "failed");
    let reason = castles["reason"].as_str().expect("reason");
    assert!(reason.starts_with("the rules: team_score: "), "{reason}");

    s.publish(3, 600, &[], true).await;
    s.settle().await;
    assert_eq!(
        s.results(&s.manager, 3).await["status"],
        "scored",
        "another final set tries again"
    );
}

/// What the record of a run says its team scores are, worked out again: by team, the total and
/// who counted for how much in each starter's place.
async fn recomputed(
    s: &Setup,
    matchday: i16,
    version: i32,
) -> BTreeMap<Uuid, (i64, Option<Vec<Value>>)> {
    let (document, players, points, deadline): (String, Vec<Uuid>, Vec<i32>, OffsetDateTime) =
        sqlx::query_as(
            "SELECT league_rules.document::text, sets.players, sets.fantavoti, runs.deadline
             FROM scoring_runs AS runs
                  JOIN league_rules USING (league_season_id)
                  JOIN fantavoti_sets AS sets ON sets.id = runs.set_id
             WHERE runs.league_season_id = $1 AND runs.matchday = $2 AND runs.version = $3
                   AND league_rules.version = runs.rules_version",
        )
        .bind(s.league_season_id)
        .bind(matchday)
        .bind(version)
        .fetch_one(&s.pool)
        .await
        .expect("run");
    let rules = Rules::from_json(document.as_bytes()).expect("rules");
    let fantavoti: BTreeMap<Uuid, i32> = players.into_iter().zip(points).collect();
    let teams: Vec<(Uuid, Vec<Uuid>, Vec<Uuid>)> = sqlx::query_as(
        "SELECT team_scores.team_id, coalesce(starters, '{}'), coalesce(bench, '{}')
         FROM team_scores
              LEFT JOIN lineups ON lineups.team_id = team_scores.team_id
                                AND lineups.matchday = team_scores.lineup_matchday
                                AND lineups.version = team_scores.lineup_version
         WHERE team_scores.league_season_id = $1 AND team_scores.matchday = $2
               AND team_scores.version = $3",
    )
    .bind(s.league_season_id)
    .bind(matchday)
    .bind(version)
    .fetch_all(&s.pool)
    .await
    .expect("scores");
    let mut scores = BTreeMap::new();
    for (team_id, starters, bench) in teams {
        let held: BTreeMap<Uuid, (Position, bool)> = sqlx::query_as(
            "SELECT DISTINCT ON (player_id) player_id, role,
                    acquired_at <= $2 AND (released_at IS NULL OR released_at > $2)
             FROM roster_entries WHERE team_id = $1
             ORDER BY player_id, acquired_at <= $2 DESC, acquired_at DESC",
        )
        .bind(team_id)
        .bind(deadline)
        .fetch_all(&s.pool)
        .await
        .expect("roster")
        .into_iter()
        .map(|(player_id, role, held): (Uuid, Position, bool)| (player_id, (role, held)))
        .collect();
        let picks = |players: Vec<Uuid>| {
            players
                .into_iter()
                .map(|id| Pick {
                    id,
                    role: match held[&id].0 {
                        Position::Goalkeeper => Role::Goalkeeper,
                        Position::Defender => Role::Defender,
                        Position::Midfielder => Role::Midfielder,
                        Position::Forward => Role::Forward,
                    },
                    held: held[&id].1,
                })
                .collect()
        };
        let lineup = (!starters.is_empty()).then(|| Fielded {
            starters: picks(starters),
            bench: picks(bench),
        });
        let score = score_team(&rules, lineup.as_ref(), &fantavoti, false).expect("score");
        let total = score.total();
        let places = match (score, lineup) {
            (TeamScore::Scored { places, .. }, Some(lineup)) => Some(
                places
                    .into_iter()
                    .zip(lineup.starters)
                    .map(|(place, starter)| match place.counted() {
                        Some(counted) => json!({
                            "starter": starter.id,
                            "counted": counted,
                            "fantavoto": fantavoti[&counted],
                        }),
                        None => json!({"starter": starter.id}),
                    })
                    .collect(),
            ),
            _ => None,
        };
        scores.insert(team_id, (total, places));
    }
    scores
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_run_worked_out_again_from_its_record_gives_the_same_result(pool: PgPool) {
    let s = setup(pool).await;
    let bystander = full_team(
        &s.pool,
        s.league_season_id,
        sqlx::query_scalar("SELECT id FROM league_members WHERE display_name = 'Daisy'")
            .fetch_one(&s.pool)
            .await
            .expect("daisy"),
    )
    .await;
    s.submit(&s.owner, &s.marios, 1, s.marios.lineup()).await;
    s.submit(&s.manager, &s.luigis, 2, s.luigis.lineup()).await;
    s.starts_in(2, 0).await;
    let points: Vec<(Uuid, Option<i32>)> = [&s.marios, &s.luigis]
        .iter()
        .flat_map(|team| &team.players)
        .zip((0..).map(|n: i32| (n % 4 != 3).then_some(400 + n * 37 % 700)))
        .map(|(player_id, points)| (*player_id, points))
        .collect();
    s.publish(2, 0, &points, true).await;
    s.settle().await;

    // Everything a run reads changes.
    let trade = json!({
        "teams": [s.marios.id, s.luigis.id],
        "players": [s.marios.players[4], s.luigis.players[5]],
    });
    s.done(
        Method::POST,
        &format!("{}/trades", s.season),
        &s.owner,
        trade,
    )
    .await;
    let mut harsher = classic();
    harsher["team_score"] = json!("players.map(p, p.fantavoto).sum() - 100");
    s.done(
        Method::POST,
        &format!("{}/rules", s.season),
        &s.owner,
        json!({"effective_from_matchday": 3, "rules": harsher}),
    )
    .await;
    s.submit(
        &s.owner,
        &s.marios,
        2,
        s.marios
            .lineup_with([0, 3, 4, 5, 11, 12, 13, 14, 19, 20, 21]),
    )
    .await;
    let correction = s.publish(2, 630, &points[..20], true).await;
    let removed = s
        .call(
            Method::DELETE,
            &format!("{}/members/{}", s.league, s.luigi_member),
            &s.owner,
            None,
        )
        .await;
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    let before = s.results(&s.owner, 2).await;
    assert_eq!(before["outdated"], json!(["fantavoti", "lineups"]));
    assert_eq!(s.requested(&s.owner, 2, &correction).await["version"], 2);

    let mut totals_by_run = Vec::new();
    for version in [1, 2] {
        let run = s.get(&s.owner, &format!("{}/{version}", s.runs(2))).await;
        let again = recomputed(&s, 2, version).await;
        assert_eq!(again.len(), 3);
        for score in run["scores"].as_array().expect("scores") {
            let team_id: Uuid = score["team_id"]
                .as_str()
                .and_then(|id| id.parse().ok())
                .expect("team");
            let (total, places) = &again[&team_id];
            assert_eq!(score["total"], *total);
            assert_eq!(
                score["lineup"]["places"],
                places.clone().map_or(Value::Null, Value::from)
            );
        }
        let carried = &score_of(&run, &s.marios)["lineup"]["matchday"];
        assert_eq!(*carried, version, "matchday 1's lineup, then the late one");
        assert_eq!(
            score_of(&run, &bystander)["lineup"],
            json!({"status": "none"})
        );
        totals_by_run.push(totals(&run));
    }
    assert_ne!(totals_by_run[0], totals_by_run[1]);
    assert_eq!(
        before["scores"],
        s.get(&s.owner, &format!("{}/1", s.runs(2))).await["scores"]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn results_are_for_members_who_let_the_application_read_leagues(pool: PgPool) {
    let s = setup(pool).await;
    s.starts_in(2, -1).await;
    s.publish(2, 600, &[], true).await;
    s.settle().await;
    let client = s.app.public_client().await;
    let no_scope = access_token(&s.app, &client, "mario@example.it", "fantavoti:write").await;
    let paths = ["matchdays/2/results", "matchdays/2/runs/1", "standings"];
    for path in paths {
        let uri = format!("{}/{path}", s.season);
        for token in [&s.owner, &s.manager, &s.admin] {
            s.get(token, &uri).await;
        }
        let response = s.call(Method::GET, &uri, &no_scope, None).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        let anonymous = s.app.get(&uri, None).await;
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED, "{path}");
        let bad_cursor = format!("{uri}?after=x");
        assert_problem(
            s.call(Method::GET, &bad_cursor, &s.owner, None).await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        for (token, uri) in [
            (&s.outsider, uri),
            (&s.owner, format!("{}/seasons/{MISSING}/{path}", s.league)),
            (
                &s.owner,
                format!(
                    "/v1/leagues/{MISSING}/seasons/{}/{path}",
                    s.league_season_id
                ),
            ),
        ] {
            assert_problem(
                s.call(Method::GET, &uri, token, None).await,
                StatusCode::NOT_FOUND,
            )
            .await;
        }
    }
    for path in [
        "matchdays/99/results",
        "matchdays/second/results",
        "matchdays/2/runs/2",
        "matchdays/2/runs/first",
        "matchdays/99/runs/1",
        "matchdays/3/runs/1",
    ] {
        let uri = format!("{}/{path}", s.season);
        assert_problem(
            s.call(Method::GET, &uri, &s.owner, None).await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }

    let removed = s
        .call(
            Method::DELETE,
            &format!("{}/members/{}", s.league, s.luigi_member),
            &s.owner,
            None,
        )
        .await;
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    for path in paths {
        let uri = format!("{}/{path}", s.season);
        assert_problem(
            s.call(Method::GET, &uri, &s.manager, None).await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn what_was_read_is_asked_for_again_by_etag(pool: PgPool) {
    let s = setup(pool).await;
    s.submit_both(2).await;
    s.starts_in(2, -1).await;
    s.publish(2, 600, &[], true).await;
    s.settle().await;
    let read = async |path: &str, etag: Option<&str>| {
        let mut request = Request::get(format!("{}/{path}", s.season))
            .header(header::AUTHORIZATION, format!("Bearer {}", s.owner));
        if let Some(etag) = etag {
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        s.app
            .send(request.body(Body::empty()).expect("request"))
            .await
    };
    let mut etags = BTreeMap::new();
    for (path, cache_control) in [
        ("matchdays/2/results", "private, no-cache"),
        ("matchdays/2/runs/1", "private, max-age=86400"),
        ("standings", "private, no-cache"),
    ] {
        let response = read(path, None).await;
        assert_eq!(response.headers()[header::CACHE_CONTROL], cache_control);
        let etag = response.headers()[header::ETAG]
            .to_str()
            .expect("etag")
            .to_owned();
        assert!(etag.starts_with('"'), "{etag} is not strong");
        assert_eq!(
            read(path, Some(&etag)).await.status(),
            StatusCode::NOT_MODIFIED
        );
        etags.insert(path, etag);
    }

    let correction = s.publish(2, 650, &[], true).await;
    s.requested(&s.owner, 2, &correction).await;
    for (path, status) in [
        ("matchdays/2/results", StatusCode::OK),
        ("matchdays/2/runs/1", StatusCode::NOT_MODIFIED),
        ("standings", StatusCode::OK),
    ] {
        assert_eq!(
            read(path, Some(&etags[path])).await.status(),
            status,
            "{path}"
        );
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_kick_off_put_back_hides_the_lineups_it_was_scored_with(pool: PgPool) {
    let s = setup(pool).await;
    s.submit_both(2).await;
    s.starts_in(2, -1).await;
    s.publish(2, 600, &[], true).await;
    s.settle().await;
    let run = format!("{}/1", s.runs(2));
    assert_eq!(
        score_of(&s.get(&s.manager, &run).await, &s.marios)["lineup"]["status"],
        "visible"
    );

    s.starts_in(2, 24).await;
    for results in [
        s.results(&s.manager, 2).await,
        s.get(&s.manager, &run).await,
    ] {
        let marios = score_of(&results, &s.marios);
        assert_eq!(marios["lineup"], json!({"status": "hidden"}));
        assert_eq!(marios["total"], 6600);
        assert_eq!(score_of(&results, &s.luigis)["lineup"]["status"], "visible");
    }
    let response = s.call(Method::GET, &run, &s.manager, None).await;
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-cache",
        "the lineups show again when it starts"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn long_results_and_standings_come_in_pages(pool: PgPool) {
    let s = setup(pool).await;
    sqlx::query(
        "WITH joined AS (
             INSERT INTO league_members (league_id, account_id, display_name, role)
             SELECT league_seasons.league_id, NULL, 'Member ' || n, 'member'
             FROM league_seasons, generate_series(1, 60) n
             RETURNING id
         )
         INSERT INTO teams (league_season_id, member_id, name)
         SELECT league_seasons.id, joined.id, 'Team' FROM league_seasons, joined",
    )
    .execute(&s.pool)
    .await
    .expect("teams");
    s.submit_both(2).await;
    s.starts_in(2, -1).await;
    s.publish(2, 600, &[], true).await;
    s.settle().await;

    for (path, list) in [
        ("matchdays/2/results", "scores"),
        ("matchdays/2/runs/1", "scores"),
        ("standings", "standings"),
    ] {
        let uri = format!("{}/{path}", s.season);
        let first = s.get(&s.owner, &uri).await;
        let next = first["next"].as_str().expect("next");
        let second = s.get(&s.owner, &format!("{uri}?after={next}")).await;
        assert_eq!(second["next"], Value::Null);
        let teams: Vec<&str> = [&first, &second]
            .iter()
            .flat_map(|page| page[list].as_array().expect("list"))
            .map(|entry| entry["team_id"].as_str().expect("team"))
            .collect();
        assert_eq!(first[list].as_array().map(Vec::len), Some(50), "{path}");
        assert_eq!(teams.len(), 62, "{path}");
        let ranked = if path == "standings" {
            let (scored, level) = teams.split_at(2);
            assert_eq!(scored, [s.marios.id, s.luigis.id].map(|id| id.to_string()));
            level
        } else {
            &teams
        };
        assert!(ranked.is_sorted(), "{path}");
    }
}
