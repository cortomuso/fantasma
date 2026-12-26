use std::collections::BTreeMap;
use std::convert::Infallible;
use std::time::Duration;

use fantasma_store::{
    AddedSeason, Advanced, ChangedRound, CreatedCompetition, CreatedPublisher, CreatedTeam,
    CupToAdvance, Db, Draw, Error, Fantavoti, FantavotiSet, Followed, Joined, LeagueMatchday,
    LeagueSeason, MAX_ATTEMPTS, MAX_TOTAL, MatchResult, MatchdayState, MyLeague, NewCompetition,
    NewRound, Outdated, Pairing, Position, Processed, Published, PublishedFantavoti, Publisher,
    Purchase, QueuedMatchday, Refusal, Requested, Results, Role, RoundChange, Run, Scored,
    ScoringInputs, ScoringRunRecord, Selection, Standing, Submitted, Team, TeamResult,
    TeamScoreRecord, Traded, Unavailable,
};
use sqlx::PgPool;
use tokio::sync::oneshot;
use uuid::Uuid;

/// A well-formed id that names nothing.
const MISSING: Uuid = Uuid::from_u128(0x01a2_76f3_0000_7000_8000_0000_0000_0000);
const FORMULA: &str = "vote + 3 * goals";
const OTHER_FORMULA: &str = "vote";

/// Bowser runs two publishers and is in no league. Mario owns a league whose season follows the
/// first, Peach is an admin and Luigi a plain member. Mario and Luigi have teams, which hold two
/// players each and field the first of them on matchday 1. No matchday has started.
struct Fixture {
    pool: PgPool,
    db: Db,
    bowser: Uuid,
    mario: Uuid,
    luigi: Uuid,
    peach: Uuid,
    luigi_member: Uuid,
    peach_member: Uuid,
    league: MyLeague,
    season: LeagueSeason,
    marios: Team,
    luigis: Team,
    lautaro: Uuid,
    thuram: Uuid,
    pulisic: Uuid,
    leao: Uuid,
    bar: Publisher,
    other: Publisher,
}

async fn account(pool: &PgPool, email: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO accounts (email) VALUES ($1) RETURNING id")
        .bind(email)
        .fetch_one(pool)
        .await
        .expect("account")
}

/// A season with matchdays 1 to 5, none dated, and one club.
async fn season(pool: &PgPool) -> Uuid {
    sqlx::raw_sql(
        "INSERT INTO competitions (name, source, source_id, licence)
         VALUES ('Serie A', 'wikidata', 'Q15804', 'CC0-1.0');
         INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
         SELECT id, '2026-27', '2026-08-23', '2027-05-30', 'wikidata', 'Q1', 'CC0-1.0'
         FROM competitions;
         INSERT INTO matchdays (season_id, number, source, licence)
         SELECT id, n, 'openfootball', 'CC0-1.0' FROM seasons, generate_series(1, 5) n;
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

/// Cups belong to the tests of the API, which knows how they go on.
async fn no_cups(_: CupToAdvance) -> Result<Advanced, Error> {
    Ok(Ok(Vec::new()))
}

fn rules(formula: &str) -> String {
    format!(r#"{{"fantavoto": "{formula}"}}"#)
}

async fn league(db: &Db, owner: Uuid, season_id: Uuid) -> (MyLeague, LeagueSeason) {
    let league = db
        .create_league(owner, "Fantacalcio del bar", "Mario")
        .await
        .expect("league")
        .expect("account");
    let Ok(AddedSeason::Added(season)) = db
        .add_season(owner, league.id, season_id, 1, &rules(FORMULA))
        .await
        .expect("add season")
    else {
        panic!("season not added");
    };
    (league, season)
}

async fn join(db: &Db, by: Uuid, league: &MyLeague, account_id: Uuid, seed: u8) -> Uuid {
    db.create_invite(by, league.id, &[seed; 32], Duration::from_hours(1), None)
        .await
        .expect("invite")
        .expect("allowed");
    match db
        .accept_invite(&[seed; 32], account_id, "Member")
        .await
        .expect("accept")
    {
        Joined::Joined(joined) => joined.member_id,
        other => panic!("not joined: {other:?}"),
    }
}

async fn publisher(db: &Db, account_id: Uuid, name: &str) -> Publisher {
    match db
        .create_publisher(account_id, name)
        .await
        .expect("publisher")
    {
        CreatedPublisher::Created(publisher) => publisher,
        other => panic!("not created: {other:?}"),
    }
}

async fn fixture(pool: PgPool) -> Fixture {
    let db = Db::from_pool(pool.clone());
    let bowser = account(&pool, "bowser@example.it").await;
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let peach = account(&pool, "peach@example.it").await;
    let (league, season) = league(&db, mario, season(&pool).await).await;
    let luigi_member = join(&db, mario, &league, luigi, 1).await;
    let peach_member = join(&db, mario, &league, peach, 2).await;
    db.set_role(mario, league.id, peach_member, Role::Admin)
        .await
        .expect("role")
        .expect("allowed");
    let team = async |account_id, name| match db
        .create_team(account_id, league.id, season.id, None, name)
        .await
        .expect("create team")
    {
        Ok(CreatedTeam::Created(team)) => team,
        other => panic!("not created: {other:?}"),
    };
    let marios = team(mario, "Real Mario").await;
    let luigis = team(luigi, "Luigi United").await;
    let mut f = Fixture {
        bar: publisher(&db, bowser, "Voti del bar").await,
        other: publisher(&db, bowser, "Voti di riserva").await,
        pool,
        db,
        bowser,
        mario,
        luigi,
        peach,
        luigi_member,
        peach_member,
        league,
        season,
        marios,
        luigis,
        lautaro: MISSING,
        thuram: MISSING,
        pulisic: MISSING,
        leao: MISSING,
    };
    f.lautaro = f.player("Lautaro", &f.marios).await;
    f.thuram = f.player("Thuram", &f.marios).await;
    f.pulisic = f.player("Pulisic", &f.luigis).await;
    f.leao = f.player("Leao", &f.luigis).await;
    f.submit(f.mario, &f.marios, 1, f.lautaro).await;
    f.submit(f.luigi, &f.luigis, 1, f.pulisic).await;
    f.follow(&f.bar).await;
    f
}

impl Fixture {
    /// A forward in Inter's squad, bought by `team`.
    async fn player(&self, name: &str, team: &Team) -> Uuid {
        let player_id: Uuid = sqlx::query_scalar(
            "WITH player AS (
                 INSERT INTO players (name, source, source_id, licence)
                 VALUES ($1, 'wikidata', $1, 'CC0-1.0') RETURNING id
             )
             INSERT INTO squad_members (season_id, club_id, player_id, role, joined_on,
                                        revision_id, source, licence)
             SELECT $2, clubs.id, player.id, 'forward', '2026-07-01', 1, 'wikidata', 'CC0-1.0'
             FROM player, clubs
             RETURNING player_id",
        )
        .bind(name)
        .bind(self.season.season_id)
        .fetch_one(&self.pool)
        .await
        .expect("player");
        self.buy(team, player_id).await;
        player_id
    }

    async fn buy(&self, team: &Team, player_id: Uuid) {
        self.db
            .buy_player(
                self.mario,
                self.league.id,
                self.season.id,
                team.id,
                Purchase {
                    player_id,
                    price: 1,
                },
                |_, _, _| Ok::<_, Infallible>(()),
            )
            .await
            .expect("buy")
            .expect("allowed");
    }

    /// Mario trades Lautaro for Pulisic.
    async fn trade(&self) {
        let traded = self
            .db
            .trade(
                self.mario,
                self.league.id,
                self.season.id,
                [self.marios.id, self.luigis.id],
                &[self.lautaro, self.pulisic],
                |_, _, _| Ok::<_, Infallible>(()),
            )
            .await
            .expect("trade");
        assert!(matches!(traded, Ok(Traded::Traded(_))), "{traded:?}");
    }

    async fn submit(&self, by: Uuid, team: &Team, matchday: i16, starter: Uuid) {
        let submitted = self
            .db
            .submit_lineup(
                by,
                self.league.id,
                self.season.id,
                team.id,
                Selection {
                    matchday,
                    starters: vec![starter],
                    bench: Vec::new(),
                },
                |_, _| Ok::<_, Infallible>(()),
            )
            .await
            .expect("submit");
        assert!(
            matches!(submitted, Ok(Submitted::Submitted(_))),
            "{submitted:?}"
        );
    }

    async fn publish_rules(&self, from: i16, formula: &str) {
        let published = self
            .db
            .publish_rules(
                self.mario,
                self.league.id,
                self.season.id,
                from,
                1,
                &rules(formula),
            )
            .await
            .expect("publish rules");
        assert!(
            matches!(published, Ok(Published::Published(_))),
            "{published:?}"
        );
    }

    /// Sets when `matchday` starts, from now.
    async fn starts_in(&self, matchday: i16, seconds: i32) {
        sqlx::query(
            "UPDATE matchdays SET starts_at = clock_timestamp() + make_interval(secs => $2)
             WHERE number = $1",
        )
        .bind(matchday)
        .bind(f64::from(seconds))
        .execute(&self.pool)
        .await
        .expect("start");
    }

    async fn follow(&self, publisher: &Publisher) {
        let followed = self
            .db
            .follow_publisher(self.mario, self.league.id, self.season.id, publisher.id)
            .await
            .expect("follow");
        assert!(
            matches!(followed, Ok(Followed::Following(_))),
            "{followed:?}"
        );
    }

    async fn publish(
        &self,
        publisher: &Publisher,
        matchday: i16,
        r#final: bool,
        by_player: &[(Uuid, i32)],
    ) -> FantavotiSet {
        let fantavoti = Fantavoti {
            season_id: self.season.season_id,
            matchday,
            formula: FORMULA.into(),
            r#final,
            by_player: by_player.iter().copied().collect(),
        };
        match self
            .db
            .publish_fantavoti(self.bowser, publisher.id, fantavoti, |_| {
                Ok::<_, Infallible>(())
            })
            .await
            .expect("publish")
        {
            PublishedFantavoti::Published(set) => set,
            other => panic!("not published: {other:?}"),
        }
    }

    /// The bar's final set, with `hundredths` for each player.
    async fn publish_final(&self, matchday: i16, hundredths: i32) -> FantavotiSet {
        let everyone = [self.lautaro, self.thuram, self.pulisic, self.leao]
            .map(|player_id| (player_id, hundredths));
        self.publish(&self.bar, matchday, true, &everyone).await
    }

    async fn request(&self, by: Uuid, matchday: i16, set_id: Uuid) -> Result<Requested, Refusal> {
        self.db
            .request_run(
                by,
                self.league.id,
                self.season.id,
                matchday,
                set_id,
                sum,
                no_cups,
            )
            .await
            .expect("request")
    }

    async fn matchday(&self, matchday: i16) -> LeagueMatchday {
        self.db
            .league_matchday(self.season.id, matchday, None, 50)
            .await
            .expect("read")
            .expect("matchday")
    }

    /// The matchday's newest run, what has changed since and each team's total.
    async fn scored(&self, matchday: i16) -> (Run, Vec<Outdated>, BTreeMap<Uuid, i64>) {
        match self.matchday(matchday).await.state {
            MatchdayState::Scored {
                run,
                outdated,
                scores,
            } => (
                run,
                outdated,
                scores
                    .into_iter()
                    .map(|score| (score.team_id, score.total))
                    .collect(),
            ),
            other => panic!("not scored: {other:?}"),
        }
    }

    fn totals(&self, marios: i64, luigis: i64) -> BTreeMap<Uuid, i64> {
        [(self.marios.id, marios), (self.luigis.id, luigis)].into()
    }

    /// The league's one entry in the queue, which has to be due.
    async fn take(&self) -> QueuedMatchday {
        while self.db.queue_final_set().await.expect("queue") {}
        self.db
            .take_queued_matchday()
            .await
            .expect("take")
            .expect("an entry that is due")
    }

    /// Makes every entry in the queue due.
    async fn wait_out(&self) {
        sqlx::query("UPDATE scoring_queue SET due_at = statement_timestamp()")
            .execute(&self.pool)
            .await
            .expect("due");
    }

    async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(&self.pool)
            .await
            .expect("count")
    }

    /// Does `write` while `queued` is being scored. It has to wait for the run.
    async fn write_during_a_run<T>(
        &self,
        queued: QueuedMatchday,
        write: impl Future<Output = T>,
    ) -> (Processed, T) {
        let (computing, computes) = oneshot::channel();
        let (go, gone) = oneshot::channel();
        let run = self.db.score_queued_matchday(
            &queued,
            async move |inputs| {
                computing.send(()).expect("a writer");
                gone.await.expect("a signal");
                sum(inputs).await
            },
            no_cups,
        );
        let write = async {
            computes.await.expect("a run");
            write.await
        };
        let release = async {
            wait_for_lock_waiters(&self.pool, 1).await;
            go.send(()).expect("a run");
        };
        let (run, written, ()) = tokio::join!(run, write, release);
        (run.expect("score"), written)
    }

    /// Scores `queued` while `write` has its locks and is about to write to `table`. The run has
    /// to wait for it.
    async fn run_during_a_write<T>(
        &self,
        queued: QueuedMatchday,
        table: &str,
        write: impl Future<Output = T>,
    ) -> (T, Processed) {
        let gate = lock_table(&self.pool, table).await;
        let run = async {
            wait_for_lock_waiters(&self.pool, 1).await;
            self.db.score_queued_matchday(&queued, sum, no_cups).await
        };
        let release = async {
            wait_for_lock_waiters(&self.pool, 2).await;
            gate.rollback().await.expect("release");
        };
        let (written, run, ()) = tokio::join!(write, run, release);
        (written, run.expect("score"))
    }
}

/// Keeps everyone else from writing to `table`.
async fn lock_table(pool: &PgPool, table: &str) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut gate = pool.begin().await.expect("begin");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "LOCK TABLE {table} IN SHARE MODE"
    )))
    .execute(&mut *gate)
    .await
    .expect("lock");
    gate
}

/// Waits until `count` connections to the test database are blocked on a lock.
async fn wait_for_lock_waiters(pool: &PgPool, count: i64) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await
        .expect("waiters")
            < count
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("nobody waits for the lock");
}

/// Every starter the team held counts for their fantavoto, and every match ends level.
async fn sum(inputs: ScoringInputs) -> Result<Scored, Error> {
    let teams = inputs
        .teams
        .iter()
        .map(|team| {
            let fielded = team.lineup.as_ref().map(|lineup| {
                lineup
                    .starters
                    .iter()
                    .map(|starter| {
                        let points = inputs.fantavoti.get(&starter.player_id)?;
                        starter.held.then_some((starter.player_id, *points))
                    })
                    .collect::<Vec<_>>()
            });
            TeamResult {
                total: fielded
                    .iter()
                    .flatten()
                    .flatten()
                    .map(|(_, points)| i64::from(*points))
                    .sum(),
                home_total: inputs.matches.as_ref().map(|_| 1),
                fielded,
            }
        })
        .collect();
    let draw = MatchResult {
        home_goals: 0,
        away_goals: 0,
        home_points: 1,
        away_points: 1,
    };
    let matches = inputs.matches.iter().flatten().map(|_| draw).collect();
    Ok(Ok(Results { teams, matches }))
}

/// Everything due in the queue, scored by [`sum`].
async fn drain(db: &Db) -> Vec<Processed> {
    while db.queue_final_set().await.expect("queue") {}
    let mut processed = Vec::new();
    while let Some(queued) = db.take_queued_matchday().await.expect("take") {
        processed.push(
            db.score_queued_matchday(&queued, sum, no_cups)
                .await
                .expect("score"),
        );
    }
    processed
}

fn run(processed: &Processed) -> Run {
    match processed {
        Processed::Scored(run) => *run,
        other => panic!("not scored: {other:?}"),
    }
}

fn requested(requested: &Result<Requested, Refusal>) -> Run {
    match requested {
        Ok(Requested::Scored(run)) => *run,
        other => panic!("not scored: {other:?}"),
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_first_final_set_scores_a_matchday_and_later_ones_only_mark_it(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    assert_eq!(f.matchday(1).await.state, MatchdayState::NotScored);

    let partial = [(f.lautaro, 700)];
    f.publish(&f.bar, 1, false, &partial).await;
    assert_eq!(drain(&f.db).await, []);
    assert_eq!(f.matchday(1).await.state, MatchdayState::NotScored);

    let first = f
        .publish(&f.bar, 1, true, &[(f.lautaro, 700), (f.pulisic, 600)])
        .await;
    let queued = f.matchday(1).await;
    assert_eq!(
        (queued.final_set_id, queued.state),
        (Some(first.id), MatchdayState::Queued)
    );
    let processed = drain(&f.db).await;
    let [processed] = &processed[..] else {
        panic!("one matchday: {processed:?}")
    };
    let automatic = run(processed);
    assert_eq!((automatic.version, automatic.set_id), (1, Some(first.id)));
    assert_eq!(automatic.requested_by, None);
    assert_eq!(
        f.scored(1).await,
        (automatic, Vec::new(), f.totals(700, 600))
    );

    // Not final, so it withdraws nothing.
    f.publish(&f.bar, 1, false, &partial).await;
    assert_eq!(drain(&f.db).await, []);
    assert_eq!(f.scored(1).await.1, []);

    let correction = f.publish_final(1, 650).await;
    assert_eq!(drain(&f.db).await, []);
    assert_eq!(
        f.scored(1).await,
        (automatic, vec![Outdated::Fantavoti], f.totals(700, 600))
    );

    let accepted = requested(&f.request(f.mario, 1, correction.id).await);
    assert_eq!(
        (accepted.version, accepted.set_id),
        (2, Some(correction.id))
    );
    assert_eq!(f.scored(1).await.2, f.totals(650, 650));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_set_delivered_twice_scores_a_matchday_once(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    let set = f.publish_final(1, 600).await;
    assert_eq!(f.publish_final(1, 600).await, set);
    assert_eq!(f.count("sets_to_queue").await, 1);
    let queue_again = async || {
        sqlx::query("INSERT INTO sets_to_queue (set_id) VALUES ($1)")
            .bind(set.id)
            .execute(&f.pool)
            .await
            .expect("queue the set");
        while f.db.queue_final_set().await.expect("queue") {}
    };

    // Before anyone scores the league, and after.
    while f.db.queue_final_set().await.expect("queue") {}
    queue_again().await;
    assert_eq!(f.count("scoring_queue").await, 1);
    assert_eq!(drain(&f.db).await.len(), 1);
    queue_again().await;
    assert_eq!(f.count("scoring_queue").await, 0);

    // An entry for a matchday that has a run already.
    sqlx::query("INSERT INTO scoring_queue (league_season_id, matchday) VALUES ($1, 1)")
        .bind(f.season.id)
        .execute(&f.pool)
        .await
        .expect("queue the league");
    assert_eq!(drain(&f.db).await, [Processed::Nothing]);
    assert_eq!(f.count("scoring_runs").await, 1);
    assert_eq!(f.count("scoring_queue").await, 0);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn two_workers_on_one_entry_leave_one_run(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    f.publish_final(1, 600).await;
    let queued = f.take().await;
    assert_eq!(f.db.take_queued_matchday().await.expect("take"), None);

    // The first one took so long that the entry came due again.
    f.wait_out().await;
    let again = f.take().await;
    assert_eq!((queued.attempts, again.attempts), (1, 2));
    let (first, second) = f
        .write_during_a_run(queued, f.db.score_queued_matchday(&again, sum, no_cups))
        .await;
    run(&first);
    assert_eq!(second.expect("score"), Processed::Nothing);
    assert_eq!(f.count("scoring_runs").await, 1);
    assert_eq!(f.count("team_scores").await, 2);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_worker_that_dies_before_it_commits_leaves_the_entry_to_another(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    f.publish_final(1, 600).await;
    let queued = f.take().await;

    // It has computed the scores and written the run, and is about to write the standings.
    let gate = lock_table(&f.pool, "standings").await;
    let db = f.db.clone();
    let worker = tokio::spawn(async move {
        db.score_queued_matchday(&queued, sum, no_cups)
            .await
            .map(drop)
    });
    wait_for_lock_waiters(&f.pool, 1).await;
    worker.abort();
    assert!(worker.await.expect_err("it dies").is_cancelled());
    gate.rollback().await.expect("release");

    assert_eq!(f.matchday(1).await.state, MatchdayState::Queued);
    assert_eq!(f.db.take_queued_matchday().await.expect("take"), None);
    f.wait_out().await;
    let processed = drain(&f.db).await;
    assert_eq!(run(&processed[0]).version, 1);
    assert_eq!(processed.len(), 1);
    assert_eq!(f.scored(1).await.2, f.totals(600, 600));
    assert_eq!(f.count("scoring_runs").await, 1);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_league_that_cannot_be_scored_says_why_and_holds_nobody_up(pool: PgPool) {
    let f = fixture(pool).await;
    let (theirs, their_season) = league(&f.db, f.peach, f.season.season_id).await;
    f.db.follow_publisher(f.peach, theirs.id, their_season.id, f.bar.id)
        .await
        .expect("follow")
        .expect("allowed");
    f.starts_in(1, 0).await;
    let set = f.publish_final(1, 600).await;
    while f.db.queue_final_set().await.expect("queue") {}

    let mut processed = BTreeMap::new();
    while let Some(queued) = f.db.take_queued_matchday().await.expect("take") {
        let outcome =
            f.db.score_queued_matchday(
                &queued,
                async |inputs| {
                    if queued.league_season_id == f.season.id {
                        Ok(Err("division by zero".into()))
                    } else {
                        sum(inputs).await
                    }
                },
                no_cups,
            )
            .await
            .expect("score");
        processed.insert(queued.league_season_id, outcome);
    }
    let failure = "division by zero".to_owned();
    assert_eq!(
        processed.remove(&f.season.id),
        Some(Processed::Failed(failure.clone()))
    );
    run(&processed[&their_season.id]);
    assert_eq!(
        f.matchday(1).await,
        LeagueMatchday {
            started: true,
            final_set_id: Some(set.id),
            state: MatchdayState::Failed(failure.clone()),
        }
    );

    // It waits for something to change, however long that takes.
    f.wait_out().await;
    assert_eq!(drain(&f.db).await, []);
    assert_eq!(
        f.matchday(1).await.state,
        MatchdayState::Failed(failure.clone())
    );

    let correction = f.publish_final(1, 650).await;
    let processed = drain(&f.db).await;
    assert_eq!(processed.len(), 1);
    assert_eq!(run(&processed[0]).set_id, Some(correction.id));
    assert_eq!(f.scored(1).await.2, f.totals(650, 650));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_total_out_of_bounds_is_a_failure(pool: PgPool) {
    let f = fixture(pool).await;
    let all = async |inputs: ScoringInputs, total: i64| {
        let result = TeamResult {
            total,
            home_total: None,
            fielded: None,
        };
        Ok(Ok(Results {
            teams: vec![result; inputs.teams.len()],
            matches: Vec::new(),
        }))
    };
    for (matchday, total) in [(1, MAX_TOTAL + 1), (2, -MAX_TOTAL - 1), (3, i64::MIN)] {
        f.starts_in(matchday, 0).await;
        f.publish_final(matchday, 600).await;
        let queued = f.take().await;
        let first = f.marios.id.min(f.luigis.id);
        assert_eq!(
            f.db.score_queued_matchday(&queued, async |inputs| all(inputs, total).await, no_cups)
                .await
                .expect("score"),
            Processed::Failed(format!(
                "team {first}: the total {total} is beyond {MAX_TOTAL} hundredths"
            ))
        );
    }
    for (matchday, total) in [(4, MAX_TOTAL), (5, -MAX_TOTAL)] {
        f.starts_in(matchday, 0).await;
        f.publish_final(matchday, 600).await;
        let queued = f.take().await;
        run(&f
            .db
            .score_queued_matchday(&queued, async |inputs| all(inputs, total).await, no_cups)
            .await
            .expect("score"));
        assert_eq!(f.scored(matchday).await.2, f.totals(total, total));
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_error_is_tried_again_ever_later_and_not_forever(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    let set = f.publish_final(1, 600).await;

    sqlx::query("ALTER TABLE standings RENAME TO gone")
        .execute(&f.pool)
        .await
        .expect("rename");
    let mut waits = Vec::new();
    for attempt in 1..=MAX_ATTEMPTS {
        f.wait_out().await;
        let queued = f.take().await;
        assert_eq!(queued.attempts, attempt);
        waits.push(
            sqlx::query_scalar::<_, f64>(
                "SELECT round(extract(epoch FROM due_at - statement_timestamp()))::float8
                 FROM scoring_queue",
            )
            .fetch_one(&f.pool)
            .await
            .expect("wait"),
        );
        assert!(matches!(
            f.db.score_queued_matchday(&queued, sum, no_cups).await,
            Err(Error::Database(_))
        ));
        assert_eq!(f.matchday(1).await.state, MatchdayState::Queued);
    }
    let waits: Vec<_> = waits.iter().map(ToString::to_string).collect();
    assert_eq!(
        waits[..8],
        ["10", "20", "40", "80", "160", "320", "640", "900"]
    );
    assert!(waits[8..].iter().all(|wait| wait == "900"), "{waits:?}");

    sqlx::query("ALTER TABLE gone RENAME TO standings")
        .execute(&f.pool)
        .await
        .expect("rename");
    f.wait_out().await;
    let reason = "scoring it did not finish in 20 attempts".to_owned();
    assert_eq!(drain(&f.db).await, [Processed::Failed(reason)]);

    // The owner need not wait for another set.
    requested(&f.request(f.mario, 1, set.id).await);
    assert_eq!(f.count("scoring_queue").await, 0);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_set_reaches_more_leagues_than_one_transaction_queues(pool: PgPool) {
    let f = fixture(pool).await;
    sqlx::query(
        "WITH new AS (
             INSERT INTO leagues (name) SELECT 'Lega ' || n FROM generate_series(1, 2100) n
             RETURNING id
         ), seasons AS (
             INSERT INTO league_seasons (league_id, season_id, publisher_id)
             SELECT new.id, $1, $2 FROM new
             RETURNING id
         )
         INSERT INTO league_rules (league_season_id, version, effective_from_matchday,
                                   schema_version, document, created_by)
         SELECT seasons.id, 1, 1, 1, $3::json, $4 FROM seasons",
    )
    .bind(f.season.season_id)
    .bind(f.bar.id)
    .bind(rules(FORMULA))
    .bind(f.league.member_id)
    .execute(&f.pool)
    .await
    .expect("leagues");
    f.starts_in(1, 0).await;
    f.publish_final(1, 600).await;
    assert_eq!(f.count("scoring_queue").await, 0);

    // Two workers at it, page by page.
    let work = async || while f.db.queue_final_set().await.expect("queue") {};
    tokio::join!(work(), work());
    assert_eq!(f.count("sets_to_queue").await, 0);
    assert_eq!(f.count("scoring_queue").await, 2101);

    // The planner knows of them, or connections go on reading the queue as when it was empty.
    let known: f32 =
        sqlx::query_scalar("SELECT reltuples FROM pg_class WHERE oid = 'scoring_queue'::regclass")
            .fetch_one(&f.pool)
            .await
            .expect("statistics");
    assert!(known > 2000.0, "{known}");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_formula_of_another_league_queues_nobody(pool: PgPool) {
    let f = fixture(pool).await;
    f.publish_rules(2, OTHER_FORMULA).await;
    f.starts_in(1, 0).await;
    f.starts_in(2, 0).await;
    f.publish_final(1, 600).await;
    f.publish_final(2, 600).await;
    assert_eq!(drain(&f.db).await.len(), 1);
    assert_eq!(f.scored(1).await.2, f.totals(600, 600));
    assert_eq!(f.matchday(2).await.state, MatchdayState::NotScored);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn following_a_publisher_queues_the_matchdays_it_covers(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    f.starts_in(2, 0).await;
    f.publish(&f.other, 1, true, &[(f.lautaro, 500)]).await;
    f.publish(&f.other, 2, false, &[(f.lautaro, 500)]).await;
    assert_eq!(drain(&f.db).await, []);

    f.follow(&f.other).await;
    assert_eq!(f.matchday(1).await.state, MatchdayState::Queued);
    assert_eq!(f.matchday(2).await.state, MatchdayState::NotScored);

    // Changing one's mind before anything is scored leaves nothing to do.
    f.follow(&f.bar).await;
    assert_eq!(f.matchday(1).await.state, MatchdayState::NotScored);
    assert_eq!(drain(&f.db).await, []);

    f.follow(&f.other).await;
    let processed = drain(&f.db).await;
    assert_eq!(processed.len(), 1);
    let first = run(&processed[0]);
    assert_eq!(f.scored(1).await, (first, vec![], f.totals(500, 0)));

    // A result outlives the publisher it came from, until another one offers a set for it.
    f.follow(&f.bar).await;
    assert_eq!(f.scored(1).await, (first, vec![], f.totals(500, 0)));
    f.db.unfollow_publisher(f.mario, f.league.id, f.season.id)
        .await
        .expect("unfollow")
        .expect("allowed");
    assert_eq!(f.scored(1).await, (first, vec![], f.totals(500, 0)));
    let bars = f.publish_final(1, 600).await;
    f.follow(&f.bar).await;
    assert_eq!(drain(&f.db).await, []);
    assert_eq!(
        f.scored(1).await,
        (first, vec![Outdated::Fantavoti], f.totals(500, 0))
    );
    requested(&f.request(f.mario, 1, bars.id).await);
    assert_eq!(f.scored(1).await.2, f.totals(600, 600));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_run_is_asked_for_by_who_runs_the_league_and_names_the_newest_set(pool: PgPool) {
    let f = fixture(pool).await;
    let ask = async |by, matchday, set_id| f.request(by, matchday, set_id).await;
    assert_eq!(ask(f.mario, 1, MISSING).await, Ok(Requested::NotStarted));
    assert_eq!(
        ask(f.mario, 6, MISSING).await,
        Ok(Requested::NoSuchMatchday)
    );
    f.starts_in(1, 0).await;
    let partial = f.publish(&f.bar, 1, false, &[(f.lautaro, 700)]).await;
    assert_eq!(
        ask(f.mario, 1, partial.id).await,
        Ok(Requested::AnotherSet(None))
    );

    let first = f.publish_final(1, 600).await;
    assert_eq!(ask(f.luigi, 1, first.id).await, Err(Refusal::NotAllowed));
    assert_eq!(ask(f.bowser, 1, first.id).await, Err(Refusal::NotMember));
    let elsewhere =
        f.db.request_run(f.mario, f.league.id, MISSING, 1, first.id, sum, no_cups)
            .await
            .expect("request");
    assert_eq!(elsewhere, Err(Refusal::NotFound));

    // Before the queue gets to it.
    let peachs = requested(&ask(f.peach, 1, first.id).await);
    assert_eq!(peachs.version, 1);
    assert_eq!(peachs.requested_by, Some(f.peach_member));
    assert_eq!(drain(&f.db).await, []);
    assert_eq!(requested(&ask(f.mario, 1, first.id).await), peachs);

    let second = f.publish_final(1, 650).await;
    assert_eq!(
        ask(f.mario, 1, first.id).await,
        Ok(Requested::AnotherSet(Some(second.id)))
    );
    let marios = requested(&ask(f.mario, 1, second.id).await);
    assert_eq!(marios.version, 2);
    assert_eq!(marios.requested_by, Some(f.league.member_id));

    // What the first run gave is still there to read.
    let kept =
        f.db.scoring_run(f.season.id, 1, 1, None, 50)
            .await
            .expect("read")
            .expect("run");
    assert_eq!(kept.run, peachs);
    assert!(kept.scores.iter().all(|score| score.total == 600));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_request_that_fails_keeps_the_run_there_was(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    let first = f.publish_final(1, 600).await;
    while f.db.queue_final_set().await.expect("queue") {}
    let fail = async |set_id| {
        f.db.request_run(
            f.mario,
            f.league.id,
            f.season.id,
            1,
            set_id,
            async |_| Ok(Err("division by zero".into())),
            no_cups,
        )
        .await
        .expect("request")
    };
    let failed = Ok(Requested::Failed("division by zero".into()));
    assert_eq!(fail(first.id).await, failed);
    assert_eq!(
        f.matchday(1).await.state,
        MatchdayState::Failed("division by zero".into())
    );
    assert_eq!(drain(&f.db).await, []);

    let kept = requested(&f.request(f.mario, 1, first.id).await);
    let second = f.publish_final(1, 650).await;
    assert_eq!(fail(second.id).await, failed);
    assert_eq!(
        f.scored(1).await,
        (kept, vec![Outdated::Fantavoti], f.totals(600, 600))
    );
    assert_eq!(f.count("scoring_queue").await, 0);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_run_takes_rosters_and_lineups_as_they_were_at_the_deadline(pool: PgPool) {
    let f = fixture(pool).await;
    let inputs = async |matchday| {
        let queued = f.take().await;
        assert_eq!(queued.matchday, matchday);
        let (send, receive) = oneshot::channel();
        f.db.score_queued_matchday(
            &queued,
            async move |inputs: ScoringInputs| {
                send.send(inputs.clone()).expect("a test");
                sum(inputs).await
            },
            no_cups,
        )
        .await
        .expect("score");
        receive.await.expect("inputs")
    };
    // (matchday, version, starter, held) of the lineup each team is scored with.
    let used = |inputs: &ScoringInputs| -> BTreeMap<_, _> {
        inputs
            .teams
            .iter()
            .map(|team| {
                let lineup = team.lineup.as_ref().map(|lineup| {
                    let starter = lineup.starters[0];
                    assert_eq!(starter.role, Position::Forward);
                    (
                        lineup.matchday,
                        lineup.version,
                        starter.player_id,
                        starter.held,
                    )
                });
                (team.team_id, lineup)
            })
            .collect()
    };

    // The players change teams after the deadline, before the fantavoti are there.
    f.starts_in(1, 0).await;
    f.trade().await;
    f.publish_final(1, 600).await;
    assert_eq!(
        used(&inputs(1).await),
        [
            (f.marios.id, Some((1, 1, f.lautaro, true))),
            (f.luigis.id, Some((1, 1, f.pulisic, true))),
        ]
        .into()
    );

    // Nobody sends one for matchday 2, so the ones of matchday 1 carry over, as they were when
    // matchday 2 started. A late one for matchday 1 comes after that and does not count.
    f.starts_in(2, 0).await;
    f.submit(f.mario, &f.marios, 1, f.thuram).await;
    f.publish_final(2, 600).await;
    assert_eq!(
        used(&inputs(2).await),
        [
            (f.marios.id, Some((1, 1, f.lautaro, false))),
            (f.luigis.id, Some((1, 1, f.pulisic, false))),
        ]
        .into()
    );

    // A late one for the matchday itself counts, with the players of the deadline.
    f.starts_in(3, 0).await;
    f.trade().await;
    f.submit(f.mario, &f.marios, 3, f.lautaro).await;
    f.submit(f.mario, &f.luigis, 3, f.leao).await;
    f.publish_final(3, 600).await;
    assert_eq!(
        used(&inputs(3).await),
        [
            (f.marios.id, Some((3, 1, f.lautaro, false))),
            (f.luigis.id, Some((3, 1, f.leao, true))),
        ]
        .into()
    );
    assert_eq!(f.scored(3).await.2, f.totals(0, 600));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_role_is_the_one_the_player_had_with_the_team(pool: PgPool) {
    let f = fixture(pool).await;
    sqlx::query("UPDATE squad_members SET role = 'midfielder' WHERE player_id = $1")
        .bind(f.lautaro)
        .execute(&f.pool)
        .await
        .expect("role");
    f.starts_in(1, 0).await;
    f.publish_final(1, 600).await;
    let queued = f.take().await;
    f.db.score_queued_matchday(
        &queued,
        async |inputs| {
            let marios = inputs
                .teams
                .iter()
                .find(|team| team.team_id == f.marios.id)
                .and_then(|team| team.lineup.as_ref())
                .expect("lineup");
            assert_eq!(marios.starters[0].role, Position::Forward);
            sum(inputs).await
        },
        no_cups,
    )
    .await
    .expect("score");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_matchday_put_off_waits_for_its_new_kick_off(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    f.publish_final(1, 600).await;
    let due_in = async || {
        sqlx::query_scalar::<_, f64>(
            "SELECT extract(epoch FROM due_at - statement_timestamp())::float8 FROM scoring_queue",
        )
        .fetch_one(&f.pool)
        .await
        .expect("wait")
    };

    f.starts_in(1, 86_400).await;
    assert_eq!(drain(&f.db).await, [Processed::NotStarted]);
    let wait = due_in().await;
    assert!((3590.0..=3600.0).contains(&wait), "{wait}");
    assert_eq!(f.matchday(1).await.state, MatchdayState::Queued);

    f.starts_in(1, 60).await;
    f.wait_out().await;
    assert_eq!(drain(&f.db).await, [Processed::NotStarted]);
    let wait = due_in().await;
    assert!((50.0..=60.0).contains(&wait), "{wait}");

    f.starts_in(1, 0).await;
    f.wait_out().await;
    assert_eq!(run(&drain(&f.db).await[0]).version, 1);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_kick_off_moved_after_the_run_leaves_the_run_until_someone_asks(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    let set = f.publish_final(1, 600).await;
    let first = run(&drain(&f.db).await[0]);

    f.starts_in(1, 3600).await;
    let put_off = f.matchday(1).await;
    assert!(!put_off.started);
    assert_eq!(f.scored(1).await, (first, vec![], f.totals(600, 600)));
    assert_eq!(
        f.request(f.mario, 1, set.id).await,
        Ok(Requested::NotStarted)
    );
    let run = f.db.scoring_run(f.season.id, 1, 1, None, 50).await;
    assert!(!run.expect("read").expect("run").started);

    // The league plays it with other players and other rules.
    f.trade().await;
    f.submit(f.mario, &f.marios, 1, f.thuram).await;
    f.publish_rules(1, OTHER_FORMULA).await;
    assert_eq!(
        f.scored(1).await.1,
        [Outdated::Lineups, Outdated::Rules],
        "the fantavoti are for a formula the league no longer plays with"
    );
    f.publish_rules(1, FORMULA).await;
    f.starts_in(1, 0).await;
    let second = requested(&f.request(f.mario, 1, set.id).await);
    assert_eq!((second.version, second.rules_version), (2, 3));
    assert!(second.deadline > first.deadline);
    // Luigi's lineup still names Pulisic, who was gone by the new kick-off.
    assert_eq!(f.scored(1).await, (second, vec![], f.totals(600, 0)));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_kick_off_corrected_after_the_run_changes_it_only_when_someone_asks(pool: PgPool) {
    let f = fixture(pool).await;
    // By this kick-off nobody had bought the players their lineups name.
    f.starts_in(1, -3600).await;
    let set = f.publish_final(1, 600).await;
    let first = run(&drain(&f.db).await[0]);
    assert_eq!(f.scored(1).await, (first, vec![], f.totals(0, 0)));
    assert_eq!(requested(&f.request(f.mario, 1, set.id).await), first);

    f.starts_in(1, 0).await;
    assert_eq!(f.scored(1).await, (first, vec![], f.totals(0, 0)));
    let second = requested(&f.request(f.mario, 1, set.id).await);
    assert_eq!(second.version, 2);
    assert_eq!(f.scored(1).await, (second, vec![], f.totals(600, 600)));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn other_rules_before_the_kick_off_queue_the_matchday_again(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    f.publish_final(1, 600).await;
    f.starts_in(1, 3600).await;
    while f.db.queue_final_set().await.expect("queue") {}

    f.publish_rules(1, OTHER_FORMULA).await;
    assert_eq!(f.matchday(1).await.state, MatchdayState::NotScored);
    assert_eq!(f.count("scoring_queue").await, 0);
    f.publish_rules(1, FORMULA).await;
    assert_eq!(f.matchday(1).await.state, MatchdayState::Queued);
    f.starts_in(1, 0).await;
    assert_eq!(run(&drain(&f.db).await[0]).rules_version, 3);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn standings_add_up_the_newest_runs(pool: PgPool) {
    let f = fixture(pool).await;
    let standings = async |after, limit| {
        f.db.standings(f.season.id, after, limit)
            .await
            .expect("standings")
    };
    let standing = |team: &Team, total, matchdays| Standing {
        team_id: team.id,
        total,
        matchdays,
    };
    let by_id = |mut standings: [Standing; 2]| {
        standings.sort_unstable_by_key(|standing| standing.team_id);
        standings
    };
    assert_eq!(
        standings(None, 50).await,
        by_id([standing(&f.marios, 0, 0), standing(&f.luigis, 0, 0)])
    );

    for (matchday, marios, luigis) in [(1, 600, 700), (2, 650, 500)] {
        f.starts_in(matchday, 0).await;
        f.publish(
            &f.bar,
            matchday,
            true,
            &[(f.lautaro, marios), (f.pulisic, luigis)],
        )
        .await;
    }
    drain(&f.db).await;
    assert_eq!(
        standings(None, 50).await,
        [standing(&f.marios, 1250, 2), standing(&f.luigis, 1200, 2)]
    );

    // A correction replaces what its matchday gave, and a team that joins later was not there.
    let correction = f
        .publish(&f.bar, 1, true, &[(f.lautaro, -2000), (f.pulisic, 700)])
        .await;
    requested(&f.request(f.mario, 1, correction.id).await);
    let Ok(CreatedTeam::Created(peachs)) =
        f.db.create_team(f.peach, f.league.id, f.season.id, None, "Peach FC")
            .await
            .expect("create team")
    else {
        panic!("no team");
    };
    let ranked = [
        standing(&f.luigis, 1200, 2),
        standing(&peachs, 0, 0),
        standing(&f.marios, -1350, 2),
    ];
    assert_eq!(standings(None, 50).await, ranked);
    let mut paged = Vec::new();
    while let [next] = standings(paged.last().map(|s: &Standing| s.team_id), 1).await[..] {
        paged.push(next);
    }
    assert_eq!(paged, ranked);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_late_lineup_is_used_or_marks_the_matchday(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    let set = f.publish_final(1, 600).await;
    let late = f.submit(f.mario, &f.marios, 1, f.lautaro);
    let queued = f.take().await;
    // The same lineup again is no news.
    let (first, ()) = f.write_during_a_run(queued, late).await;
    assert_eq!(f.scored(1).await.1, []);

    f.submit(f.mario, &f.marios, 1, f.thuram).await;
    assert_eq!(f.scored(1).await.1, [Outdated::Lineups]);
    let second = requested(&f.request(f.mario, 1, set.id).await);
    assert_eq!(second.version, run(&first).version + 1);
    assert_eq!(f.scored(1).await.1, []);

    f.starts_in(2, 0).await;
    f.publish_final(2, 600).await;
    let queued = f.take().await;
    let late = f.submit(f.mario, &f.marios, 2, f.thuram);
    let (first, ()) = f.write_during_a_run(queued, late).await;
    run(&first);
    assert_eq!(f.scored(2).await.1, [Outdated::Lineups]);

    f.starts_in(3, 0).await;
    f.publish_final(3, 600).await;
    let queued = f.take().await;
    let late = f.submit(f.mario, &f.marios, 3, f.thuram);
    let ((), first) = f.run_during_a_write(queued, "lineups", late).await;
    run(&first);
    assert_eq!(f.scored(3).await.1, []);
    let scores =
        f.db.scoring_run(f.season.id, 3, 1, None, 50)
            .await
            .expect("read")
            .expect("run")
            .scores;
    let marios = scores
        .into_iter()
        .find(|score| score.team_id == f.marios.id)
        .and_then(|score| score.lineup)
        .expect("lineup");
    assert_eq!((marios.matchday, marios.version), (3, 1));
    assert_eq!(marios.starters, [f.thuram]);
    assert_eq!(marios.fielded, [Some(f.thuram)]);
    assert_eq!(marios.fantavoti, [Some(600)]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_switch_of_publisher_comes_before_a_run_or_after_it(pool: PgPool) {
    let f = fixture(pool).await;
    for matchday in [1, 2] {
        f.starts_in(matchday, 0).await;
        f.publish_final(matchday, 600).await;
        f.publish(&f.other, matchday, true, &[(f.lautaro, 700)])
            .await;
    }
    while f.db.queue_final_set().await.expect("queue") {}
    let first = f.take().await;
    let (scored, ()) = f.write_during_a_run(first, f.follow(&f.other)).await;
    assert_eq!(
        f.scored(first.matchday).await,
        (run(&scored), vec![Outdated::Fantavoti], f.totals(600, 600))
    );

    f.follow(&f.bar).await;
    let second = f.take().await;
    assert_ne!(second.matchday, first.matchday);
    let ((), scored) = f
        .run_during_a_write(second, "league_seasons", f.follow(&f.other))
        .await;
    assert_eq!(
        f.scored(second.matchday).await,
        (run(&scored), vec![], f.totals(700, 0))
    );
    assert_eq!(drain(&f.db).await, []);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn following_a_publisher_while_it_publishes_misses_no_set(pool: PgPool) {
    let f = fixture(pool).await;
    f.follow(&f.other).await;
    f.starts_in(1, 0).await;
    let gate = lock_table(&f.pool, "sets_to_queue").await;
    let follow = async {
        wait_for_lock_waiters(&f.pool, 1).await;
        f.follow(&f.bar).await;
    };
    let release = async {
        wait_for_lock_waiters(&f.pool, 2).await;
        gate.rollback().await.expect("release");
    };
    let (set, (), ()) = tokio::join!(f.publish_final(1, 600), follow, release);
    assert_eq!(f.matchday(1).await.state, MatchdayState::Queued);
    let processed = drain(&f.db).await;
    assert_eq!(processed.len(), 1);
    assert_eq!(run(&processed[0]).set_id, Some(set.id));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn other_rules_come_before_a_run_or_after_it(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    f.publish_final(1, 600).await;
    let queued = f.take().await;
    let (scored, ()) = f
        .write_during_a_run(queued, f.publish_rules(2, OTHER_FORMULA))
        .await;
    assert_eq!(run(&scored).rules_version, 1);
    assert_eq!(f.scored(1).await.1, []);

    // Rules change under a matchday with fantavoti only when its kick-off is put back.
    f.publish_rules(2, FORMULA).await;
    f.starts_in(2, 0).await;
    f.publish_final(2, 600).await;
    let queued = f.take().await;
    f.starts_in(2, 3600).await;
    let ((), scored) = f
        .run_during_a_write(queued, "league_rules", f.publish_rules(2, OTHER_FORMULA))
        .await;
    assert_eq!(scored, Processed::Nothing);
    assert_eq!(f.matchday(2).await.state, MatchdayState::NotScored);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_newer_set_during_a_run_marks_the_matchday(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    f.publish_final(1, 600).await;
    let queued = f.take().await;
    let (scored, correction) = f
        .write_during_a_run(queued, async {
            let set = f.publish_final(1, 650).await;
            f.db.queue_final_set().await.expect("queue");
            set
        })
        .await;
    assert_ne!(run(&scored).set_id, Some(correction.id));
    // The set was queued while the run was not there to see.
    assert_eq!(drain(&f.db).await, [Processed::Nothing]);
    assert_eq!(
        f.scored(1).await,
        (run(&scored), vec![Outdated::Fantavoti], f.totals(600, 600))
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_newer_set_during_a_run_that_fails_is_scored(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    f.publish_final(1, 600).await;
    let queued = f.take().await;
    let (computing, computes) = oneshot::channel();
    let (go, gone) = oneshot::channel::<()>();
    let failing = f.db.score_queued_matchday(
        &queued,
        async move |_| {
            computing.send(()).expect("a publisher");
            gone.await.expect("a signal");
            Ok(Err("division by zero".into()))
        },
        no_cups,
    );
    let publish = async {
        computes.await.expect("a run");
        let set = f.publish_final(1, 650).await;
        f.db.queue_final_set().await.expect("queue");
        set
    };
    let release = async {
        wait_for_lock_waiters(&f.pool, 1).await;
        go.send(()).expect("a run");
    };
    let (failed, correction, ()) = tokio::join!(failing, publish, release);
    assert_eq!(
        failed.expect("score"),
        Processed::Failed("division by zero".into())
    );
    let processed = drain(&f.db).await;
    assert_eq!(processed.len(), 1);
    assert_eq!(run(&processed[0]).set_id, Some(correction.id));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_trade_and_a_member_leaving_change_no_run(pool: PgPool) {
    let f = fixture(pool).await;
    let leave = async || {
        f.db.remove_member(f.mario, f.league.id, f.luigi_member)
            .await
            .expect("remove")
            .expect("allowed");
    };
    for matchday in 1..=4 {
        f.starts_in(matchday, 0).await;
        f.publish_final(matchday, 600).await;
    }
    // Each matchday started before any of these, so its players are the same whichever comes
    // first.
    for matchday in 1..=4 {
        let queued = f.take().await;
        let processed = match matchday {
            1 => f.write_during_a_run(queued, f.trade()).await.0,
            2 => {
                f.run_during_a_write(queued, "roster_entries", f.trade())
                    .await
                    .1
            }
            3 => {
                f.run_during_a_write(queued, "roster_entries", leave())
                    .await
                    .1
            }
            _ => {
                f.db.score_queued_matchday(&queued, sum, no_cups)
                    .await
                    .expect("score")
            }
        };
        run(&processed);
        assert_eq!(
            f.scored(queued.matchday).await,
            (run(&processed), vec![], f.totals(600, 600))
        );
    }

    let requesting = f.publish_final(1, 650).await;
    f.db.set_role(f.mario, f.league.id, f.peach_member, Role::Admin)
        .await
        .expect("role")
        .expect("allowed");
    let gate = lock_table(&f.pool, "roster_entries").await;
    let peach_goes = f.db.remove_member(f.mario, f.league.id, f.peach_member);
    let peach_asks = async {
        wait_for_lock_waiters(&f.pool, 1).await;
        f.request(f.peach, 1, requesting.id).await
    };
    let release = async {
        wait_for_lock_waiters(&f.pool, 2).await;
        gate.rollback().await.expect("release");
    };
    let (gone, asked, ()) = tokio::join!(peach_goes, peach_asks, release);
    gone.expect("remove").expect("allowed");
    assert_eq!(asked, Err(Refusal::NotMember));
    assert_eq!(f.count("scoring_runs").await, 4);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_league_deleted_before_or_during_a_run_leaves_nothing(pool: PgPool) {
    let f = fixture(pool).await;
    let (theirs, their_season) = league(&f.db, f.peach, f.season.season_id).await;
    f.db.follow_publisher(f.peach, theirs.id, their_season.id, f.bar.id)
        .await
        .expect("follow")
        .expect("allowed");
    f.starts_in(1, 0).await;
    f.publish_final(1, 600).await;
    while f.db.queue_final_set().await.expect("queue") {}
    let first = f.take().await;
    let second = f.take().await;
    let delete = async |queued: QueuedMatchday| {
        let owner = if queued.league_id == f.league.id {
            f.mario
        } else {
            f.peach
        };
        f.db.delete_league(owner, queued.league_id)
            .await
            .expect("delete")
            .expect("allowed");
    };
    let (scored, ()) = f.write_during_a_run(first, delete(first)).await;
    run(&scored);
    let ((), scored) = f
        .run_during_a_write(second, "leagues", delete(second))
        .await;
    assert_eq!(scored, Processed::Nothing);
    for table in ["scoring_queue", "scoring_runs", "team_scores", "standings"] {
        assert_eq!(f.count(table).await, 0, "{table}");
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_set_waits_for_a_league_that_is_being_deleted(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    f.publish_final(1, 600).await;
    let gate = lock_table(&f.pool, "teams").await;
    let delete = async {
        f.db.delete_league(f.mario, f.league.id)
            .await
            .expect("delete")
            .expect("allowed");
    };
    let queue = async {
        wait_for_lock_waiters(&f.pool, 1).await;
        let meanwhile = f.db.queue_final_set().await;
        gate.rollback().await.expect("release");
        meanwhile
    };
    let ((), meanwhile) = tokio::join!(delete, queue);
    assert!(
        matches!(meanwhile, Err(Error::Database(_))),
        "{meanwhile:?}"
    );
    assert_eq!(drain(&f.db).await, []);
    assert_eq!(f.count("sets_to_queue").await, 0);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_account_deleted_before_or_during_a_run_leaves_the_leagues_results(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    f.starts_in(2, 0).await;
    let set = f.publish_final(1, 600).await;
    f.publish_final(2, 600).await;
    requested(&f.request(f.peach, 1, set.id).await);
    let queued = f.take().await;
    let delete = async |account_id| {
        assert!(
            f.db.delete_account(account_id, &[0; 32])
                .await
                .expect("delete")
        );
    };
    let (scored, ()) = f.write_during_a_run(queued, delete(f.mario)).await;
    run(&scored);
    assert_eq!(f.scored(2).await.2, f.totals(600, 600));

    // Peach owns the league now, and what she asked for stays under a name that is not hers.
    f.starts_in(3, 0).await;
    f.publish_final(3, 600).await;
    let queued = f.take().await;
    let ((), scored) = f
        .run_during_a_write(queued, "roster_entries", delete(f.peach))
        .await;
    run(&scored);
    assert_eq!(f.scored(1).await.0.requested_by, Some(f.peach_member));
    // Mario's players went back to the pool before matchday 3 started.
    assert_eq!(f.scored(3).await.2, f.totals(0, 600));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_account_exports_the_runs_it_asked_for_and_what_its_teams_got(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    let first_set = f.publish_final(1, 600).await;
    let first = run(&drain(&f.db).await[0]);
    let second_set = f.publish(&f.bar, 1, true, &[(f.pulisic, 700)]).await;
    let second = requested(&f.request(f.peach, 1, second_set.id).await);
    let export = async |account_id| {
        let data = f.db.account_data(account_id).await.expect("export");
        let data = data.expect("account");
        (data.scoring_runs, data.team_scores)
    };
    let score = |run: Run, set: &FantavotiSet, total| TeamScoreRecord {
        team_id: f.marios.id,
        matchday: 1,
        run_version: run.version,
        fantavoti_set_id: Some(set.id),
        lineup: Some((1, 1)),
        total,
        home_total: None,
        scored_at: run.scored_at,
    };
    assert_eq!(
        export(f.mario).await,
        (
            vec![],
            vec![score(first, &first_set, 600), score(second, &second_set, 0)]
        )
    );
    let asked = ScoringRunRecord {
        league_id: f.league.id,
        league_season_id: f.season.id,
        matchday: 1,
        run: second,
    };
    assert_eq!(export(f.peach).await, (vec![asked], vec![]));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_run_the_replica_lacks_comes_from_the_primary(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 0).await;
    let set = f.publish_final(1, 600).await;
    sqlx::raw_sql("CREATE SCHEMA stalled")
        .execute(&f.pool)
        .await
        .expect("schema");
    for table in [
        "fixtures",
        "league_members",
        "league_rules",
        "league_seasons",
        "lineups",
        "matchday_starts",
        "scoring_queue",
        "scoring_runs",
        "standings",
        "team_scores",
        "teams",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TABLE stalled.{table} AS TABLE public.{table}"
        )))
        .execute(&f.pool)
        .await
        .expect("copy");
    }
    let options = (*f.pool.connect_options())
        .clone()
        .options([("search_path", "stalled,public")]);
    let replica = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("replica");
    let db = Db::with_replica(f.pool.clone(), replica);
    let run = requested(&f.request(f.mario, 1, set.id).await);
    let daisy = account(&f.pool, "daisy@example.it").await;
    let member = join(&f.db, f.mario, &f.league, daisy, 3).await;

    let read = db.scoring_run(f.season.id, 1, 1, None, 50).await;
    assert_eq!(read.expect("read").expect("run").run, run);
    assert_eq!(
        db.reader(daisy, f.league.id, f.season.id)
            .await
            .expect("reader"),
        Some(member)
    );
    assert_eq!(
        db.reader(f.bowser, f.league.id, f.season.id)
            .await
            .expect("reader"),
        None
    );
    // The busiest reads never ask the primary, and may lag.
    let state = db
        .league_matchday(f.season.id, 1, None, 50)
        .await
        .expect("read")
        .expect("matchday")
        .state;
    assert_eq!(state, MatchdayState::Queued);
    let standings = db.standings(f.season.id, None, 50).await.expect("read");
    assert!(standings.iter().all(|standing| standing.matchdays == 0));
}

/// `by` creates a competition of the two teams, where Mario is at home on each of `matchdays`.
async fn create(
    f: &Fixture,
    by: Uuid,
    name: &str,
    matchdays: &[i16],
) -> CreatedCompetition<Infallible> {
    let new = NewCompetition {
        name,
        format: "{}",
        team_ids: None,
    };
    let draw = |team_ids| {
        Ok(Draw {
            team_ids,
            rounds: matchdays.iter().map(|day| at_marios(f, *day)).collect(),
        })
    };
    f.db.create_competition(by, f.league.id, f.season.id, new, draw)
        .await
        .expect("create")
        .expect("allowed")
}

async fn compete(f: &Fixture, name: &str, matchdays: &[i16]) -> Uuid {
    match create(f, f.mario, name, matchdays).await {
        CreatedCompetition::Created(competition) => competition.id,
        other => panic!("not created: {other:?}"),
    }
}

fn at_marios(f: &Fixture, matchday: i16) -> NewRound {
    NewRound {
        matchday,
        matches: vec![Pairing {
            home_team_id: f.marios.id,
            away_team_id: Some(f.luigis.id),
        }],
    }
}

/// Moves the competition's first round to `matchday`.
async fn move_round(f: &Fixture, competition_id: Uuid, matchday: i16) -> ChangedRound<Infallible> {
    f.db.change_round(
        f.peach,
        f.league.id,
        f.season.id,
        competition_id,
        1,
        RoundChange {
            matchday,
            matches: Some(at_marios(f, matchday).matches),
        },
        |_, _| Ok(()),
    )
    .await
    .expect("change")
    .expect("allowed")
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_round_moves_before_a_run_or_not_at_all(pool: PgPool) {
    let f = fixture(pool).await;
    for matchday in [1, 2, 3] {
        f.starts_in(matchday, 3600).await;
    }
    let settled = |matchday| ChangedRound::Unavailable(Unavailable::Settled(matchday));
    let first = compete(&f, "Campionato", &[1]).await;
    f.starts_in(1, 0).await;
    f.publish_final(1, 600).await;
    let queued = f.take().await;
    // The kick-off is put back while the matchday is being scored, so only the run settles it.
    let (scored, moved) = f
        .write_during_a_run(queued, async {
            f.starts_in(1, 3600).await;
            move_round(&f, first, 2).await
        })
        .await;
    run(&scored);
    assert_eq!(moved, settled(1));
    assert_eq!(f.count("league_competition_results").await, 1);

    let second = compete(&f, "Coppa", &[2]).await;
    f.starts_in(2, 0).await;
    f.publish_final(2, 600).await;
    let queued = f.take().await;
    f.starts_in(2, 3600).await;
    let (moved, scored) = f
        .run_during_a_write(
            queued,
            "league_competition_matches",
            move_round(&f, second, 3),
        )
        .await;
    assert!(matches!(moved, ChangedRound::Changed { .. }), "{moved:?}");
    assert_eq!(scored, Processed::NotStarted);
    f.starts_in(2, 0).await;
    f.wait_out().await;
    drain(&f.db).await;
    assert_eq!(f.scored(2).await.0.version, 1);
    assert_eq!(
        f.count("league_competition_results").await,
        1,
        "the round is not on matchday 2 any more"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_home_total_out_of_bounds_is_a_failure(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 3600).await;
    compete(&f, "Campionato", &[1]).await;
    f.starts_in(1, 0).await;
    f.publish_final(1, 600).await;
    let queued = f.take().await;
    let first = f.marios.id.min(f.luigis.id);
    let scored =
        f.db.score_queued_matchday(
            &queued,
            async |inputs| {
                let mut scored = sum(inputs).await?;
                if let Ok(results) = &mut scored {
                    results.teams[0].home_total = Some(MAX_TOTAL + 1);
                }
                Ok(scored)
            },
            no_cups,
        )
        .await
        .expect("score");
    assert_eq!(
        scored,
        Processed::Failed(format!(
            "team {first}: the total {} is beyond {MAX_TOTAL} hundredths",
            MAX_TOTAL + 1
        ))
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn two_admins_creating_a_competition_at_once_leave_one(pool: PgPool) {
    let f = fixture(pool).await;
    f.starts_in(1, 3600).await;
    let gate = lock_table(&f.pool, "league_competitions").await;
    let release = async {
        wait_for_lock_waiters(&f.pool, 2).await;
        gate.rollback().await.expect("release");
    };
    let (marios, peachs, ()) = tokio::join!(
        create(&f, f.mario, "Campionato", &[1]),
        create(&f, f.peach, "Campionato", &[1]),
        release
    );
    let created = [marios, peachs];
    let made = |one: &CreatedCompetition<_>| matches!(one, CreatedCompetition::Created(_));
    assert_eq!(created.iter().filter(|one| made(one)).count(), 1);
    assert!(created.contains(&CreatedCompetition::NameInUse));
}
