use sqlx::PgConnection;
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
    /// The member who plays the team.
    pub member_id: Uuid,
    /// The rules document the matchday is played under.
    pub rules: String,
    /// The matchday's newest lineup, or else the one the latest earlier matchday had when this one
    /// started.
    pub lineup: Option<LineupInPlay>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineupInPlay {
    pub lineup: LineupVersion,
    /// The rules document the lineup was judged under.
    pub rules: String,
    /// Its own matchday, or the one asked for, has started.
    pub started: bool,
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
        let row = sqlx::query!(
            r#"SELECT teams.member_id,
                      (SELECT document::text FROM league_rules
                       WHERE league_season_id = teams.league_season_id
                         AND effective_from_matchday <= starts.number
                       ORDER BY version DESC LIMIT 1) AS "matchday_rules!",
                      lineup.matchday AS "matchday?", lineup.version AS "version?",
                      lineup.starters AS "starters?", lineup.bench AS "bench?",
                      lineup.rules_version AS "rules_version?", lineup.late AS "late?",
                      lineup.submitted_by AS "submitted_by?",
                      lineup.submitted_at AS "submitted_at?", lineup.rules AS "rules?",
                      coalesce(least(starts.starts_at, lineup.starts_at) <= now(), false)
                          AS "started!"
               FROM teams JOIN league_seasons ON league_seasons.id = teams.league_season_id
                    JOIN matchday_starts AS starts ON starts.season_id = league_seasons.season_id
                    LEFT JOIN LATERAL (
                        SELECT lineups.*, league_rules.document::text AS rules, own.starts_at
                        FROM lineups
                             JOIN league_rules
                               ON league_rules.league_season_id = teams.league_season_id
                              AND league_rules.version = lineups.rules_version
                             JOIN matchday_starts AS own
                               ON own.season_id = league_seasons.season_id
                              AND own.number = lineups.matchday
                        WHERE lineups.team_id = teams.id
                          AND lineups.matchday <= starts.number
                          AND (lineups.matchday = starts.number OR starts.starts_at IS NULL
                               OR lineups.submitted_at < starts.starts_at)
                        ORDER BY lineups.matchday DESC, lineups.version DESC
                        LIMIT 1
                    ) AS lineup ON true
               WHERE teams.league_season_id = $1 AND teams.id = $2 AND starts.number = $3"#,
            league_season_id,
            team_id,
            matchday,
        )
        .fetch_optional(self.write())
        .await?;
        Ok(row.map(|row| MatchdayLineup {
            member_id: row.member_id,
            rules: row.matchday_rules,
            lineup: (|| {
                Some(LineupInPlay {
                    lineup: LineupVersion {
                        matchday: row.matchday?,
                        version: row.version?,
                        starters: row.starters?,
                        bench: row.bench?,
                        rules_version: row.rules_version?,
                        late: row.late?,
                        submitted_by: row.submitted_by?,
                        submitted_at: row.submitted_at?,
                    },
                    rules: row.rules?,
                    started: row.started,
                })
            })(),
        }))
    }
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
