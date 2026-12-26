use sqlx::PgConnection;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::changes::{Change, record};
use crate::fantavoti::{lock_account, publishers};
use crate::leagues::lock_to_delete;
use crate::teams::release_departed;
use crate::{Account, Db, Error, Grant, LineupVersion, Passkey, Publisher, Role, Run, TokenHash};

/// What a membership is called once its account is deleted.
pub const DELETED_MEMBER: &str = "Deleted user";

/// What a publisher is called once its account is deleted.
pub const DELETED_PUBLISHER: &str = "Deleted publisher";

/// Everything Fantasma keeps about an account, read from one snapshot. Secrets are left out:
/// sessions, tokens and links are stored only as hashes, and those are not the user's data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountData {
    pub account: Account,
    pub sessions: Vec<SessionRecord>,
    pub passkeys: Vec<Passkey>,
    pub grants: Vec<Grant>,
    pub refresh_tokens: Vec<RefreshRecord>,
    /// Every league membership, past ones too, oldest first.
    pub memberships: Vec<MembershipRecord>,
    /// Every team of those memberships, oldest first.
    pub teams: Vec<TeamRecord>,
    /// Every lineup version submitted under those memberships, for whichever team, oldest first.
    pub lineups: Vec<LineupRecord>,
    /// Every run asked for under those memberships, oldest first.
    pub scoring_runs: Vec<ScoringRunRecord>,
    /// What every run gave those teams, oldest first.
    pub team_scores: Vec<TeamScoreRecord>,
    /// What every run gave those teams in their matches, by competition, round and run.
    pub match_results: Vec<MatchResultRecord>,
    /// What every run of a matchday gave the account's teams in a Formula 1, by competition, round
    /// and run.
    pub formula_one_placings: Vec<FormulaOnePlacingRecord>,
    /// Oldest first.
    pub publishers: Vec<Publisher>,
    /// Every set of fantavoti those publishers sent, oldest first.
    pub fantavoti_sets: Vec<FantavotiSetRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MembershipRecord {
    pub league_id: Uuid,
    pub league_name: String,
    pub member_id: Uuid,
    pub display_name: String,
    pub role: Role,
    pub joined_at: OffsetDateTime,
    pub left_at: Option<OffsetDateTime>,
    /// When the account brought the league from another server, if it did.
    pub imported_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamRecord {
    pub team_id: Uuid,
    pub league_id: Uuid,
    pub league_season_id: Uuid,
    pub name: String,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineupRecord {
    pub team_id: Uuid,
    pub league_id: Uuid,
    pub league_season_id: Uuid,
    pub lineup: LineupVersion,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScoringRunRecord {
    pub league_id: Uuid,
    pub league_season_id: Uuid,
    pub matchday: i16,
    pub run: Run,
}

/// A [`TeamScore`](crate::TeamScore) without who counted, which the lineup and the set tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamScoreRecord {
    pub team_id: Uuid,
    pub matchday: i16,
    pub run_version: i32,
    /// `None` for a run imported with the league.
    pub fantavoti_set_id: Option<Uuid>,
    /// The matchday and the version of the lineup that counted.
    pub lineup: Option<(i16, i32)>,
    /// In hundredths.
    pub total: i64,
    /// What the team counted for in a match at home, in hundredths. `None` when no competition had a
    /// round on the matchday.
    pub home_total: Option<i64>,
    pub scored_at: OffsetDateTime,
}

/// What a run gave a team in one of its matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchResultRecord {
    pub team_id: Uuid,
    pub competition_id: Uuid,
    pub competition_name: String,
    pub round: i16,
    pub matchday: i16,
    pub run_version: i32,
    pub at_home: bool,
    pub goals_for: i32,
    pub goals_against: i32,
    /// Table points.
    pub points: i16,
}

/// Where a run placed a team in a Formula 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormulaOnePlacingRecord {
    pub team_id: Uuid,
    pub competition_id: Uuid,
    pub competition_name: String,
    pub round: i16,
    pub matchday: i16,
    pub run_version: i32,
    pub rank: i64,
    pub points: i32,
    /// In hundredths.
    pub total: i64,
}

/// A [`FantavotiSet`](crate::FantavotiSet) without the fantavoti, which run to hundreds a set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FantavotiSetRecord {
    pub id: Uuid,
    pub publisher_id: Uuid,
    pub season_id: Uuid,
    pub matchday: i16,
    pub formula: String,
    pub version: i32,
    pub r#final: bool,
    pub published_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub created_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
}

/// An application's standing access: one refresh token family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshRecord {
    pub client_id: Uuid,
    pub client_name: String,
    pub scope: String,
    pub created_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
}

impl Db {
    /// All of `account_id`'s data, or `None` when there is no such account. Reads the primary in
    /// one repeatable-read transaction so the parts agree with each other.
    pub async fn account_data(&self, account_id: Uuid) -> Result<Option<AccountData>, Error> {
        let mut tx = self.write().begin().await?;
        sqlx::query!("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        let Some(account) = sqlx::query_as!(
            Account,
            "SELECT id, email, created_at FROM accounts WHERE id = $1",
            account_id
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let sessions = sqlx::query_as!(
            SessionRecord,
            "SELECT created_at, expires_at FROM sessions
             WHERE account_id = $1 AND expires_at > now() ORDER BY created_at",
            account_id
        )
        .fetch_all(&mut *tx)
        .await?;
        let passkeys = sqlx::query_as!(
            Passkey,
            "SELECT id, name, credential_id, created_at, last_used_at
             FROM passkeys WHERE account_id = $1 ORDER BY id",
            account_id,
        )
        .fetch_all(&mut *tx)
        .await?;
        let grants = sqlx::query_as!(
            Grant,
            "SELECT grants.client_id, clients.name AS client_name, grants.scopes,
                    grants.created_at, grants.updated_at
             FROM grants JOIN clients ON clients.id = grants.client_id
             WHERE grants.account_id = $1 ORDER BY grants.client_id",
            account_id,
        )
        .fetch_all(&mut *tx)
        .await?;
        let refresh_tokens = sqlx::query_as!(
            RefreshRecord,
            "SELECT refresh_tokens.client_id, clients.name AS client_name, refresh_tokens.scope,
                    refresh_tokens.created_at, refresh_tokens.expires_at
             FROM refresh_tokens JOIN clients ON clients.id = refresh_tokens.client_id
             WHERE refresh_tokens.account_id = $1 AND refresh_tokens.expires_at > now()
             ORDER BY refresh_tokens.created_at",
            account_id,
        )
        .fetch_all(&mut *tx)
        .await?;
        let memberships = sqlx::query_as!(
            MembershipRecord,
            r#"SELECT leagues.id AS league_id, leagues.name AS league_name,
                      league_members.id AS member_id, league_members.display_name,
                      league_members.role AS "role: Role", league_members.joined_at,
                      league_members.left_at, imports.imported_at AS "imported_at?"
               FROM league_members JOIN leagues ON leagues.id = league_members.league_id
                    LEFT JOIN league_imports AS imports
                        ON imports.league_id = leagues.id AND imports.account_id = $1
               WHERE league_members.account_id = $1
               ORDER BY league_members.joined_at, league_members.id"#,
            account_id,
        )
        .fetch_all(&mut *tx)
        .await?;
        let teams = teams(&mut tx, account_id).await?;
        let lineups = submitted_lineups(&mut tx, account_id).await?;
        let scoring_runs = requested_runs(&mut tx, account_id).await?;
        let team_scores = team_scores(&mut tx, account_id).await?;
        let match_results = match_results(&mut tx, account_id).await?;
        let formula_one_placings = formula_one_placings(&mut tx, account_id).await?;
        let publishers = publishers(&mut tx, account_id).await?;
        let fantavoti_sets = published_sets(&mut tx, account_id).await?;
        tx.commit().await?;
        Ok(Some(AccountData {
            account,
            sessions,
            passkeys,
            grants,
            refresh_tokens,
            memberships,
            teams,
            lineups,
            scoring_runs,
            team_scores,
            match_results,
            formula_one_placings,
            publishers,
            fantavoti_sets,
        }))
    }

    /// Deletes an account and everything hanging off it: sessions, passkeys, grants, refresh
    /// tokens, codes and sign-in links to its address. Its league memberships stay, so other
    /// members' history does, but end and lose their name, and their teams put every player they
    /// hold back in the pool with no refund. A league it owned passes to its
    /// longest-standing admin, else its longest-standing member, and is deleted when nobody with
    /// an account is left. Its publishers stay too, with what they sent, and lose their name. Then
    /// waits for the replica to drop `session`, the one asking, as sign-out does; unlike sign-out
    /// it does not fail when the replica lags, since the deletion has happened and the next
    /// request cannot undo it.
    /// Returns whether there was an account.
    pub async fn delete_account(
        &self,
        account_id: Uuid,
        session: &TokenHash,
    ) -> Result<bool, Error> {
        let mut tx = self.write().begin().await?;
        if !lock_account(&mut tx, account_id).await? {
            return Ok(false);
        }
        let leagues = sqlx::query_scalar!(
            "SELECT league_id FROM league_members WHERE account_id = $1 AND left_at IS NULL",
            account_id,
        )
        .fetch_all(&mut *tx)
        .await?;
        lock_to_delete(&mut tx, &leagues, Some(account_id)).await?;
        let memberships = sqlx::query!(
            r#"SELECT id, league_id, role = 'owner' AS "owner!" FROM league_members
               WHERE account_id = $1 AND left_at IS NULL
               ORDER BY league_id"#,
            account_id,
        )
        .fetch_all(&mut *tx)
        .await?;
        let ended = sqlx::query_scalar!(
            "UPDATE league_members
             SET display_name = $2, left_at = coalesce(left_at, statement_timestamp())
             WHERE account_id = $1
             RETURNING id",
            account_id,
            DELETED_MEMBER,
        )
        .fetch_all(&mut *tx)
        .await?;
        release_departed(&mut tx, &ended).await?;
        for membership in memberships {
            let league_id = membership.league_id;
            let left = Change::MemberLeft {
                member_ids: vec![membership.id],
            };
            if !membership.owner {
                record(&mut tx, league_id, &left).await?;
                continue;
            }
            let successor = sqlx::query_scalar!(
                "SELECT id FROM league_members
                 WHERE league_id = $1 AND left_at IS NULL AND account_id IS NOT NULL
                 ORDER BY role = 'admin' DESC, joined_at, id
                 LIMIT 1",
                league_id,
            )
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(successor) = successor {
                sqlx::query!(
                    "UPDATE league_members SET role = 'owner' WHERE id = $1",
                    successor
                )
                .execute(&mut *tx)
                .await?;
                record(&mut tx, league_id, &left).await?;
                let member_ids = vec![successor];
                record(&mut tx, league_id, &Change::MemberChanged { member_ids }).await?;
            } else {
                sqlx::query!("DELETE FROM leagues WHERE id = $1", league_id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        sqlx::query!(
            "UPDATE publishers SET name = $2 WHERE account_id = $1",
            account_id,
            DELETED_PUBLISHER,
        )
        .execute(&mut *tx)
        .await?;
        let email = sqlx::query_scalar!(
            "DELETE FROM accounts WHERE id = $1 RETURNING email",
            account_id
        )
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query!("DELETE FROM magic_links WHERE email = $1", email)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if let Err(error) = self.await_replica(session, false).await {
            tracing::warn!(%error, "account deletion not yet on the replica");
        }
        Ok(true)
    }
}

async fn teams(conn: &mut PgConnection, account_id: Uuid) -> Result<Vec<TeamRecord>, Error> {
    Ok(sqlx::query_as!(
        TeamRecord,
        "SELECT teams.id AS team_id, league_members.league_id, teams.league_season_id,
                teams.name, teams.created_at
         FROM teams JOIN league_members ON league_members.id = teams.member_id
         WHERE league_members.account_id = $1
         ORDER BY teams.created_at, teams.id",
        account_id,
    )
    .fetch_all(conn)
    .await?)
}

/// The lineup versions the account submitted, for any team, oldest first.
async fn submitted_lineups(
    conn: &mut PgConnection,
    account_id: Uuid,
) -> Result<Vec<LineupRecord>, Error> {
    Ok(sqlx::query!(
        "SELECT lineups.team_id, league_members.league_id, teams.league_season_id,
                lineups.matchday, lineups.version, lineups.starters, lineups.bench,
                lineups.rules_version, lineups.late, lineups.submitted_by, lineups.submitted_at
         FROM lineups JOIN league_members ON league_members.id = lineups.submitted_by
                      JOIN teams ON teams.id = lineups.team_id
         WHERE league_members.account_id = $1
         ORDER BY lineups.submitted_at, lineups.team_id, lineups.matchday, lineups.version",
        account_id,
    )
    .map(|row| LineupRecord {
        team_id: row.team_id,
        league_id: row.league_id,
        league_season_id: row.league_season_id,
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
    })
    .fetch_all(conn)
    .await?)
}

/// The runs the account asked for, oldest first.
async fn requested_runs(
    conn: &mut PgConnection,
    account_id: Uuid,
) -> Result<Vec<ScoringRunRecord>, Error> {
    Ok(sqlx::query!(
        "SELECT league_members.league_id, runs.league_season_id, runs.matchday, runs.version,
                runs.set_id, runs.rules_version, runs.deadline, runs.requested_by, runs.scored_at
         FROM scoring_runs AS runs JOIN league_members ON league_members.id = runs.requested_by
         WHERE league_members.account_id = $1
         ORDER BY runs.scored_at, runs.league_season_id, runs.matchday, runs.version",
        account_id,
    )
    .map(|row| ScoringRunRecord {
        league_id: row.league_id,
        league_season_id: row.league_season_id,
        matchday: row.matchday,
        run: Run {
            version: row.version,
            set_id: row.set_id,
            rules_version: row.rules_version,
            deadline: row.deadline,
            requested_by: row.requested_by,
            scored_at: row.scored_at,
        },
    })
    .fetch_all(conn)
    .await?)
}

/// What every run gave the account's teams, oldest first.
async fn team_scores(
    conn: &mut PgConnection,
    account_id: Uuid,
) -> Result<Vec<TeamScoreRecord>, Error> {
    Ok(sqlx::query!(
        "SELECT scores.team_id, scores.matchday, scores.version, runs.set_id,
                scores.lineup_matchday, scores.lineup_version, scores.total, scores.home_total,
                runs.scored_at
         FROM league_members
              JOIN teams ON teams.member_id = league_members.id
              JOIN team_scores AS scores USING (league_season_id)
              JOIN scoring_runs AS runs USING (league_season_id, matchday, version)
         WHERE league_members.account_id = $1 AND scores.team_id = teams.id
         ORDER BY runs.scored_at, scores.team_id, scores.matchday, scores.version",
        account_id,
    )
    .map(|row| TeamScoreRecord {
        team_id: row.team_id,
        matchday: row.matchday,
        run_version: row.version,
        fantavoti_set_id: row.set_id,
        lineup: row.lineup_matchday.zip(row.lineup_version),
        total: row.total,
        home_total: row.home_total,
        scored_at: row.scored_at,
    })
    .fetch_all(conn)
    .await?)
}

/// Where every run placed the account's teams in a Formula 1, by competition, round and run.
async fn formula_one_placings(
    conn: &mut PgConnection,
    account_id: Uuid,
) -> Result<Vec<FormulaOnePlacingRecord>, Error> {
    Ok(sqlx::query_as!(
        FormulaOnePlacingRecord,
        r#"WITH own AS (
               SELECT teams.id FROM league_members JOIN teams ON teams.member_id = league_members.id
               WHERE league_members.account_id = $1
           ), placed AS (
               SELECT entered.team_id, competitions.id, competitions.name, competitions.created_at,
                      competitions.format, rounds.round, rounds.matchday, scores.version,
                      scores.total,
                      rank() OVER (PARTITION BY competitions.id, rounds.round, scores.version
                                   ORDER BY scores.total DESC) AS place
               FROM league_competitions AS competitions
                    JOIN league_competition_rounds AS rounds
                         ON rounds.competition_id = competitions.id
                    JOIN league_competition_teams AS entered
                         ON entered.competition_id = competitions.id
                    JOIN team_scores AS scores
                         ON scores.league_season_id = competitions.league_season_id
                        AND scores.matchday = rounds.matchday AND scores.team_id = entered.team_id
               WHERE competitions.format->>'kind' = 'formula_one'
                 AND competitions.id IN (SELECT competition_id FROM league_competition_teams
                                         WHERE team_id IN (SELECT id FROM own))
           )
           SELECT team_id, id AS competition_id, name AS competition_name, round, matchday,
                  version AS run_version, place AS "rank!", total,
                  coalesce((format->'points'->>(place - 1)::integer)::integer, 0) AS "points!"
           FROM placed
           WHERE team_id IN (SELECT id FROM own)
           ORDER BY created_at, id, round, version, team_id"#,
        account_id,
    )
    .fetch_all(conn)
    .await?)
}

/// What every run gave the account's teams in their matches, by competition, round and run.
async fn match_results(
    conn: &mut PgConnection,
    account_id: Uuid,
) -> Result<Vec<MatchResultRecord>, Error> {
    Ok(sqlx::query_as!(
        MatchResultRecord,
        r#"SELECT entered.team_id, competitions.id AS competition_id,
                  competitions.name AS competition_name, rounds.round, rounds.matchday,
                  results.run_version, side.at_home AS "at_home!",
                  side.goals_for AS "goals_for!", side.goals_against AS "goals_against!",
                  side.points AS "points!"
           FROM league_members
                JOIN teams ON teams.member_id = league_members.id
                JOIN league_competition_teams AS entered ON entered.team_id = teams.id
                JOIN league_competitions AS competitions ON competitions.id = entered.competition_id
                JOIN league_competition_rounds AS rounds ON rounds.competition_id = competitions.id
                JOIN league_competition_matches AS matches
                     ON matches.competition_id = rounds.competition_id
                    AND matches.round = rounds.round
                    AND entered.team_id IN (matches.home_team_id, matches.away_team_id)
                JOIN league_competition_results AS results
                     ON results.competition_id = matches.competition_id
                    AND results.round = matches.round AND results.slot = matches.slot
                JOIN LATERAL (VALUES
                    (matches.home_team_id, true, home_goals, away_goals, home_points),
                    (matches.away_team_id, false, away_goals, home_goals, away_points)
                ) AS side (team_id, at_home, goals_for, goals_against, points)
                     ON side.team_id = entered.team_id
           WHERE league_members.account_id = $1
           ORDER BY competitions.created_at, competitions.id, rounds.round, results.run_version,
                    entered.team_id"#,
        account_id,
    )
    .fetch_all(conn)
    .await?)
}

/// The sets the account's publishers sent, oldest first.
async fn published_sets(
    conn: &mut PgConnection,
    account_id: Uuid,
) -> Result<Vec<FantavotiSetRecord>, Error> {
    Ok(sqlx::query_as!(
        FantavotiSetRecord,
        "SELECT sets.id, sets.publisher_id, sets.season_id, sets.matchday,
                fantavoto_formulas.source AS formula, sets.version, sets.final,
                sets.published_at
         FROM fantavoti_sets AS sets
              JOIN fantavoto_formulas ON fantavoto_formulas.hash = sets.formula_hash
              JOIN publishers ON publishers.id = sets.publisher_id
         WHERE publishers.account_id = $1
         ORDER BY sets.published_at, sets.id",
        account_id,
    )
    .fetch_all(conn)
    .await?)
}
