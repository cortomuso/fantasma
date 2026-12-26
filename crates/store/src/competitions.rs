use std::collections::HashMap;

use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::changes::{Change, record};
use crate::leagues::{is_owner, lock, lock_season, permitted};
use crate::{Db, Error, Refusal, Role};

/// The most competitions a league season may have.
pub const MAX_COMPETITIONS: i64 = 10;

/// Something a league season plays on its lineups besides the standings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeagueCompetition {
    pub id: Uuid,
    pub name: String,
    /// JSON text of a `fantasma_domain::Format`.
    pub format: String,
    /// Who takes part, in draw order.
    pub team_ids: Vec<Uuid>,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, Copy)]
pub struct NewCompetition<'a> {
    pub name: &'a str,
    /// JSON text of a `fantasma_domain::Format`.
    pub format: &'a str,
    /// Different teams, or `None` for every team of the league season.
    pub team_ids: Option<&'a [Uuid]>,
}

/// Who takes part in a competition, in draw order, and its rounds, the first being round 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draw {
    pub team_ids: Vec<Uuid>,
    pub rounds: Vec<NewRound>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRound {
    pub matchday: i16,
    pub matches: Vec<Pairing>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pairing {
    pub home_team_id: Uuid,
    /// `None` when the home team has a bye.
    pub away_team_id: Option<Uuid>,
}

/// What to change of a round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundChange {
    pub matchday: i16,
    /// `None` leaves the round its matches.
    pub matches: Option<Vec<Pairing>>,
}

/// The competition a change of a round is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changing {
    /// JSON text of a `fantasma_domain::Format`.
    pub format: String,
    /// Who takes part, in draw order.
    pub team_ids: Vec<Uuid>,
    /// The matchday of every round after the change, by number.
    pub matchdays: Vec<i16>,
}

/// Why a round cannot be on a matchday.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    /// The registry season has no such matchday.
    NoSuchMatchday(i16),
    /// It has started or has a run.
    Settled(i16),
}

/// What came of creating a competition. `E` is why its teams cannot play it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreatedCompetition<E> {
    Created(LeagueCompetition),
    NameInUse,
    /// The league season has [`MAX_COMPETITIONS`].
    TooMany,
    /// The league season has no such team.
    NoSuchTeam(Uuid),
    Unplayable(E),
    Unavailable(Unavailable),
}

/// What came of replacing a round. `E` is why the teams cannot play it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangedRound<E> {
    Changed {
        /// JSON text of a `fantasma_domain::Format`.
        format: String,
        /// Who takes part in the competition, in draw order.
        team_ids: Vec<Uuid>,
        round: CompetitionRound,
    },
    Unplayable(E),
    /// Another round of the competition is on this matchday.
    MatchdayInUse(i16),
    Unavailable(Unavailable),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompetitionRound {
    pub round: i16,
    pub matchday: i16,
    /// The newest run of the matchday.
    pub run: Option<RoundRun>,
    /// By slot. Empty when the format has none, and while a cup stage waits for its teams.
    pub matches: Vec<CompetitionMatch>,
}

/// What a run gave the teams of the league season.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundRun {
    pub version: i32,
    pub rules_version: i32,
    pub totals: HashMap<Uuid, Totals>,
}

/// In hundredths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Totals {
    pub total: i64,
    /// What the team counts for in a match at home.
    pub home_total: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompetitionMatch {
    /// Its number in the round, from 1.
    pub slot: i16,
    pub teams: Pairing,
    /// By the newest run of the matchday; `None` before the first.
    pub result: Option<ScoredMatch>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScoredMatch {
    pub run_version: i32,
    pub home: ScoredSide,
    pub away: ScoredSide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScoredSide {
    /// What the team counted for in the match, in hundredths.
    pub total: i64,
    pub goals: i32,
    /// Table points.
    pub points: i16,
}

/// A page of a competition's rounds, by number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompetitionRounds {
    /// JSON text of a `fantasma_domain::Format`.
    pub format: String,
    /// Who takes part in the competition, in draw order.
    pub team_ids: Vec<Uuid>,
    pub rounds: Vec<CompetitionRound>,
}

/// What a competition's table is made of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompetitionResults {
    /// JSON text of a `fantasma_domain::Format`.
    pub format: String,
    /// Who takes part in the competition, in draw order.
    pub team_ids: Vec<Uuid>,
    /// The rounds that count for the table, by number.
    pub rounds: Vec<CompetitionRound>,
    /// The rules document whose tie-breakers order the table: the one the newest run of the
    /// highest round with one used, and before any the league season's newest.
    pub rules: String,
}

impl Db {
    /// Creates a competition for a league season. Owner and admins. `draw` makes the rounds, given
    /// the teams that take part: those asked for in that order, or else all by id.
    pub async fn create_competition<E>(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        league_season_id: Uuid,
        new: NewCompetition<'_>,
        draw: impl FnOnce(Vec<Uuid>) -> Result<Draw, E>,
    ) -> Result<Result<CreatedCompetition<E>, Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let (caller, _) = lock(&mut tx, league_id, account_id, None).await?;
        if let Err(refusal) = permitted(caller, Role::runs_the_league) {
            return Ok(Err(refusal));
        }
        let Some(season_id) = lock_season(&mut tx, league_id, league_season_id).await? else {
            return Ok(Err(Refusal::NotFound));
        };
        let others = sqlx::query!(
            r#"SELECT count(*) AS "count!", coalesce(bool_or(name = $2), false) AS "name_in_use!"
               FROM league_competitions WHERE league_season_id = $1"#,
            league_season_id,
            new.name,
        )
        .fetch_one(&mut *tx)
        .await?;
        if others.name_in_use {
            return Ok(Ok(CreatedCompetition::NameInUse));
        }
        if others.count >= MAX_COMPETITIONS {
            return Ok(Ok(CreatedCompetition::TooMany));
        }
        let known = sqlx::query_scalar!(
            "SELECT id FROM teams
             WHERE league_season_id = $1 AND ($2::uuid[] IS NULL OR id = ANY($2))
             ORDER BY id",
            league_season_id,
            new.team_ids,
        )
        .fetch_all(&mut *tx)
        .await?;
        let team_ids = match new.team_ids {
            None => known,
            Some(asked) => {
                if let Some(id) = asked.iter().find(|id| known.binary_search(id).is_err()) {
                    return Ok(Ok(CreatedCompetition::NoSuchTeam(*id)));
                }
                asked.to_vec()
            }
        };
        let Draw { team_ids, rounds } = match draw(team_ids) {
            Ok(draw) => draw,
            Err(unplayable) => return Ok(Ok(CreatedCompetition::Unplayable(unplayable))),
        };
        let matchdays: Vec<i16> = rounds.iter().map(|round| round.matchday).collect();
        if let Some(unavailable) =
            unavailable(&mut tx, league_season_id, season_id, &matchdays).await?
        {
            return Ok(Ok(CreatedCompetition::Unavailable(unavailable)));
        }
        let created = sqlx::query!(
            r#"INSERT INTO league_competitions (league_season_id, name, format)
               VALUES ($1, $2, $3::text::jsonb)
               RETURNING id, name, format::text AS "format!", created_at"#,
            league_season_id,
            new.name,
            new.format,
        )
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query!(
            "INSERT INTO league_competition_teams (competition_id, team_id, position)
             SELECT $1, id, nth FROM unnest($2::uuid[]) WITH ORDINALITY AS team (id, nth)",
            created.id,
            &team_ids,
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query!(
            "INSERT INTO league_competition_rounds (competition_id, round, matchday)
             SELECT $1, nth, matchday
             FROM unnest($2::smallint[]) WITH ORDINALITY AS round (matchday, nth)",
            created.id,
            &matchdays,
        )
        .execute(&mut *tx)
        .await?;
        let matches: Vec<_> = (1..)
            .zip(rounds)
            .map(|(round, NewRound { matches, .. })| (round, matches))
            .collect();
        add_matches(&mut tx, created.id, &matches).await?;
        let competition = LeagueCompetition {
            id: created.id,
            name: created.name,
            format: created.format,
            team_ids,
            created_at: created.created_at,
        };
        let change = Change::CompetitionCreated {
            league_season_id,
            competition_id: competition.id,
        };
        record(&mut tx, league_id, &change).await?;
        tx.commit().await?;
        Ok(Ok(CreatedCompetition::Created(competition)))
    }

    /// Gives a round of a competition another matchday, and other matches if `new` has some. Owner
    /// and admins, while neither the old matchday nor the new one has started or has a run. `check`
    /// says whether the competition can have the round.
    #[expect(clippy::too_many_arguments, reason = "the path of the round")]
    pub async fn change_round<E>(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        league_season_id: Uuid,
        competition_id: Uuid,
        round: i16,
        new: RoundChange,
        check: impl FnOnce(&Changing, &RoundChange) -> Result<(), E>,
    ) -> Result<Result<ChangedRound<E>, Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let (caller, _) = lock(&mut tx, league_id, account_id, None).await?;
        if let Err(refusal) = permitted(caller, Role::runs_the_league) {
            return Ok(Err(refusal));
        }
        let Some(season_id) = lock_season(&mut tx, league_id, league_season_id).await? else {
            return Ok(Err(Refusal::NotFound));
        };
        let Some(old) = sqlx::query!(
            r#"SELECT rounds.matchday, league_competitions.format::text AS "format!",
                      ARRAY(SELECT CASE WHEN others.round = rounds.round THEN $4
                                        ELSE others.matchday END
                            FROM league_competition_rounds AS others
                            WHERE others.competition_id = rounds.competition_id
                            ORDER BY others.round) AS "matchdays!",
                      ARRAY(SELECT team_id FROM league_competition_teams AS teams
                            WHERE teams.competition_id = rounds.competition_id
                            ORDER BY position) AS "team_ids!"
               FROM league_competition_rounds AS rounds
                    JOIN league_competitions ON league_competitions.id = rounds.competition_id
               WHERE league_competitions.league_season_id = $1 AND rounds.competition_id = $2
                 AND rounds.round = $3"#,
            league_season_id,
            competition_id,
            round,
            new.matchday,
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(Err(Refusal::NotFound));
        };
        let changing = Changing {
            format: old.format,
            team_ids: old.team_ids,
            matchdays: old.matchdays,
        };
        if let Err(unplayable) = check(&changing, &new) {
            return Ok(Ok(ChangedRound::Unplayable(unplayable)));
        }
        let on_it = |matchday: &&i16| **matchday == new.matchday;
        if changing.matchdays.iter().filter(on_it).count() > 1 {
            return Ok(Ok(ChangedRound::MatchdayInUse(new.matchday)));
        }
        let matchdays = [old.matchday, new.matchday];
        if let Some(unavailable) =
            unavailable(&mut tx, league_season_id, season_id, &matchdays).await?
        {
            return Ok(Ok(ChangedRound::Unavailable(unavailable)));
        }
        sqlx::query!(
            "UPDATE league_competition_rounds SET matchday = $3
             WHERE competition_id = $1 AND round = $2",
            competition_id,
            round,
            new.matchday,
        )
        .execute(&mut *tx)
        .await?;
        if let Some(matches) = new.matches {
            replace_matches(&mut tx, competition_id, &[(round, matches)]).await?;
        }
        let mut changed = rounds(
            &mut tx,
            league_season_id,
            competition_id,
            Some(round - 1),
            1,
        )
        .await?;
        let changed = changed.pop().ok_or(sqlx::Error::RowNotFound)?;
        let change = Change::CompetitionChanged {
            league_season_id,
            competition_id,
        };
        record(&mut tx, league_id, &change).await?;
        tx.commit().await?;
        Ok(Ok(ChangedRound::Changed {
            format: changing.format,
            team_ids: changing.team_ids,
            round: changed,
        }))
    }

    /// Deletes a competition with its calendar and results. The owner and admins can until it has
    /// a result, and then only the owner.
    pub async fn delete_competition(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        league_season_id: Uuid,
        competition_id: Uuid,
    ) -> Result<Result<(), Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let (caller, _) = lock(&mut tx, league_id, account_id, None).await?;
        let caller = match permitted(caller, Role::runs_the_league) {
            Ok(caller) => caller,
            Err(refusal) => return Ok(Err(refusal)),
        };
        if lock_season(&mut tx, league_id, league_season_id)
            .await?
            .is_none()
        {
            return Ok(Err(Refusal::NotFound));
        }
        let Some(has_results) = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT FROM league_competition_results
                              WHERE competition_id = league_competitions.id) AS "has_results!"
               FROM league_competitions WHERE league_season_id = $1 AND id = $2"#,
            league_season_id,
            competition_id,
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(Err(Refusal::NotFound));
        };
        if has_results && !is_owner(caller.role) {
            return Ok(Err(Refusal::NotAllowed));
        }
        sqlx::query!(
            "DELETE FROM league_competitions WHERE id = $1",
            competition_id
        )
        .execute(&mut *tx)
        .await?;
        let change = Change::CompetitionDeleted {
            league_season_id,
            competition_id,
        };
        record(&mut tx, league_id, &change).await?;
        tx.commit().await?;
        Ok(Ok(()))
    }

    /// A page of the league season's competitions by id, after `after`. Reads the replica.
    pub async fn competitions(
        &self,
        league_season_id: Uuid,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<LeagueCompetition>, Error> {
        Ok(sqlx::query_as!(
            LeagueCompetition,
            r#"SELECT id, name, format::text AS "format!", created_at,
                      ARRAY(SELECT team_id FROM league_competition_teams
                            WHERE competition_id = league_competitions.id
                            ORDER BY position) AS "team_ids!"
               FROM league_competitions
               WHERE league_season_id = $1 AND ($2::uuid IS NULL OR id > $2)
               ORDER BY id
               LIMIT $3"#,
            league_season_id,
            after,
            limit,
        )
        .fetch_all(self.read())
        .await?)
    }

    /// The replica answers first, and the primary when it has no such competition, which may be
    /// new.
    pub async fn competition(
        &self,
        league_season_id: Uuid,
        competition_id: Uuid,
    ) -> Result<Option<LeagueCompetition>, Error> {
        Ok(self
            .find_competition(league_season_id, competition_id)
            .await?
            .map(|(competition, _)| competition))
    }

    /// A page of a competition's rounds by number, after `after`. `None` when the league season
    /// has no such competition.
    pub async fn competition_rounds(
        &self,
        league_season_id: Uuid,
        competition_id: Uuid,
        after: Option<i16>,
        limit: i64,
    ) -> Result<Option<CompetitionRounds>, Error> {
        let Some((competition, pool)) = self
            .find_competition(league_season_id, competition_id)
            .await?
        else {
            return Ok(None);
        };
        let mut conn = pool.acquire().await?;
        Ok(Some(CompetitionRounds {
            format: competition.format,
            team_ids: competition.team_ids,
            rounds: rounds(&mut conn, league_season_id, competition_id, after, limit).await?,
        }))
    }

    /// What the table of a competition is made of. `counted` says how many of its rounds count,
    /// the first ones, or `None` when it has no table. `None` also when the league season has no
    /// such competition.
    pub async fn competition_results(
        &self,
        league_season_id: Uuid,
        competition_id: Uuid,
        counted: impl FnOnce(&LeagueCompetition) -> Option<i64>,
    ) -> Result<Option<CompetitionResults>, Error> {
        let Some((competition, pool)) = self
            .find_competition(league_season_id, competition_id)
            .await?
        else {
            return Ok(None);
        };
        let Some(counted) = counted(&competition) else {
            return Ok(None);
        };
        let mut conn = pool.acquire().await?;
        let rounds = rounds(&mut conn, league_season_id, competition_id, None, counted).await?;
        let Some(rules) = sqlx::query_scalar!(
            r#"SELECT document::text AS "document!" FROM league_rules
               WHERE league_season_id = $1 AND ($2::integer IS NULL OR version = $2)
               ORDER BY version DESC
               LIMIT 1"#,
            league_season_id,
            rounds
                .iter()
                .rev()
                .find_map(|round| Some(round.run.as_ref()?.rules_version)),
        )
        .fetch_optional(&mut *conn)
        .await?
        else {
            return Ok(None);
        };
        Ok(Some(CompetitionResults {
            format: competition.format,
            team_ids: competition.team_ids,
            rounds,
            rules,
        }))
    }

    /// The competition and the pool that has it.
    async fn find_competition(
        &self,
        league_season_id: Uuid,
        competition_id: Uuid,
    ) -> Result<Option<(LeagueCompetition, &PgPool)>, Error> {
        for pool in [self.read(), self.write()] {
            if let Some(found) = competition(pool, league_season_id, competition_id).await? {
                return Ok(Some((found, pool)));
            }
        }
        Ok(None)
    }
}

async fn competition(
    pool: &PgPool,
    league_season_id: Uuid,
    competition_id: Uuid,
) -> Result<Option<LeagueCompetition>, Error> {
    Ok(sqlx::query_as!(
        LeagueCompetition,
        r#"SELECT id, name, format::text AS "format!", created_at,
                  ARRAY(SELECT team_id FROM league_competition_teams
                        WHERE competition_id = league_competitions.id
                        ORDER BY position) AS "team_ids!"
           FROM league_competitions WHERE league_season_id = $1 AND id = $2"#,
        league_season_id,
        competition_id,
    )
    .fetch_optional(pool)
    .await?)
}

/// The first of `matchdays` no round can be on, or leave.
async fn unavailable(
    conn: &mut PgConnection,
    league_season_id: Uuid,
    season_id: Uuid,
    matchdays: &[i16],
) -> Result<Option<Unavailable>, Error> {
    Ok(sqlx::query!(
        r#"SELECT wanted.number AS "number!", starts.number IS NOT NULL AS "exists!"
           FROM unnest($3::smallint[]) WITH ORDINALITY AS wanted (number, nth)
                LEFT JOIN matchday_starts AS starts ON starts.season_id = $2
                                                   AND starts.number = wanted.number
           WHERE starts.number IS NULL OR starts.starts_at <= statement_timestamp()
              OR EXISTS (SELECT FROM scoring_runs
                         WHERE league_season_id = $1 AND matchday = wanted.number)
           ORDER BY wanted.nth
           LIMIT 1"#,
        league_season_id,
        season_id,
        matchdays,
    )
    .fetch_optional(conn)
    .await?
    .map(|row| {
        if row.exists {
            Unavailable::Settled(row.number)
        } else {
            Unavailable::NoSuchMatchday(row.number)
        }
    }))
}

/// Gives each round these matches instead of those it has.
pub(crate) async fn replace_matches(
    conn: &mut PgConnection,
    competition_id: Uuid,
    rounds: &[(i16, Vec<Pairing>)],
) -> Result<(), Error> {
    sqlx::query!(
        "DELETE FROM league_competition_matches WHERE competition_id = $1 AND round = ANY($2)",
        competition_id,
        &rounds.iter().map(|(round, _)| *round).collect::<Vec<_>>(),
    )
    .execute(&mut *conn)
    .await?;
    add_matches(conn, competition_id, rounds).await
}

/// Adds the matches to their rounds, which have none, numbered in this order.
async fn add_matches(
    conn: &mut PgConnection,
    competition_id: Uuid,
    rounds: &[(i16, Vec<Pairing>)],
) -> Result<(), Error> {
    let matches: Vec<(i16, Pairing)> = rounds
        .iter()
        .flat_map(|(round, matches)| matches.iter().map(|pairing| (*round, *pairing)))
        .collect();
    sqlx::query!(
        "INSERT INTO league_competition_matches (competition_id, round, slot, home_team_id,
                                                 away_team_id)
         SELECT $1, round, row_number() OVER (PARTITION BY round ORDER BY nth), home, away
         FROM unnest($2::smallint[], $3::uuid[], $4::uuid[]) WITH ORDINALITY
              AS match (round, home, away, nth)",
        competition_id,
        &matches.iter().map(|(round, _)| *round).collect::<Vec<_>>(),
        &matches
            .iter()
            .map(|(_, pairing)| pairing.home_team_id)
            .collect::<Vec<_>>(),
        &matches
            .iter()
            .map(|(_, pairing)| pairing.away_team_id)
            .collect::<Vec<_>>() as &[Option<Uuid>],
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// The first `limit` rounds after `after`. The goals and the totals are two queries because
/// Postgres picks a slow order for one that joins them. A run never changes, so totals read by the
/// versions of the goals belong to them.
pub(crate) async fn rounds(
    conn: &mut PgConnection,
    league_season_id: Uuid,
    competition_id: Uuid,
    after: Option<i16>,
    limit: i64,
) -> Result<Vec<CompetitionRound>, Error> {
    let rows = sqlx::query!(
        r#"SELECT rounds.round, rounds.matchday, newest.version AS "version?",
                  newest.rules_version AS "rules_version?", matches.slot AS "slot?",
                  matches.home_team_id AS "home_team_id?", matches.away_team_id AS "away_team_id?",
                  results.home_goals AS "home_goals?", results.away_goals AS "away_goals?",
                  results.home_points AS "home_points?", results.away_points AS "away_points?"
           FROM (SELECT competition_id, round, matchday
                 FROM league_competition_rounds
                 WHERE competition_id = $2 AND ($3::smallint IS NULL OR round > $3)
                 ORDER BY round
                 LIMIT $4) AS rounds
                LEFT JOIN LATERAL (SELECT version, rules_version FROM scoring_runs
                                   WHERE scoring_runs.league_season_id = $1
                                     AND scoring_runs.matchday = rounds.matchday
                                   ORDER BY version DESC
                                   LIMIT 1) AS newest ON true
                LEFT JOIN league_competition_matches AS matches
                     ON matches.competition_id = rounds.competition_id
                    AND matches.round = rounds.round
                LEFT JOIN league_competition_results AS results
                     ON results.competition_id = matches.competition_id
                    AND results.round = matches.round AND results.slot = matches.slot
                    AND results.run_version = newest.version
           ORDER BY rounds.round, matches.slot"#,
        league_season_id,
        competition_id,
        after,
        limit,
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut runs: Vec<(i16, i32)> = rows
        .iter()
        .filter_map(|row| Some((row.matchday, row.version?)))
        .collect();
    runs.dedup();
    let mut totals = totals(conn, league_season_id, &runs).await?;
    let mut rounds: Vec<CompetitionRound> = Vec::new();
    for row in rows {
        if rounds.last().is_none_or(|last| last.round != row.round) {
            let run = row.version.zip(row.rules_version);
            rounds.push(CompetitionRound {
                round: row.round,
                matchday: row.matchday,
                run: run.map(|(version, rules_version)| RoundRun {
                    version,
                    rules_version,
                    totals: totals.remove(&row.matchday).unwrap_or_default(),
                }),
                matches: Vec::new(),
            });
        }
        let (Some(round), Some(slot), Some(home_team_id)) =
            (rounds.last_mut(), row.slot, row.home_team_id)
        else {
            continue;
        };
        let result = (|| {
            let run = round.run.as_ref()?;
            Some(ScoredMatch {
                run_version: run.version,
                home: ScoredSide {
                    total: run.totals.get(&home_team_id)?.home_total?,
                    goals: row.home_goals?,
                    points: row.home_points?,
                },
                away: ScoredSide {
                    total: run.totals.get(&row.away_team_id?)?.total,
                    goals: row.away_goals?,
                    points: row.away_points?,
                },
            })
        })();
        round.matches.push(CompetitionMatch {
            slot,
            teams: Pairing {
                home_team_id,
                away_team_id: row.away_team_id,
            },
            result,
        });
    }
    Ok(rounds)
}

/// Each team's totals in `runs`, which are matchdays and versions, by matchday.
async fn totals(
    conn: &mut PgConnection,
    league_season_id: Uuid,
    runs: &[(i16, i32)],
) -> Result<HashMap<i16, HashMap<Uuid, Totals>>, Error> {
    let mut totals: HashMap<i16, HashMap<Uuid, Totals>> = HashMap::new();
    for row in sqlx::query!(
        "SELECT scores.matchday, scores.team_id, scores.total, scores.home_total
         FROM unnest($2::smallint[], $3::integer[]) AS run (matchday, version)
              JOIN team_scores AS scores ON scores.league_season_id = $1
                                        AND scores.matchday = run.matchday
                                        AND scores.version = run.version",
        league_season_id,
        &runs
            .iter()
            .map(|(matchday, _)| *matchday)
            .collect::<Vec<_>>(),
        &runs.iter().map(|(_, version)| *version).collect::<Vec<_>>(),
    )
    .fetch_all(conn)
    .await?
    {
        totals.entry(row.matchday).or_default().insert(
            row.team_id,
            Totals {
                total: row.total,
                home_total: row.home_total,
            },
        );
    }
    Ok(totals)
}
