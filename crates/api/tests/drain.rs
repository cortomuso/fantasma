//! How fast one instance scores every league that follows a publisher, and what readers wait
//! meanwhile. Fills a database first, so it runs only when asked: `just drain`.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{App, access_token, config, text};
use fantasma_api::{Limits, router, start_scoring};
use http_body_util::BodyExt;
use serde_json::json;
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tokio::sync::watch;
use tokio::time::Instant;
use tower::ServiceExt;
use uuid::Uuid;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// What `fantasma serve` opens.
const CONNECTIONS: u32 = 20;

/// 100k leagues within 15 minutes.
const TARGET: f64 = 100_000.0 / (15.0 * 60.0);

/// One every two milliseconds, whether or not earlier ones have been answered.
const BETWEEN_READS: Duration = Duration::from_millis(2);
/// Each has request budgets of its own, which one reader through one of them would use up.
const ROUTERS: usize = 20;

fn setting(name: &str, default: i32) -> i32 {
    std::env::var(name).map_or(default, |value| value.parse().expect("a number"))
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
#[ignore = "takes minutes; `just drain` runs it in release mode"]
async fn every_league_is_scored_in_time_and_readers_do_not_wait(
    _: PgPoolOptions,
    database: PgConnectOptions,
) {
    let leagues = setting("DRAIN_LEAGUES", 1000);
    let scored = i16::try_from(setting("DRAIN_SCORED", 19)).expect("a matchday");
    let competitions = setting("DRAIN_COMPETITIONS", 1);
    let workers = usize::try_from(setting("DRAIN_WORKERS", 4)).expect("workers");
    // As the server runs, where a test has one thread.
    let instance = std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                let pool = PgPoolOptions::new()
                    .max_connections(CONNECTIONS)
                    .connect_with(database)
                    .await
                    .expect("pool");
                drain(&pool, leagues, competitions, scored, workers).await;
                pool.close().await;
            });
    });
    instance.join().expect("drain");
}

async fn fill(pool: &PgPool, leagues: i32, competitions: i32, scored: i16) {
    let rules = serde_json::to_string(&fantasma_domain::classic()).expect("rules");
    let mut connection = pool.acquire().await.expect("connection");
    sqlx::query(
        "SELECT set_config('drain.leagues', $1, false), set_config('drain.scored', $2, false),
                set_config('drain.rules', $3, false),
                set_config('drain.competitions', $4, false)",
    )
    .bind(leagues.to_string())
    .bind(scored.to_string())
    .bind(rules)
    .bind(competitions.to_string())
    .execute(&mut *connection)
    .await
    .expect("settings");
    sqlx::raw_sql(include_str!("drain.sql"))
        .execute(&mut *connection)
        .await
        .expect("leagues");
    sqlx::raw_sql("VACUUM ANALYZE")
        .execute(&mut *connection)
        .await
        .expect("vacuum");
}

/// Reads of the standings and of the newest results, of one league after another.
struct Readers {
    routers: Vec<Router>,
    token: String,
    /// The path of every league season.
    seasons: Vec<String>,
    matchday: i16,
    next: usize,
}

impl Readers {
    /// Reads until `done`, and prints how long the reads took, from when each was due.
    async fn read_until(&mut self, name: &str, done: impl AsyncFn() -> bool) {
        let took = Arc::new(Mutex::new(Vec::new()));
        let mut reads = tokio::time::interval(BETWEEN_READS);
        let mut checks = tokio::time::interval(Duration::from_millis(500));
        loop {
            tokio::select! {
                due = reads.tick() => {
                    let (router, request) = self.next();
                    let took = took.clone();
                    tokio::spawn(async move {
                        let response = router.oneshot(request).await.expect("response");
                        let status = response.status();
                        response.into_body().collect().await.expect("body");
                        took.lock().expect("reads").push((due.elapsed(), status));
                    });
                }
                _ = checks.tick() => if done().await { break },
            }
        }
        let mut took = std::mem::take(&mut *took.lock().expect("reads"));
        took.sort_unstable();
        let failed = took.iter().filter(|(_, status)| *status != StatusCode::OK);
        let at = |per_mille: usize| took[(took.len() - 1) * per_mille / 1000].0;
        println!(
            "{name}: {} reads, {} failed, p50 {:.1?}, p99 {:.1?}, p99.9 {:.1?}, slowest {:.1?}",
            took.len(),
            failed.clone().count(),
            at(500),
            at(990),
            at(999),
            at(1000),
        );
        assert_eq!(failed.count(), 0);
    }

    fn next(&mut self) -> (Router, Request<Body>) {
        let n = self.next;
        self.next += 1;
        let season = &self.seasons[n / 2 % self.seasons.len()];
        let uri = if n.is_multiple_of(2) {
            format!("{season}/standings")
        } else {
            format!("{season}/matchdays/{}/results", self.matchday)
        };
        let request = Request::get(uri)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .body(Body::empty())
            .expect("request");
        (self.routers[n % self.routers.len()].clone(), request)
    }
}

/// Publishes the matchday's fantavoti for 600 players; returns how long that took.
async fn publish(app: &App, pool: &PgPool, token: &str, matchday: i16) -> Duration {
    let (publisher_id, season_id): (Uuid, Uuid) =
        sqlx::query_as("SELECT publishers.id, seasons.id FROM publishers, seasons")
            .fetch_one(pool)
            .await
            .expect("publisher");
    let played: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM players WHERE name LIKE 'Player %' ORDER BY id")
            .fetch_all(pool)
            .await
            .expect("players");
    assert_eq!(played.len(), 600);
    let fantavoti: Vec<_> = played
        .iter()
        .zip((400..1200).step_by(50).cycle())
        .map(|(player_id, points)| json!({"player_id": player_id, "fantavoto": points}))
        .collect();
    let set = json!({
        "formula": fantasma_domain::classic().fantavoto,
        "final": true,
        "fantavoti": fantavoti,
    });
    let request = Request::put(format!(
        "/v1/publishers/{publisher_id}/seasons/{season_id}/matchdays/{matchday}/fantavoti"
    ))
    .header(header::AUTHORIZATION, format!("Bearer {token}"))
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(set.to_string()))
    .expect("request");
    let started = Instant::now();
    let response = app.send(request).await;
    let took = started.elapsed();
    let status = response.status();
    assert!(status.is_success(), "{status}: {}", text(response).await);
    took
}

async fn drain(pool: &PgPool, leagues: i32, competitions: i32, scored: i16, workers: usize) {
    let started = Instant::now();
    fill(pool, leagues, competitions, scored).await;
    println!("filled in {:.0?}", started.elapsed());
    let matchday = scored + 1;
    let app = App::new(pool.clone()).await;
    let client = app.public_client().await;
    let token = access_token(
        &app,
        &client,
        "mario@example.it",
        "leagues:read fantavoti:write",
    )
    .await;
    let routers = (0..ROUTERS).map(|_| {
        router(
            app.db.clone(),
            Arc::new(app.outbox.clone()),
            app.keys.clone(),
            Limits::default(),
            &config(Duration::from_secs(10)),
        )
    });
    let mut readers = Readers {
        routers: routers.collect(),
        token: token.clone(),
        seasons: sqlx::query_scalar(
            "SELECT format('/v1/leagues/%s/seasons/%s', league_id, id) FROM league_seasons
             ORDER BY hashtextextended(id::text, 0)",
        )
        .fetch_all(pool)
        .await
        .expect("seasons"),
        matchday,
        next: 0,
    };
    let (stop, stopping) = watch::channel(false);
    let workers = start_scoring(&app.db, workers, &stopping);
    for name in ["warming up", "before"] {
        let started = Instant::now();
        readers
            .read_until(name, async || started.elapsed() > Duration::from_secs(10))
            .await;
    }

    let published = time::OffsetDateTime::now_utc();
    let took = publish(&app, pool, &token, matchday).await;
    println!("published in {took:.1?}");
    readers
        .read_until("while scoring", async || {
            sqlx::query_scalar(
                "SELECT NOT EXISTS (SELECT FROM sets_to_queue)
                        AND NOT EXISTS (SELECT FROM scoring_queue)",
            )
            .fetch_one(pool)
            .await
            .expect("queue")
        })
        .await;
    stop.send(true).expect("workers");
    workers.join_all().await;

    let by_tenth: Vec<(f64, i64)> = sqlx::query_as(
        "SELECT extract(epoch FROM max(scored_at) - $2)::float8, count(*)
         FROM (SELECT scored_at, ntile(10) OVER (ORDER BY scored_at) AS tenth
               FROM scoring_runs WHERE matchday = $1)
         GROUP BY tenth ORDER BY tenth",
    )
    .bind(matchday)
    .bind(published)
    .fetch_all(pool)
    .await
    .expect("runs");
    let mut since = 0.0;
    for (until, runs) in &by_tenth {
        #[expect(clippy::cast_precision_loss)]
        let rate = *runs as f64 / (until - since);
        println!("{runs} leagues by {until:.1} s, {rate:.0} a second");
        since = *until;
    }
    let rate = f64::from(leagues) / since;
    println!(
        "{leagues} leagues in {since:.1} s, {rate:.0} a second; 100k in {:.0} s",
        100_000.0 / rate
    );
    check(pool, leagues, matchday).await;
    check_matches(pool, leagues * competitions, matchday).await;
    check_cups(pool, leagues * competitions).await;
    assert!(rate > TARGET, "{rate:.0} a second");
}

/// Every league has one run, with every team's lineup, and standings that add it.
async fn check(pool: &PgPool, leagues: i32, matchday: i16) {
    let leagues = i64::from(leagues);
    let runs: (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(DISTINCT league_season_id) FROM scoring_runs WHERE matchday = $1",
    )
    .bind(matchday)
    .fetch_one(pool)
    .await
    .expect("runs");
    assert_eq!(runs, (leagues, leagues));
    let scores: (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE cardinality(array_remove(fielded, NULL)) BETWEEN 9 AND 11
                                       AND total > 9 * 400),
                count(*) FILTER (WHERE lineup_matchday = matchday - 1)
         FROM team_scores WHERE matchday = $1",
    )
    .bind(matchday)
    .fetch_one(pool)
    .await
    .expect("scores");
    assert_eq!(scores, (10 * leagues, leagues));
    let standings: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM standings WHERE matchdays = $1),
                (SELECT count(*)
                 FROM (SELECT team_id, total, matchdays FROM standings
                       EXCEPT
                       SELECT team_id, sum(total)::bigint, count(*)::smallint FROM team_scores
                       GROUP BY team_id))",
    )
    .bind(matchday)
    .fetch_one(pool)
    .await
    .expect("standings");
    assert_eq!(standings, (10 * leagues, 0));
}

/// Every championship has five results on the matchday and every cup four, with a goal at 66 points
/// and one for each six more.
async fn check_matches(pool: &PgPool, competitions: i32, matchday: i16) {
    sqlx::raw_sql("ANALYZE team_scores, league_competition_results")
        .execute(pool)
        .await
        .expect("analyze");
    let results: (i64, i64) = sqlx::query_as(
        "SELECT count(*),
                count(*) FILTER (
                    WHERE home_goals = greatest(0, (host.home_total - 6000) / 600)
                      AND away_goals = greatest(0, (guest.total - 6000) / 600)
                      AND home_points = CASE sign(home_goals - away_goals)
                                        WHEN 1 THEN 3 WHEN 0 THEN 1 ELSE 0 END
                      AND away_points = CASE sign(away_goals - home_goals)
                                        WHEN 1 THEN 3 WHEN 0 THEN 1 ELSE 0 END)
         FROM league_competition_results
              JOIN league_competition_matches USING (competition_id, round, slot)
              JOIN league_competition_rounds rounds USING (competition_id, round)
              JOIN team_scores host
                  ON host.team_id = home_team_id AND host.matchday = rounds.matchday
                 AND host.version = run_version
              JOIN team_scores guest
                  ON guest.team_id = away_team_id AND guest.matchday = rounds.matchday
                 AND guest.version = run_version
         WHERE rounds.matchday = $1",
    )
    .bind(matchday)
    .fetch_one(pool)
    .await
    .expect("results");
    let expected = (5 + 4) * i64::from(competitions);
    assert_eq!(results, (expected, expected));
}

/// Every cup has the four ties after its groups, between eight teams of which none has fewer points
/// than a team of its group that is out.
async fn check_cups(pool: &PgPool, cups: i32) {
    let through: (i64, i64) = sqlx::query_as(
        "WITH points AS (
             SELECT competition_id, team_id, sum(points) AS points
             FROM league_competition_results
                  JOIN league_competition_matches USING (competition_id, round, slot)
                  JOIN league_competitions ON league_competitions.id = competition_id,
                  LATERAL (VALUES (home_team_id, home_points), (away_team_id, away_points))
                      AS side (team_id, points)
             WHERE format ->> 'kind' = 'cup'
             GROUP BY competition_id, team_id
         ), ranked AS (
             SELECT competition_id, team_id, points, position IN (1, 4, 5, 8, 9) AS first_group,
                    EXISTS (SELECT FROM league_competition_matches AS ties
                            WHERE ties.competition_id = points.competition_id AND round = 6
                              AND team_id IN (home_team_id, away_team_id)) AS goes_through
             FROM points JOIN league_competition_teams USING (competition_id, team_id)
         ), groups AS (
             SELECT competition_id,
                    count(*) FILTER (WHERE goes_through) = 4
                    AND min(points) FILTER (WHERE goes_through)
                        >= max(points) FILTER (WHERE NOT goes_through) AS right_ones
             FROM ranked GROUP BY competition_id, first_group
         )
         SELECT (SELECT count(*) FROM groups WHERE right_ones),
                (SELECT count(*) FROM league_competition_matches
                 WHERE round = 6 AND competition_id IN (SELECT competition_id FROM groups))",
    )
    .fetch_one(pool)
    .await
    .expect("cups");
    let cups = i64::from(cups);
    assert_eq!(through, (2 * cups, 4 * cups));
}
