use std::sync::Arc;

use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::leagues::{Locked, lock_with_teams};
use crate::{Db, Error, Position, Refusal};

/// The players a team sends out for a matchday.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub matchday: i16,
    /// In any order.
    pub starters: Vec<Uuid>,
    /// In the order they come on.
    pub bench: Vec<Uuid>,
}

/// One version of a team's lineup for a matchday.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineupVersion {
    pub matchday: i16,
    pub version: i32,
    /// Ordered by id.
    pub starters: Vec<Uuid>,
    /// In the order they come on.
    pub bench: Vec<Uuid>,
    /// The version of the league season's rules it was judged under, which also sets who sees it.
    pub rules_version: i32,
    /// Submitted once the matchday had started.
    pub late: bool,
    /// The member who submitted it, not always the one who plays the team.
    pub submitted_by: Uuid,
    pub submitted_at: OffsetDateTime,
}

/// What came of submitting a lineup; only `Submitted` may have written anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Submitted<E> {
    /// The team's lineup for the matchday: a new version, or the current one when it was already
    /// this selection.
    Submitted(LineupVersion),
    /// The lineup check turned it down.
    Refused(E),
    /// The registry season has no such matchday.
    NoSuchMatchday,
    /// The matchday has started, and the caller does not run the league.
    Started,
}

/// What a team has for a matchday, before the rules say who sees it and whether a lineup from an
/// earlier matchday counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchdayLineup {
    pub team_id: Uuid,
    /// The member who plays the team.
    pub member_id: Uuid,
    /// The version of the rules the matchday is played under.
    pub rules_version: i32,
    /// That version's document.
    pub rules: Arc<str>,
    /// The matchday's newest lineup, or else the one the latest earlier matchday had when this one
    /// started.
    pub lineup: Option<JudgedLineup>,
}

/// A lineup and what decides who sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JudgedLineup {
    pub lineup: LineupVersion,
    /// The rules document the lineup was judged under.
    pub rules: String,
    /// Its own matchday, or the one asked for, has started.
    pub started: bool,
}

/// Versions of a team's lineup for a matchday.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineupVersions {
    /// The member who plays the team.
    pub member_id: Uuid,
    /// Oldest first.
    pub versions: Vec<JudgedLineup>,
}

impl Db {
    /// Submits a team's lineup for a matchday, as its next version. The member who plays the team
    /// may until the matchday starts; the owner and admins may for any team, before or after.
    /// While the team stays locked, `check` judges it from the rules document the matchday is
    /// played under and the players the team held when the matchday started, or holds now if it
    /// has not.
    pub async fn submit_lineup<E>(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        league_season_id: Uuid,
        team_id: Uuid,
        selection: Selection,
        check: impl FnOnce(&str, &[(Uuid, Position)]) -> Result<(), E>,
    ) -> Result<Result<Submitted<E>, Refusal>, Error> {
        let Selection {
            matchday,
            mut starters,
            bench,
        } = selection;
        starters.sort_unstable();
        let mut tx = self.write().begin().await?;
        let caller =
            match lock_team(&mut tx, account_id, league_id, league_season_id, team_id).await? {
                Ok(caller) => caller,
                Err(refusal) => return Ok(Err(refusal)),
            };
        // A statement of its own, so its time is after any wait for the locks above.
        let Some(due) = sqlx::query!(
            r#"SELECT statement_timestamp() AS "now!",
                      least(statement_timestamp(), starts.starts_at) AS "held_at!",
                      coalesce(starts.starts_at <= statement_timestamp(), false) AS "started!",
                      rules.version AS rules_version, rules.document::text AS "rules!"
               FROM league_seasons
                    JOIN matchday_starts AS starts ON starts.season_id = league_seasons.season_id
                    CROSS JOIN LATERAL (
                        SELECT version, document FROM league_rules
                        WHERE league_season_id = league_seasons.id
                          AND effective_from_matchday <= starts.number
                        ORDER BY version DESC LIMIT 1
                    ) AS rules
               WHERE league_seasons.id = $1 AND starts.number = $2"#,
            league_season_id,
            matchday,
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(Ok(Submitted::NoSuchMatchday));
        };
        if due.started && !caller.role.runs_the_league() {
            return Ok(Ok(Submitted::Started));
        }
        let current = sqlx::query_as!(
            LineupVersion,
            "SELECT matchday, version, starters, bench, rules_version, late, submitted_by,
                    submitted_at
             FROM lineups WHERE team_id = $1 AND matchday = $2
             ORDER BY version DESC LIMIT 1",
            team_id,
            matchday,
        )
        .fetch_optional(&mut *tx)
        .await?;
        let version = match current {
            Some(current) if current.starters == starters && current.bench == bench => {
                return Ok(Ok(Submitted::Submitted(current)));
            }
            Some(current) => current.version + 1,
            None => 1,
        };
        let held = held_at(&mut tx, team_id, due.held_at).await?;
        if let Err(refused) = check(&due.rules, &held) {
            return Ok(Ok(Submitted::Refused(refused)));
        }
        let lineup = sqlx::query_as!(
            LineupVersion,
            "INSERT INTO lineups (team_id, matchday, version, starters, bench, rules_version, late,
                                  submitted_by, submitted_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             RETURNING matchday, version, starters, bench, rules_version, late, submitted_by,
                       submitted_at",
            team_id,
            matchday,
            version,
            &starters,
            &bench,
            due.rules_version,
            due.started,
            caller.id,
            due.now,
        )
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Ok(Submitted::Submitted(lineup)))
    }

    /// What `team_id` has for a matchday. `None` when the league season has no such team, or its
    /// registry season no such matchday.
    /// Reads the primary: a manager looks here right after submitting.
    pub async fn matchday_lineup(
        &self,
        league_season_id: Uuid,
        team_id: Uuid,
        matchday: i16,
    ) -> Result<Option<MatchdayLineup>, Error> {
        let Some(due) = self.due(league_season_id, matchday).await? else {
            return Ok(None);
        };
        let mut found =
            matchday_lineups(self.write(), &due, league_season_id, Some(team_id), None, 1).await?;
        Ok(found.pop())
    }

    /// What each team has for a matchday, by team id, starting after `after`. `None` when the
    /// registry season has no such matchday.
    /// Reads the replica, but takes the deadlines from the primary, because a replica that has yet
    /// to hear that a kick-off was put back would show lineups that are still hidden.
    pub async fn matchday_lineups(
        &self,
        league_season_id: Uuid,
        matchday: i16,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Option<Vec<MatchdayLineup>>, Error> {
        let Some(due) = self.due(league_season_id, matchday).await? else {
            return Ok(None);
        };
        matchday_lineups(self.read(), &due, league_season_id, None, after, limit)
            .await
            .map(Some)
    }

    /// The versions of a team's lineup for a matchday, starting after `after`. `None` when the
    /// league season has no such team, or its registry season no such matchday.
    /// Reads the primary, as [`Db::matchday_lineup`] does.
    pub async fn lineup_versions(
        &self,
        league_season_id: Uuid,
        team_id: Uuid,
        matchday: i16,
        after: Option<i32>,
        limit: i64,
    ) -> Result<Option<LineupVersions>, Error> {
        let Some(team) = sqlx::query!(
            r#"SELECT teams.member_id, coalesce(starts.starts_at <= now(), false) AS "started!"
               FROM teams JOIN league_seasons ON league_seasons.id = teams.league_season_id
                    JOIN matchday_starts AS starts ON starts.season_id = league_seasons.season_id
               WHERE teams.league_season_id = $1 AND teams.id = $2 AND starts.number = $3"#,
            league_season_id,
            team_id,
            matchday,
        )
        .fetch_optional(self.write())
        .await?
        else {
            return Ok(None);
        };
        let rows = sqlx::query!(
            r#"SELECT lineups.*, league_rules.document::text AS "rules!"
               FROM lineups
                    JOIN league_rules ON league_rules.league_season_id = $1
                                     AND league_rules.version = lineups.rules_version
               WHERE lineups.team_id = $2 AND lineups.matchday = $3
                 AND ($4::integer IS NULL OR lineups.version > $4)
               ORDER BY lineups.version
               LIMIT $5"#,
            league_season_id,
            team_id,
            matchday,
            after,
            limit,
        )
        .fetch_all(self.write())
        .await?;
        Ok(Some(LineupVersions {
            member_id: team.member_id,
            versions: rows
                .into_iter()
                .map(|row| JudgedLineup {
                    lineup: LineupVersion {
                        matchday: row.matchday,
                        version: row.version,
                        starters: row.starters,
                        bench: row.bench,
                        rules_version: row.rules_version,
                        late: row.late,
                        submitted_by: row.submitted_by,
                        submitted_at: row.submitted_at,
                    },
                    rules: row.rules,
                    started: team.started,
                })
                .collect(),
        }))
    }

    async fn due(&self, league_season_id: Uuid, matchday: i16) -> Result<Option<Due>, Error> {
        Ok(sqlx::query_as!(
            Due,
            r#"SELECT starts.number AS "matchday!", starts.starts_at,
                      CASE WHEN starts.starts_at <= now() THEN ARRAY[starts.number]
                           ELSE ARRAY(SELECT number FROM matchday_starts
                                      WHERE season_id = league_seasons.season_id
                                        AND number < starts.number AND starts_at <= now())
                      END AS "started!: Vec<i16>",
                      rules.version AS rules_version, rules.document::text AS "rules!: String"
               FROM league_seasons
                    JOIN matchday_starts AS starts ON starts.season_id = league_seasons.season_id
                    CROSS JOIN LATERAL (
                        SELECT version, document FROM league_rules
                        WHERE league_season_id = league_seasons.id
                          AND effective_from_matchday <= starts.number
                        ORDER BY version DESC LIMIT 1
                    ) AS rules
               WHERE league_seasons.id = $1 AND starts.number = $2"#,
            league_season_id,
            matchday,
        )
        .fetch_optional(self.write())
        .await?)
    }
}

/// When a matchday's lineups are due, and the rules it is played under.
struct Due {
    matchday: i16,
    starts_at: Option<OffsetDateTime>,
    /// Only this matchday once it has started, which shows every lineup. Until then, the earlier
    /// ones that have.
    started: Vec<i16>,
    rules_version: i32,
    rules: String,
}

/// What `team_id`, or else each team after `after`, has for the matchday `due` is about.
async fn matchday_lineups(
    pool: &PgPool,
    due: &Due,
    league_season_id: Uuid,
    team_id: Option<Uuid>,
    after: Option<Uuid>,
    limit: i64,
) -> Result<Vec<MatchdayLineup>, Error> {
    let rows = sqlx::query!(
        r#"SELECT page.id, page.member_id,
                  lineup.matchday AS "matchday?", lineup.version AS "version?",
                  lineup.starters AS "starters?", lineup.bench AS "bench?",
                  lineup.rules_version AS "rules_version?", lineup.late AS "late?",
                  lineup.submitted_by AS "submitted_by?", lineup.submitted_at AS "submitted_at?",
                  lineup.rules AS "rules?"
           FROM (
                    SELECT id, member_id FROM teams
                    WHERE league_season_id = $1 AND ($2::uuid IS NULL OR id = $2)
                      AND ($3::uuid IS NULL OR id > $3)
                    ORDER BY id
                    LIMIT $4
                ) AS page
                LEFT JOIN LATERAL (
                    SELECT lineups.*, league_rules.document::text AS rules
                    FROM lineups
                         JOIN league_rules ON league_rules.league_season_id = $1
                                          AND league_rules.version = lineups.rules_version
                    WHERE lineups.team_id = page.id AND lineups.matchday <= $5
                      AND (lineups.matchday = $5 OR $6::timestamptz IS NULL
                           OR lineups.submitted_at < $6)
                    ORDER BY lineups.matchday DESC, lineups.version DESC
                    LIMIT 1
                ) AS lineup ON true
           ORDER BY page.id"#,
        league_season_id,
        team_id,
        after,
        limit,
        due.matchday,
        due.starts_at,
    )
    .fetch_all(pool)
    .await?;
    let rules: Arc<str> = due.rules.as_str().into();
    Ok(rows
        .into_iter()
        .map(|row| MatchdayLineup {
            team_id: row.id,
            member_id: row.member_id,
            rules_version: due.rules_version,
            rules: Arc::clone(&rules),
            lineup: (|| {
                let matchday = row.matchday?;
                Some(JudgedLineup {
                    lineup: LineupVersion {
                        matchday,
                        version: row.version?,
                        starters: row.starters?,
                        bench: row.bench?,
                        rules_version: row.rules_version?,
                        late: row.late?,
                        submitted_by: row.submitted_by?,
                        submitted_at: row.submitted_at?,
                    },
                    rules: row.rules?,
                    started: due.started.contains(&due.matchday) || due.started.contains(&matchday),
                })
            })(),
        })
        .collect())
}

/// Locks the caller's and the team's memberships, then the team. Returns the caller, when they
/// may submit the team's lineups.
async fn lock_team(
    connection: &mut PgConnection,
    account_id: Uuid,
    league_id: Uuid,
    league_season_id: Uuid,
    team_id: Uuid,
) -> Result<Result<Locked, Refusal>, Error> {
    let Some(caller) = lock_with_teams(&mut *connection, league_id, account_id, &[team_id]).await?
    else {
        return Ok(Err(Refusal::NotMember));
    };
    let Some(team) = sqlx::query!(
        r#"SELECT teams.member_id, league_members.left_at IS NOT NULL AS "frozen!"
           FROM teams JOIN league_seasons ON league_seasons.id = teams.league_season_id
                JOIN league_members ON league_members.id = teams.member_id
           WHERE teams.id = $1 AND teams.league_season_id = $2
             AND league_seasons.league_id = $3
           FOR UPDATE OF teams"#,
        team_id,
        league_season_id,
        league_id,
    )
    .fetch_optional(connection)
    .await?
    else {
        return Ok(Err(Refusal::NotFound));
    };
    if caller.id != team.member_id && !caller.role.runs_the_league() {
        return Ok(Err(Refusal::NotAllowed));
    }
    if team.frozen {
        return Ok(Err(Refusal::Frozen(team_id)));
    }
    Ok(Ok(caller))
}

/// The players a team held at an instant, with their roster roles.
async fn held_at(
    connection: &mut PgConnection,
    team_id: Uuid,
    at: OffsetDateTime,
) -> Result<Vec<(Uuid, Position)>, Error> {
    let entries = sqlx::query!(
        r#"SELECT player_id, role AS "role: Position" FROM roster_entries
           WHERE team_id = $1 AND acquired_at <= $2 AND (released_at IS NULL OR released_at > $2)"#,
        team_id,
        at,
    )
    .fetch_all(connection)
    .await?;
    Ok(entries
        .into_iter()
        .map(|entry| (entry.player_id, entry.role))
        .collect())
}
