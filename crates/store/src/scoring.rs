use std::collections::{BTreeMap, HashMap};

use sqlx::{Connection, PgConnection, PgExecutor, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::changes::{Change, record};
use crate::competitions::{CompetitionRound, LeagueCompetition, Pairing, replace_matches, rounds};
use crate::fantavoti::fantavoti_set;
use crate::leagues::{has_season, lock_all, permitted};
use crate::{Db, Error, Position, Refusal, Role};

/// The farthest from zero a team's total may be, in hundredths. It leaves room to add up every
/// matchday a season can number.
pub const MAX_TOTAL: i64 = 1_000_000_000;

/// The most goals the rules may give a side of a match.
pub const MAX_GOALS: i64 = 1000;

/// How many times a league matchday is tried before the queue gives it up. The waits between them
/// add up to over three hours, and only errors of the server or the database lead to a retry.
pub const MAX_ATTEMPTS: i32 = 20;

/// How many league seasons one transaction puts in the queue.
const QUEUE_PAGE: i64 = 1000;

/// A league matchday taken from the queue. Nobody else gets it until its due time comes again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuedMatchday {
    pub league_id: Uuid,
    pub league_season_id: Uuid,
    pub matchday: i16,
    /// This one included.
    pub attempts: i32,
}

/// Everything a run scores a league matchday from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScoringInputs {
    pub matchday: i16,
    /// The rules document the matchday is played under.
    pub rules: String,
    /// Hundredths by player.
    pub fantavoti: BTreeMap<Uuid, i32>,
    /// Every team of the league season, by id.
    pub teams: Vec<TeamToScore>,
    /// The matches of every competition with a round on the matchday, `None` when none has one.
    pub matches: Option<Vec<MatchToScore>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchToScore {
    pub competition_id: Uuid,
    pub round: i16,
    pub slot: i16,
    pub home_team_id: Uuid,
    pub away_team_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamToScore {
    pub team_id: Uuid,
    /// The matchday's newest lineup, or else the one the latest earlier matchday had when this one
    /// started. The rules say whether an earlier one counts.
    pub lineup: Option<LineupToScore>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineupToScore {
    pub matchday: i16,
    pub version: i32,
    pub starters: Vec<Candidate>,
    /// In the order they come on.
    pub bench: Vec<Candidate>,
}

/// A player a lineup names, as the team had them when the matchday started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate {
    pub player_id: Uuid,
    /// Their role in the team then, or the closest to it when the team did not hold them.
    pub role: Position,
    pub held: bool,
}

/// What a team made of a matchday.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamResult {
    /// In hundredths.
    pub total: i64,
    /// What the team counts for in a match at home. `None` when no competition has a round on the
    /// matchday.
    pub home_total: Option<i64>,
    /// Who counted in the place of each starter, in lineup order, and for how much. `None` when no
    /// lineup counted.
    pub fielded: Option<Vec<Option<(Uuid, i32)>>>,
}

/// What the rules made of a match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchResult {
    pub home_goals: i64,
    pub away_goals: i64,
    pub home_points: u8,
    pub away_points: u8,
}

/// One result for each team and each match of [`ScoringInputs`], in that order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Results {
    pub teams: Vec<TeamResult>,
    pub matches: Vec<MatchResult>,
}

/// The results, or why the rules cannot score them.
pub type Scored = Result<Results, String>;

/// A cup that may have a stage to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CupToAdvance {
    pub competition: LeagueCompetition,
    /// Every round, by number.
    pub rounds: Vec<CompetitionRound>,
    /// The rules documents its runs used, by version.
    pub rules: HashMap<i32, String>,
}

/// The matches a round is to have instead of its own, by slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundToWrite {
    pub round: i16,
    /// With a result for each match when the matchday has a run. A bye has none.
    pub matches: Vec<(Pairing, Option<MatchResult>)>,
}

/// The rounds to write, or why the rules cannot score one.
pub type Advanced = Result<Vec<RoundToWrite>, String>;

/// What came of a league matchday taken from the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Processed {
    Scored(Run),
    /// The matchday shows this reason until another set, publisher or request.
    Failed(String),
    /// The matchday was put off and has not started. It stays in the queue.
    NotStarted,
    /// It had a run already, or there is no final set to score it with any more.
    Nothing,
}

/// What came of asking for a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Requested {
    /// The newest run: a new one, or the one there was when it already used all of this.
    Scored(Run),
    /// The rules cannot score these teams. An earlier run still counts.
    Failed(String),
    /// Another set is the one to accept now, or none is.
    AnotherSet(Option<Uuid>),
    NotStarted,
    /// The registry season has no such matchday.
    NoSuchMatchday,
}

/// What a league matchday was scored with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub version: i32,
    /// `None` for a run imported with the league.
    pub set_id: Option<Uuid>,
    pub rules_version: i32,
    /// When the matchday started, as known when it was scored.
    pub deadline: OffsetDateTime,
    /// The member who asked for it, or `None` when it was automatic.
    pub requested_by: Option<Uuid>,
    pub scored_at: OffsetDateTime,
}

/// What has changed since a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outdated {
    /// The followed publisher has another final set for the matchday.
    Fantavoti,
    /// A team has a lineup for the matchday that the run did not use.
    Lineups,
    /// Another rules version applies to the matchday.
    Rules,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchdayState {
    /// No final set to score it with.
    NotScored,
    Queued,
    Failed(String),
    Scored {
        run: Run,
        /// Empty while the run is what scoring it now would give.
        outdated: Vec<Outdated>,
        /// By team id.
        scores: Vec<TeamScore>,
    },
}

/// A league matchday and what can be done with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeagueMatchday {
    pub started: bool,
    /// The set to accept in a request for a run.
    pub final_set_id: Option<Uuid>,
    pub state: MatchdayState,
}

/// A run and what it gave each team.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScoredMatchday {
    pub run: Run,
    /// The matchday has started. False only when its kick-off was put back after the run.
    pub started: bool,
    /// By team id.
    pub scores: Vec<TeamScore>,
}

/// What a run gave a team.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamScore {
    pub team_id: Uuid,
    /// The member who plays the team.
    pub member_id: Uuid,
    /// In hundredths.
    pub total: i64,
    pub lineup: Option<ScoredLineup>,
}

/// The lineup a team was scored with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScoredLineup {
    pub matchday: i16,
    pub version: i32,
    pub starters: Vec<Uuid>,
    /// Who counted in the place of each starter.
    pub fielded: Vec<Option<Uuid>>,
    /// Theirs, in hundredths.
    pub fantavoti: Vec<Option<i32>>,
}

/// A team's place in the league season so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Standing {
    pub team_id: Uuid,
    /// In hundredths, over the matchdays it was scored for.
    pub total: i64,
    pub matchdays: i16,
}

impl Db {
    /// Puts some of the leagues the oldest waiting final set serves in the queue, and returns
    /// whether a set was waiting. Leagues that have a run already are left out: for them the set
    /// is a correction.
    /// Fails rather than waits when one of the leagues is being deleted, because the deletion may
    /// be waiting for the ones held here.
    pub async fn queue_final_set(&self) -> Result<bool, Error> {
        let mut tx = self.write().begin().await?;
        let Some(set) = sqlx::query!(
            r#"SELECT sets.id, waiting.after, sets.publisher_id, sets.season_id, sets.matchday,
                      sets.formula_hash
               FROM sets_to_queue AS waiting JOIN fantavoti_sets AS sets ON sets.id = waiting.set_id
               ORDER BY waiting.set_id
               LIMIT 1
               FOR UPDATE OF waiting SKIP LOCKED"#,
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(false);
        };
        let page = sqlx::query!(
            r#"WITH page AS MATERIALIZED (
                   SELECT id FROM league_seasons
                   WHERE publisher_id = $1 AND season_id = $2 AND ($3::uuid IS NULL OR id > $3)
                   ORDER BY id
                   LIMIT $6
                   FOR KEY SHARE NOWAIT
               ), queued AS (
                   INSERT INTO scoring_queue (league_season_id, matchday)
                   SELECT page.id, $4
                   FROM page CROSS JOIN rules_in_effect(page.id, $4) AS rules
                   WHERE rules.formula_hash = $5
                     AND NOT EXISTS (SELECT FROM scoring_runs
                                     WHERE scoring_runs.league_season_id = page.id
                                       AND scoring_runs.matchday = $4)
                   ORDER BY page.id
                   ON CONFLICT (league_season_id, matchday)
                       DO UPDATE SET due_at = excluded.due_at, attempts = 0, failure = NULL
               )
               SELECT id AS "last!", count(*) OVER () AS "leagues!"
               FROM page ORDER BY id DESC LIMIT 1"#,
            set.publisher_id,
            set.season_id,
            set.after,
            set.matchday,
            set.formula_hash,
            QUEUE_PAGE,
        )
        .fetch_optional(&mut *tx)
        .await?;
        match page {
            Some(page) if page.leagues == QUEUE_PAGE => {
                sqlx::query!(
                    "UPDATE sets_to_queue SET after = $2 WHERE set_id = $1",
                    set.id,
                    page.last,
                )
                .execute(&mut *tx)
                .await?;
            }
            _ => {
                sqlx::query!("DELETE FROM sets_to_queue WHERE set_id = $1", set.id)
                    .execute(&mut *tx)
                    .await?;
                // Connections keep the plans they made while the queue was empty, which read all of
                // it for every entry; new statistics make them plan again.
                sqlx::query!("ANALYZE scoring_queue")
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Takes the league matchday that has been due longest, and puts it off: by 10 seconds, then
    /// twice as long each time, up to 15 minutes. Scoring it takes it off the queue; if that never
    /// happens, for whatever reason, it is due again.
    pub async fn take_queued_matchday(&self) -> Result<Option<QueuedMatchday>, Error> {
        let mut tx = self.write().begin().await?;
        let taken = sqlx::query_as!(
            QueuedMatchday,
            "WITH due AS MATERIALIZED (
                 SELECT league_season_id, matchday FROM scoring_queue
                 WHERE failure IS NULL AND due_at <= statement_timestamp()
                 ORDER BY due_at
                 LIMIT 1
                 FOR UPDATE SKIP LOCKED
             )
             UPDATE scoring_queue AS entry
             SET attempts = entry.attempts + 1,
                 due_at = statement_timestamp()
                          + make_interval(secs => least(10 * 2 ^ least(entry.attempts, 10), 900))
             FROM due JOIN league_seasons ON league_seasons.id = due.league_season_id
             WHERE entry.league_season_id = due.league_season_id AND entry.matchday = due.matchday
             RETURNING league_seasons.league_id, entry.league_season_id, entry.matchday,
                       entry.attempts",
        )
        .fetch_optional(&mut *tx)
        .await?;
        // Waiting for the disk here as well as for the run would halve what a worker scores, and
        // an entry whose taking a crash of the database forgets is due again anyway.
        sqlx::query!("SET LOCAL synchronous_commit = off")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(taken)
    }

    /// Scores a league matchday taken from the queue, unless it has a run or nothing to be scored
    /// with. The run, the standings and the end of the queue entry commit together, so taking the
    /// same entry twice leaves one run. An error leaves the entry to be taken again. `advance` says
    /// which rounds of a cup to write once the run is stored.
    pub async fn score_queued_matchday<F, G>(
        &self,
        queued: &QueuedMatchday,
        score: impl FnOnce(ScoringInputs) -> F,
        advance: impl Fn(CupToAdvance) -> G,
    ) -> Result<Processed, Error>
    where
        F: Future<Output = Result<Scored, Error>>,
        G: Future<Output = Result<Advanced, Error>>,
    {
        let QueuedMatchday {
            league_id,
            league_season_id,
            matchday,
            attempts,
        } = *queued;
        let mut tx = self.write().begin().await?;
        lock_all(&mut tx, &[league_id]).await?;
        if !lock_entry(&mut tx, league_season_id, matchday).await? {
            return Ok(Processed::Nothing);
        }
        let Some(current) = current(&mut *tx, league_season_id, matchday).await? else {
            return Ok(Processed::Nothing);
        };
        let processed = match (current.final_set_id, current.run) {
            (None, _) | (_, Some(_)) => {
                dequeue(&mut tx, league_season_id, matchday).await?;
                Processed::Nothing
            }
            (Some(_), None) if !current.started => {
                put_off(&mut tx, league_season_id, matchday, current.starts_at).await?;
                Processed::NotStarted
            }
            (Some(_), None) if attempts > MAX_ATTEMPTS => {
                let reason = format!("scoring it did not finish in {MAX_ATTEMPTS} attempts");
                fail(
                    &mut tx,
                    league_id,
                    (league_season_id, matchday),
                    &current,
                    &reason,
                )
                .await?;
                Processed::Failed(reason)
            }
            (Some(set_id), None) => {
                let new = NewRun {
                    league_id,
                    league_season_id,
                    matchday,
                    set_id,
                    requested_by: None,
                };
                match add_run(&mut tx, &new, &current, score, advance).await? {
                    Ok(run) => Processed::Scored(run),
                    Err(reason) => {
                        fail(
                            &mut tx,
                            league_id,
                            (league_season_id, matchday),
                            &current,
                            &reason,
                        )
                        .await?;
                        Processed::Failed(reason)
                    }
                }
            }
        };
        tx.commit().await?;
        Ok(processed)
    }

    /// Scores a league matchday now, with `set_id` as its fantavoti. Owner and admins. Asking
    /// again with nothing changed since the newest run answers that run, after giving the cups of
    /// the matchday the rounds they lack.
    #[expect(clippy::too_many_arguments, reason = "the path of the matchday")]
    pub async fn request_run<F, G>(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        league_season_id: Uuid,
        matchday: i16,
        set_id: Uuid,
        score: impl FnOnce(ScoringInputs) -> F,
        advance: impl Fn(CupToAdvance) -> G,
    ) -> Result<Result<Requested, Refusal>, Error>
    where
        F: Future<Output = Result<Scored, Error>>,
        G: Future<Output = Result<Advanced, Error>>,
    {
        let mut tx = self.write().begin().await?;
        let caller = lock_all(&mut tx, &[league_id])
            .await?
            .into_iter()
            .find(|member| member.account_id == Some(account_id));
        let caller = match permitted(caller, Role::runs_the_league) {
            Ok(caller) => caller,
            Err(refusal) => return Ok(Err(refusal)),
        };
        if !has_season(&mut tx, league_id, league_season_id).await? {
            return Ok(Err(Refusal::NotFound));
        }
        lock_entry(&mut tx, league_season_id, matchday).await?;
        let Some(current) = current(&mut *tx, league_season_id, matchday).await? else {
            return Ok(Ok(Requested::NoSuchMatchday));
        };
        if !current.started {
            return Ok(Ok(Requested::NotStarted));
        }
        if current.final_set_id != Some(set_id) {
            return Ok(Ok(Requested::AnotherSet(current.final_set_id)));
        }
        if let Some(run) = current.run
            && current.outdated(&run).is_empty()
            && current.starts_at == Some(run.deadline)
        {
            let cups = cups_to_advance(&mut tx, league_season_id, matchday, true).await?;
            let advanced = match advance_cups(&mut tx, league_season_id, cups, advance).await? {
                Ok(advanced) => advanced,
                Err(reason) => return Ok(Ok(Requested::Failed(reason))),
            };
            for competition_id in advanced {
                let change = Change::CompetitionChanged {
                    league_season_id,
                    competition_id,
                };
                record(&mut tx, league_id, &change).await?;
            }
            tx.commit().await?;
            return Ok(Ok(Requested::Scored(run)));
        }
        let new = NewRun {
            league_id,
            league_season_id,
            matchday,
            set_id,
            requested_by: Some(caller.id),
        };
        let requested = match add_run(&mut tx, &new, &current, score, advance).await? {
            Ok(run) => Requested::Scored(run),
            Err(reason) => {
                if current.run.is_none() {
                    fail(
                        &mut tx,
                        league_id,
                        (league_season_id, matchday),
                        &current,
                        &reason,
                    )
                    .await?;
                }
                Requested::Failed(reason)
            }
        };
        tx.commit().await?;
        Ok(Ok(requested))
    }

    /// The caller's membership of the league, when it plays the league season. The replica
    /// answers first, for the reads a matchday brings by the thousand; the primary only when it
    /// finds no such member, who may have just joined. Someone who has just left can read until
    /// the replica hears of it.
    pub async fn reader(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        league_season_id: Uuid,
    ) -> Result<Option<Uuid>, Error> {
        if let Some(member_id) =
            reader(self.read(), account_id, league_id, league_season_id).await?
        {
            return Ok(Some(member_id));
        }
        reader(self.write(), account_id, league_id, league_season_id).await
    }

    /// Where the league season stands with a matchday, with a page of its scores by team id, after
    /// `after`. `None` when the registry season has no such matchday. Reads the replica: a run
    /// only takes lineups once the matchday has started and shown them, so a replica yet to hear
    /// that the kick-off was put back shows nothing new.
    pub async fn league_matchday(
        &self,
        league_season_id: Uuid,
        matchday: i16,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Option<LeagueMatchday>, Error> {
        let pool = self.read();
        let Some(current) = current(pool, league_season_id, matchday).await? else {
            return Ok(None);
        };
        let state = if let Some(run) = current.run {
            let page = (league_season_id, matchday, run.version);
            MatchdayState::Scored {
                run,
                outdated: current.outdated(&run),
                scores: team_scores(pool, page, after, limit).await?,
            }
        } else if let Some(reason) = current.failure {
            MatchdayState::Failed(reason)
        } else if current.final_set_id.is_some() {
            MatchdayState::Queued
        } else {
            MatchdayState::NotScored
        };
        Ok(Some(LeagueMatchday {
            started: current.started,
            final_set_id: current.final_set_id,
            state,
        }))
    }

    /// One run of a league matchday, with a page of its scores by team id, after `after`. It never
    /// changes, so the replica answers when it has it, and the primary only when it lags.
    pub async fn scoring_run(
        &self,
        league_season_id: Uuid,
        matchday: i16,
        version: i32,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Option<ScoredMatchday>, Error> {
        let page = (league_season_id, matchday, version);
        if let Some(run) = scoring_run(self.read(), page, after, limit).await? {
            return Ok(Some(run));
        }
        scoring_run(self.write(), page, after, limit).await
    }

    /// Every team of the league season, highest total first and then by id, after the team
    /// `after`. A team no run has scored has zero. Reads the replica.
    pub async fn standings(
        &self,
        league_season_id: Uuid,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<Standing>, Error> {
        Ok(sqlx::query_as!(
            Standing,
            r#"SELECT teams.id AS team_id, coalesce(standings.total, 0) AS "total!",
                      coalesce(standings.matchdays, 0::smallint) AS "matchdays!"
               FROM teams
                    LEFT JOIN standings ON standings.league_season_id = teams.league_season_id
                                       AND standings.team_id = teams.id
               WHERE teams.league_season_id = $1
                 AND ($2::uuid IS NULL
                      OR (-coalesce(standings.total, 0), teams.id)
                         > (-coalesce((SELECT total FROM standings
                                       WHERE league_season_id = $1 AND team_id = $2), 0), $2))
               ORDER BY coalesce(standings.total, 0) DESC, teams.id
               LIMIT $3"#,
            league_season_id,
            after,
            limit,
        )
        .fetch_all(self.read())
        .await?)
    }
}

/// Queues the league season's matchdays from `from` on that have a final set and no run, and takes
/// the others off the queue, failures too. For when the publisher or the rules change. Holds the
/// publisher first, so a set it is sending either shows here or is queued after the caller commits.
pub(crate) async fn requeue(
    conn: &mut PgConnection,
    league_season_id: Uuid,
    from: i16,
) -> Result<(), Error> {
    sqlx::query!(
        "SELECT FROM publishers
         WHERE id = (SELECT publisher_id FROM league_seasons WHERE id = $1)
         FOR SHARE",
        league_season_id,
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        "DELETE FROM scoring_queue WHERE league_season_id = $1 AND matchday >= $2",
        league_season_id,
        from,
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        "INSERT INTO scoring_queue (league_season_id, matchday)
         SELECT season.id, matchdays.number
         FROM league_seasons AS season
              JOIN matchdays ON matchdays.season_id = season.season_id
              CROSS JOIN final_set_in_effect(season.id, matchdays.number)
         WHERE season.id = $1 AND matchdays.number >= $2
           AND NOT EXISTS (SELECT FROM scoring_runs
                           WHERE scoring_runs.league_season_id = season.id
                             AND scoring_runs.matchday = matchdays.number)
         ON CONFLICT DO NOTHING",
        league_season_id,
        from,
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// What scoring a league matchday now would start from, and its newest run.
struct Current {
    starts_at: Option<OffsetDateTime>,
    started: bool,
    rules_version: i32,
    final_set_id: Option<Uuid>,
    failure: Option<String>,
    run: Option<Run>,
    /// A team has a lineup for the matchday that `run` did not use.
    unused_lineups: bool,
}

impl Current {
    fn outdated(&self, run: &Run) -> Vec<Outdated> {
        [
            (
                self.final_set_id.is_some_and(|id| Some(id) != run.set_id),
                Outdated::Fantavoti,
            ),
            (self.unused_lineups, Outdated::Lineups),
            (self.rules_version != run.rules_version, Outdated::Rules),
        ]
        .into_iter()
        .filter_map(|(changed, what)| changed.then_some(what))
        .collect()
    }
}

async fn current(
    executor: impl PgExecutor<'_>,
    league_season_id: Uuid,
    matchday: i16,
) -> Result<Option<Current>, Error> {
    Ok(sqlx::query!(
        r#"SELECT starts.starts_at,
                  coalesce(starts.starts_at <= statement_timestamp(), false) AS "started!",
                  rules.version AS "rules_version!",
                  (SELECT id FROM final_set_in_effect(season.id, starts.number)) AS final_set_id,
                  queue.failure AS "failure?",
                  run.version AS "version?", run.set_id AS "set_id?",
                  run.rules_version AS "run_rules_version?", run.deadline AS "deadline?",
                  run.requested_by AS "requested_by?", run.scored_at AS "scored_at?",
                  EXISTS (SELECT FROM teams
                               JOIN lineups ON lineups.team_id = teams.id
                                           AND lineups.matchday = starts.number
                               LEFT JOIN team_scores AS scores
                                    ON scores.league_season_id = season.id
                                   AND scores.matchday = starts.number
                                   AND scores.version = run.version
                                   AND scores.team_id = teams.id
                                   AND scores.lineup_matchday = starts.number
                                   AND scores.lineup_version >= lineups.version
                          WHERE teams.league_season_id = season.id AND scores.team_id IS NULL
                         ) AS "unused_lineups!"
           FROM league_seasons AS season
                JOIN matchday_starts AS starts ON starts.season_id = season.season_id
                CROSS JOIN rules_in_effect(season.id, starts.number) AS rules
                LEFT JOIN scoring_queue AS queue ON queue.league_season_id = season.id
                                                AND queue.matchday = starts.number
                LEFT JOIN LATERAL (SELECT * FROM scoring_runs
                                   WHERE scoring_runs.league_season_id = season.id
                                     AND scoring_runs.matchday = starts.number
                                   ORDER BY scoring_runs.version DESC
                                   LIMIT 1) AS run ON true
           WHERE season.id = $1 AND starts.number = $2"#,
        league_season_id,
        matchday,
    )
    .fetch_optional(executor)
    .await?
    .map(|row| Current {
        starts_at: row.starts_at,
        started: row.started,
        rules_version: row.rules_version,
        final_set_id: row.final_set_id,
        failure: row.failure,
        unused_lineups: row.unused_lineups,
        run: (|| {
            Some(Run {
                version: row.version?,
                set_id: row.set_id,
                rules_version: row.run_rules_version?,
                deadline: row.deadline?,
                requested_by: row.requested_by,
                scored_at: row.scored_at?,
            })
        })(),
    }))
}

/// Holds the queue entry before anything is read, so a set that arrives later finds it either
/// gone or failed, and never clears a failure that is yet to be written. Returns whether the
/// matchday waits in the queue.
async fn lock_entry(
    conn: &mut PgConnection,
    league_season_id: Uuid,
    matchday: i16,
) -> Result<bool, Error> {
    Ok(sqlx::query!(
        r#"SELECT failure IS NULL AS "waits!" FROM scoring_queue
           WHERE league_season_id = $1 AND matchday = $2
           FOR UPDATE"#,
        league_season_id,
        matchday,
    )
    .fetch_optional(conn)
    .await?
    .is_some_and(|entry| entry.waits))
}

async fn dequeue(
    conn: &mut PgConnection,
    league_season_id: Uuid,
    matchday: i16,
) -> Result<(), Error> {
    sqlx::query!(
        "DELETE FROM scoring_queue WHERE league_season_id = $1 AND matchday = $2",
        league_season_id,
        matchday,
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Leaves the matchday in the queue until it starts. Looks again every hour, because it may be
/// brought forward.
async fn put_off(
    conn: &mut PgConnection,
    league_season_id: Uuid,
    matchday: i16,
    starts_at: Option<OffsetDateTime>,
) -> Result<(), Error> {
    sqlx::query!(
        "UPDATE scoring_queue
         SET attempts = 0,
             due_at = least($3::timestamptz, statement_timestamp() + interval '1 hour')
         WHERE league_season_id = $1 AND matchday = $2",
        league_season_id,
        matchday,
        starts_at,
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Gives the matchday up for `reason`, and records it unless that is what it showed already.
async fn fail(
    conn: &mut PgConnection,
    league_id: Uuid,
    (league_season_id, matchday): (Uuid, i16),
    current: &Current,
    reason: &str,
) -> Result<(), Error> {
    sqlx::query!(
        "INSERT INTO scoring_queue (league_season_id, matchday, failure) VALUES ($1, $2, $3)
         ON CONFLICT (league_season_id, matchday) DO UPDATE SET failure = excluded.failure",
        league_season_id,
        matchday,
        reason,
    )
    .execute(&mut *conn)
    .await?;
    if current.failure.as_deref() != Some(reason) {
        let change = Change::MatchdayFailed {
            league_season_id,
            matchday,
        };
        record(conn, league_id, &change).await?;
    }
    Ok(())
}

struct NewRun {
    league_id: Uuid,
    league_season_id: Uuid,
    matchday: i16,
    set_id: Uuid,
    requested_by: Option<Uuid>,
}

/// Scores the matchday, writes the run after `current`'s, the standings it leads to and the cup
/// stages that follow, and takes the matchday off the queue. The error is why the rules cannot
/// score it; then nothing is written.
async fn add_run<F, G>(
    conn: &mut PgConnection,
    new: &NewRun,
    current: &Current,
    score: impl FnOnce(ScoringInputs) -> F,
    advance: impl Fn(CupToAdvance) -> G,
) -> Result<Result<Run, String>, Error>
where
    F: Future<Output = Result<Scored, Error>>,
    G: Future<Output = Result<Advanced, Error>>,
{
    let &NewRun {
        league_id,
        league_season_id,
        matchday,
        ..
    } = new;
    let deadline = current.starts_at.ok_or(sqlx::Error::RowNotFound)?;
    let inputs = inputs(&mut *conn, new, current.rules_version, deadline).await?;
    let lineups: Vec<_> = inputs
        .teams
        .iter()
        .map(|team| {
            let lineup = team.lineup.as_ref();
            (
                team.team_id,
                lineup.map(|lineup| (lineup.matchday, lineup.version)),
            )
        })
        .collect();
    let matches = inputs.matches.clone().unwrap_or_default();
    let results = match score(inputs).await? {
        Ok(results) => results,
        Err(reason) => return Ok(Err(reason)),
    };
    if let Some(reason) = beyond_limits(&lineups, &matches, &results) {
        return Ok(Err(reason));
    }
    // Dropped when a cup cannot go on, while the caller still writes why.
    let mut tx = conn.begin().await?;
    let run = sqlx::query_as!(
        Run,
        "INSERT INTO scoring_runs (league_season_id, matchday, version, set_id, rules_version,
                                   deadline, requested_by, scored_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, statement_timestamp())
         RETURNING version, set_id, rules_version, deadline, requested_by, scored_at",
        league_season_id,
        matchday,
        current.run.map_or(1, |run| run.version + 1),
        new.set_id,
        current.rules_version,
        deadline,
        new.requested_by,
    )
    .fetch_one(&mut *tx)
    .await?;
    add_team_scores(&mut tx, new, run.version, &lineups, &results.teams).await?;
    add_match_results(&mut tx, run.version, &matches, &results.matches).await?;
    sqlx::query!(
        "INSERT INTO standings (league_season_id, team_id, total, matchdays)
         SELECT $1, scores.team_id, sum(scores.total), count(*)
         FROM (SELECT DISTINCT ON (matchday) matchday, version FROM scoring_runs
               WHERE league_season_id = $1
               ORDER BY matchday, version DESC) AS newest
              JOIN team_scores AS scores ON scores.league_season_id = $1
                                        AND scores.matchday = newest.matchday
                                        AND scores.version = newest.version
         GROUP BY scores.team_id
         ON CONFLICT (league_season_id, team_id)
             DO UPDATE SET total = excluded.total, matchdays = excluded.matchdays",
        league_season_id,
    )
    .execute(&mut *tx)
    .await?;
    dequeue(&mut tx, league_season_id, matchday).await?;
    let is_correction = current.run.is_some();
    let cups = cups_to_advance(&mut tx, league_season_id, matchday, is_correction).await?;
    if let Err(reason) = advance_cups(&mut tx, league_season_id, cups, advance).await? {
        return Ok(Err(reason));
    }
    let change = Change::MatchdayScored {
        league_season_id,
        matchday,
        version: run.version,
    };
    record(&mut tx, league_id, &change).await?;
    tx.commit().await?;
    Ok(Ok(run))
}

/// Why the results are not stored, when one is out of bounds.
fn beyond_limits(
    lineups: &[(Uuid, Option<(i16, i32)>)],
    matches: &[MatchToScore],
    results: &Results,
) -> Option<String> {
    let mut totals = lineups
        .iter()
        .zip(&results.teams)
        .flat_map(|(team, result)| {
            [Some(result.total), result.home_total]
                .into_iter()
                .flatten()
                .map(|total| (team.0, total))
        });
    if let Some((team_id, total)) =
        totals.find(|(_, total)| total.unsigned_abs() > MAX_TOTAL.unsigned_abs())
    {
        return Some(format!(
            "team {team_id}: the total {total} is beyond {MAX_TOTAL} hundredths"
        ));
    }
    beyond_goals(matches, &results.matches)
}

fn beyond_goals(matches: &[MatchToScore], results: &[MatchResult]) -> Option<String> {
    let mut goals = matches.iter().zip(results).flat_map(|(game, result)| {
        [
            (game.home_team_id, result.home_goals),
            (game.away_team_id, result.away_goals),
        ]
    });
    let (team_id, goals) = goals.find(|(_, goals)| !(0..=MAX_GOALS).contains(goals))?;
    Some(format!(
        "team {team_id}: {goals} goals in a match are beyond {MAX_GOALS}"
    ))
}

/// The cups with a round on the matchday, which was just scored, that may have a stage to write:
/// those with an empty round and no match left to play, or with `all` each of them.
async fn cups_to_advance(
    conn: &mut PgConnection,
    league_season_id: Uuid,
    matchday: i16,
    all: bool,
) -> Result<Vec<LeagueCompetition>, Error> {
    Ok(sqlx::query_as!(
        LeagueCompetition,
        r#"SELECT id, name, format::text AS "format!", created_at,
                  ARRAY(SELECT team_id FROM league_competition_teams
                        WHERE competition_id = cup.id
                        ORDER BY position) AS "team_ids!"
           FROM league_competitions AS cup
           WHERE league_season_id = $1 AND format->>'kind' = 'cup'
             AND EXISTS (SELECT FROM league_competition_rounds
                         WHERE competition_id = cup.id AND matchday = $2)
             AND ($3 OR (
                 EXISTS (SELECT FROM league_competition_rounds AS rounds
                         WHERE rounds.competition_id = cup.id
                           AND NOT EXISTS (SELECT FROM league_competition_matches AS matches
                                           WHERE matches.competition_id = cup.id
                                             AND matches.round = rounds.round))
                 AND NOT EXISTS (SELECT FROM league_competition_matches AS matches
                                 WHERE matches.competition_id = cup.id
                                   AND matches.away_team_id IS NOT NULL
                                   AND NOT EXISTS (
                                       SELECT FROM league_competition_results AS results
                                       WHERE results.competition_id = cup.id
                                         AND results.round = matches.round
                                         AND results.slot = matches.slot))))
           ORDER BY id"#,
        league_season_id,
        matchday,
        all,
    )
    .fetch_all(conn)
    .await?)
}

/// Writes the rounds that `advance` names for each of `cups`, and returns the cups that changed.
/// The error is why the rules cannot score one of those rounds; the caller then keeps nothing.
async fn advance_cups<G>(
    conn: &mut PgConnection,
    league_season_id: Uuid,
    cups: Vec<LeagueCompetition>,
    advance: impl Fn(CupToAdvance) -> G,
) -> Result<Result<Vec<Uuid>, String>, Error>
where
    G: Future<Output = Result<Advanced, Error>>,
{
    let mut advanced = Vec::new();
    for competition in cups {
        let LeagueCompetition { id, ref name, .. } = competition;
        let failed = |reason: String| Ok(Err(format!("cup {name}: {reason}")));
        let rounds = rounds(&mut *conn, league_season_id, id, None, i64::MAX).await?;
        let versions: HashMap<i16, i32> = rounds
            .iter()
            .filter_map(|round| Some((round.round, round.run.as_ref()?.version)))
            .collect();
        let rules = sqlx::query!(
            r#"SELECT version, document::text AS "document!" FROM league_rules
               WHERE league_season_id = $1 AND version = ANY($2)"#,
            league_season_id,
            &rounds
                .iter()
                .filter_map(|round| Some(round.run.as_ref()?.rules_version))
                .collect::<Vec<_>>(),
        )
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|rules| (rules.version, rules.document))
        .collect();
        let cup = CupToAdvance {
            competition: competition.clone(),
            rounds,
            rules,
        };
        let written = match advance(cup).await? {
            Ok(written) => written,
            Err(reason) => return failed(reason),
        };
        if written.is_empty() {
            continue;
        }
        let pairings: Vec<_> = written
            .iter()
            .map(|round| {
                let matches = round.matches.iter().map(|(pairing, _)| *pairing);
                (round.round, matches.collect())
            })
            .collect();
        replace_matches(&mut *conn, id, &pairings).await?;
        for RoundToWrite { round, matches } in written {
            let Some(version) = versions.get(&round) else {
                continue;
            };
            let (matches, results): (Vec<_>, Vec<_>) = (1..)
                .zip(matches)
                .filter_map(|(slot, (pairing, result))| {
                    let game = MatchToScore {
                        competition_id: id,
                        round,
                        slot,
                        home_team_id: pairing.home_team_id,
                        away_team_id: pairing.away_team_id?,
                    };
                    Some((game, result?))
                })
                .unzip();
            if let Some(reason) = beyond_goals(&matches, &results) {
                return failed(reason);
            }
            add_match_results(&mut *conn, *version, &matches, &results).await?;
        }
        advanced.push(id);
    }
    Ok(Ok(advanced))
}

async fn add_match_results(
    conn: &mut PgConnection,
    version: i32,
    matches: &[MatchToScore],
    results: &[MatchResult],
) -> Result<(), Error> {
    if matches.is_empty() {
        return Ok(());
    }
    let column = |value: fn(&MatchResult) -> i64| results.iter().map(value).collect::<Vec<_>>();
    sqlx::query!(
        "INSERT INTO league_competition_results (competition_id, round, slot, run_version,
                                                 home_goals, away_goals, home_points, away_points)
         SELECT competition_id, round, slot, $1, home_goals, away_goals, home_points, away_points
         FROM unnest($2::uuid[], $3::smallint[], $4::smallint[], $5::bigint[], $6::bigint[],
                     $7::bigint[], $8::bigint[])
              AS played (competition_id, round, slot, home_goals, away_goals, home_points,
                         away_points)",
        version,
        &matches
            .iter()
            .map(|game| game.competition_id)
            .collect::<Vec<_>>(),
        &matches.iter().map(|game| game.round).collect::<Vec<_>>(),
        &matches.iter().map(|game| game.slot).collect::<Vec<_>>(),
        &column(|result| result.home_goals),
        &column(|result| result.away_goals),
        &column(|result| i64::from(result.home_points)),
        &column(|result| i64::from(result.away_points)),
    )
    .execute(conn)
    .await?;
    Ok(())
}

async fn add_team_scores(
    conn: &mut PgConnection,
    new: &NewRun,
    version: i32,
    lineups: &[(Uuid, Option<(i16, i32)>)],
    results: &[TeamResult],
) -> Result<(), Error> {
    let mut team_ids = Vec::with_capacity(results.len());
    let mut totals = Vec::with_capacity(results.len());
    let mut home_totals = Vec::with_capacity(results.len());
    let mut matchdays = Vec::with_capacity(results.len());
    let mut versions = Vec::with_capacity(results.len());
    let mut places = Vec::with_capacity(results.len());
    let mut fielded = Vec::new();
    let mut fantavoti = Vec::new();
    for ((team_id, lineup), result) in lineups.iter().zip(results) {
        let counted = lineup.zip(result.fielded.as_ref());
        team_ids.push(*team_id);
        totals.push(result.total);
        home_totals.push(result.home_total);
        matchdays.push(counted.map(|((matchday, _), _)| matchday));
        versions.push(counted.map(|((_, version), _)| version));
        let own = counted.map_or(&[][..], |(_, fielded)| fielded);
        places.push(i32::try_from(own.len()).unwrap_or(i32::MAX));
        fielded.extend(
            own.iter()
                .map(|place| place.map(|(player_id, _)| player_id)),
        );
        fantavoti.extend(own.iter().map(|place| place.map(|(_, points)| points)));
    }
    // Postgres has no arrays of arrays of different lengths, so each team's places are a slice of
    // everyone's, which end where the running sum says.
    sqlx::query!(
        "INSERT INTO team_scores (league_season_id, matchday, version, team_id, lineup_matchday,
                                  lineup_version, fielded, fantavoti, total, home_total)
         SELECT $1, $2, $3, id, lineup_matchday, lineup_version,
                CASE WHEN lineup_version IS NOT NULL
                     THEN ($9::uuid[])[upto - places + 1 : upto] END,
                CASE WHEN lineup_version IS NOT NULL
                     THEN ($10::integer[])[upto - places + 1 : upto] END,
                total, home_total
         FROM (SELECT *, sum(places) OVER (ORDER BY nth)::integer AS upto
               FROM unnest($4::uuid[], $5::smallint[], $6::integer[], $7::integer[], $8::bigint[],
                           $11::bigint[])
                    WITH ORDINALITY
                    AS team (id, lineup_matchday, lineup_version, places, total, home_total,
                             nth)) AS team",
        new.league_season_id,
        new.matchday,
        version,
        &team_ids,
        &matchdays as &[Option<i16>],
        &versions as &[Option<i32>],
        &places,
        &totals,
        &fielded as &[Option<Uuid>],
        &fantavoti as &[Option<i32>],
        &home_totals as &[Option<i64>],
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// The teams, lineups, rosters, matches, rules and fantavoti of a run. The memberships are locked,
/// so no lineup, roster or competition changes between the statements.
async fn inputs(
    conn: &mut PgConnection,
    new: &NewRun,
    rules_version: i32,
    deadline: OffsetDateTime,
) -> Result<ScoringInputs, Error> {
    let set = fantavoti_set(&mut *conn, new.set_id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let rules = sqlx::query_scalar!(
        r#"SELECT document::text AS "document!" FROM league_rules
           WHERE league_season_id = $1 AND version = $2"#,
        new.league_season_id,
        rules_version,
    )
    .fetch_one(&mut *conn)
    .await?;
    let teams = sqlx::query!(
        r#"SELECT teams.id, lineup.matchday AS "matchday?", lineup.version AS "version?",
                  lineup.starters AS "starters?", lineup.bench AS "bench?"
           FROM teams
                LEFT JOIN LATERAL (
                    SELECT * FROM lineups
                    WHERE lineups.team_id = teams.id AND lineups.matchday <= $2
                      AND (lineups.matchday = $2 OR lineups.submitted_at < $3)
                    ORDER BY lineups.matchday DESC, lineups.version DESC
                    LIMIT 1
                ) AS lineup ON true
           WHERE teams.league_season_id = $1
           ORDER BY teams.id"#,
        new.league_season_id,
        new.matchday,
        deadline,
    )
    .fetch_all(&mut *conn)
    .await?;
    let named: Vec<Uuid> = teams
        .iter()
        .flat_map(|team| [&team.starters, &team.bench])
        .flatten()
        .flatten()
        .copied()
        .collect();
    // Of the times a team held a player, the last to begin by the deadline, or else the first
    // after it.
    let rosters: HashMap<(Uuid, Uuid), Candidate> = sqlx::query!(
        r#"SELECT DISTINCT ON (team_id, player_id) team_id, player_id, role AS "role: Position",
                  acquired_at <= $3 AND (released_at IS NULL OR released_at > $3) AS "held!"
           FROM roster_entries
           WHERE team_id = ANY($1) AND player_id = ANY($2)
           ORDER BY team_id, player_id, acquired_at > $3,
                    CASE WHEN acquired_at <= $3 THEN acquired_at END DESC, acquired_at"#,
        &teams.iter().map(|team| team.id).collect::<Vec<_>>(),
        &named,
        deadline,
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|entry| {
        let candidate = Candidate {
            player_id: entry.player_id,
            role: entry.role,
            held: entry.held,
        };
        ((entry.team_id, entry.player_id), candidate)
    })
    .collect();
    let candidates = |team_id: Uuid, players: Vec<Uuid>| {
        players
            .into_iter()
            .map(|player_id| rosters.get(&(team_id, player_id)).copied())
            .collect::<Option<Vec<_>>>()
            .ok_or(sqlx::Error::RowNotFound)
    };
    let teams = teams
        .into_iter()
        .map(|team| {
            let lineup = match (team.matchday, team.version, team.starters, team.bench) {
                (Some(matchday), Some(version), Some(starters), Some(bench)) => {
                    Some(LineupToScore {
                        matchday,
                        version,
                        starters: candidates(team.id, starters)?,
                        bench: candidates(team.id, bench)?,
                    })
                }
                _ => None,
            };
            Ok(TeamToScore {
                team_id: team.id,
                lineup,
            })
        })
        .collect::<Result<_, Error>>()?;
    Ok(ScoringInputs {
        matchday: new.matchday,
        rules,
        fantavoti: set.fantavoti.by_player,
        teams,
        matches: matches(conn, new.league_season_id, new.matchday).await?,
    })
}

async fn matches(
    conn: &mut PgConnection,
    league_season_id: Uuid,
    matchday: i16,
) -> Result<Option<Vec<MatchToScore>>, Error> {
    let rows = sqlx::query!(
        r#"SELECT rounds.competition_id, rounds.round, matches.slot AS "slot?",
                  matches.home_team_id AS "home_team_id?", matches.away_team_id AS "away_team_id?"
           FROM league_competitions AS competitions
                JOIN league_competition_rounds AS rounds ON rounds.competition_id = competitions.id
                LEFT JOIN league_competition_matches AS matches
                     ON matches.competition_id = rounds.competition_id
                    AND matches.round = rounds.round
           WHERE competitions.league_season_id = $1 AND rounds.matchday = $2
           ORDER BY rounds.competition_id, matches.slot"#,
        league_season_id,
        matchday,
    )
    .fetch_all(conn)
    .await?;
    Ok((!rows.is_empty()).then(|| {
        rows.into_iter()
            .filter_map(|row| {
                Some(MatchToScore {
                    competition_id: row.competition_id,
                    round: row.round,
                    slot: row.slot?,
                    home_team_id: row.home_team_id?,
                    away_team_id: row.away_team_id?,
                })
            })
            .collect()
    }))
}

async fn reader(
    pool: &PgPool,
    account_id: Uuid,
    league_id: Uuid,
    league_season_id: Uuid,
) -> Result<Option<Uuid>, Error> {
    Ok(sqlx::query_scalar!(
        "SELECT league_members.id
         FROM league_members JOIN league_seasons USING (league_id)
         WHERE league_members.account_id = $1 AND league_members.league_id = $2
           AND league_members.left_at IS NULL AND league_seasons.id = $3",
        account_id,
        league_id,
        league_season_id,
    )
    .fetch_optional(pool)
    .await?)
}

async fn scoring_run(
    pool: &PgPool,
    (league_season_id, matchday, version): (Uuid, i16, i32),
    after: Option<Uuid>,
    limit: i64,
) -> Result<Option<ScoredMatchday>, Error> {
    let Some(row) = sqlx::query!(
        r#"SELECT run.version, run.set_id, run.rules_version, run.deadline, run.requested_by,
                  run.scored_at,
                  coalesce(starts.starts_at <= statement_timestamp(), false) AS "started!"
           FROM scoring_runs AS run
                JOIN league_seasons ON league_seasons.id = run.league_season_id
                JOIN matchday_starts AS starts ON starts.season_id = league_seasons.season_id
                                              AND starts.number = run.matchday
           WHERE run.league_season_id = $1 AND run.matchday = $2 AND run.version = $3"#,
        league_season_id,
        matchday,
        version,
    )
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    Ok(Some(ScoredMatchday {
        run: Run {
            version: row.version,
            set_id: row.set_id,
            rules_version: row.rules_version,
            deadline: row.deadline,
            requested_by: row.requested_by,
            scored_at: row.scored_at,
        },
        started: row.started,
        scores: team_scores(pool, (league_season_id, matchday, version), after, limit).await?,
    }))
}

async fn team_scores(
    pool: &PgPool,
    (league_season_id, matchday, version): (Uuid, i16, i32),
    after: Option<Uuid>,
    limit: i64,
) -> Result<Vec<TeamScore>, Error> {
    Ok(sqlx::query!(
        r#"SELECT scores.team_id, teams.member_id, scores.total,
                  scores.lineup_matchday, scores.lineup_version, lineups.starters AS "starters?",
                  scores.fielded AS "fielded: Vec<Option<Uuid>>",
                  scores.fantavoti AS "fantavoti: Vec<Option<i32>>"
           FROM team_scores AS scores
                JOIN teams ON teams.id = scores.team_id
                LEFT JOIN lineups ON lineups.team_id = scores.team_id
                                 AND lineups.matchday = scores.lineup_matchday
                                 AND lineups.version = scores.lineup_version
           WHERE scores.league_season_id = $1 AND scores.matchday = $2 AND scores.version = $3
             AND ($4::uuid IS NULL OR scores.team_id > $4)
           ORDER BY scores.team_id
           LIMIT $5"#,
        league_season_id,
        matchday,
        version,
        after,
        limit,
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|row| TeamScore {
        team_id: row.team_id,
        member_id: row.member_id,
        total: row.total,
        lineup: (|| {
            Some(ScoredLineup {
                matchday: row.lineup_matchday?,
                version: row.lineup_version?,
                starters: row.starters?,
                fielded: row.fielded?,
                fantavoti: row.fantavoti?,
            })
        })(),
    })
    .collect())
}
