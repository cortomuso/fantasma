use sqlx::{PgConnection, PgExecutor};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::changes::{Change, record};
use crate::leagues::{has_season, lock, lock_with_teams, permitted};
use crate::{Db, Error, Position, Refusal, Role};

/// A member's team for a league season.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Team {
    pub id: Uuid,
    pub league_season_id: Uuid,
    /// The member who plays it.
    pub member_id: Uuid,
    pub name: String,
    pub created_at: OffsetDateTime,
}

/// A player a team holds or held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterEntry {
    pub player_id: Uuid,
    /// The registry's role for the player when they joined.
    pub role: Position,
    /// Credits paid, at least 1.
    pub price: i32,
    /// Credits the team got back when it released the player, at most the price; `None` while it
    /// holds them.
    pub refund: Option<i32>,
    pub acquired_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreatedTeam {
    Created(Team),
    /// The member already has a team for the league season.
    AlreadyHasTeam,
}

/// A player won at the auction, for `price` credits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Purchase {
    pub player_id: Uuid,
    pub price: i32,
}

/// What came of recording a purchase; only `Bought` wrote anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bought<E> {
    Bought(RosterEntry),
    /// The roster check turned it down.
    Refused(E),
    /// The player is in none of the registry season's squads, or has left them.
    NotInSquads,
    /// A team of the league season holds the player.
    Taken,
}

/// What came of releasing a player; only `Released` wrote anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Released<E> {
    /// The entry as released, with its refund.
    Released(RosterEntry),
    /// Setting the refund turned it down.
    Refused(E),
    /// The team does not hold the player.
    NotHeld,
}

/// A player who changed teams in a trade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    /// The team they joined.
    pub team_id: Uuid,
    pub entry: RosterEntry,
}

/// What came of a trade; only `Traded` wrote anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Traded<E> {
    Traded(Vec<Moved>),
    /// A team's roster after the trade turned it down.
    Refused(E),
    /// Neither team holds this player.
    NotHeld(Uuid),
}

impl Db {
    /// A team for the league season, played by `member_id`, or by the caller when `None`. Members
    /// create their own; the owner and admins create one for any current member.
    pub async fn create_team(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        league_season_id: Uuid,
        member_id: Option<Uuid>,
        name: &str,
    ) -> Result<Result<CreatedTeam, Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let (caller, member) = lock(&mut tx, league_id, account_id, member_id).await?;
        let Some(caller) = caller else {
            return Ok(Err(Refusal::NotMember));
        };
        let member = match member_id {
            None => Some(caller),
            Some(id) if id != caller.id && !caller.role.runs_the_league() => {
                return Ok(Err(Refusal::NotAllowed));
            }
            Some(_) => member,
        };
        let Some(member) = member else {
            return Ok(Err(Refusal::NotFound));
        };
        let team = sqlx::query_as!(
            Team,
            "INSERT INTO teams (league_season_id, member_id, name)
             SELECT id, $3, $4 FROM league_seasons WHERE id = $1 AND league_id = $2
             ON CONFLICT (member_id, league_season_id) DO NOTHING
             RETURNING id, league_season_id, member_id, name, created_at",
            league_season_id,
            league_id,
            member.id,
            name,
        )
        .fetch_optional(&mut *tx)
        .await?;
        let created = if let Some(team) = team {
            let change = Change::TeamCreated {
                league_season_id,
                team_ids: vec![team.id],
            };
            record(&mut tx, league_id, &change).await?;
            CreatedTeam::Created(team)
        } else {
            if !has_season(&mut tx, league_id, league_season_id).await? {
                return Ok(Err(Refusal::NotFound));
            }
            CreatedTeam::AlreadyHasTeam
        };
        tx.commit().await?;
        Ok(Ok(created))
    }

    /// Records a purchase on `team_id`. Owner and admins. While the team stays locked, `admit`
    /// judges it from the league season's newest rules document, the player's role for the season
    /// and every entry the team has had.
    pub async fn buy_player<E>(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        league_season_id: Uuid,
        team_id: Uuid,
        purchase: Purchase,
        admit: impl FnOnce(&str, Position, &[RosterEntry]) -> Result<(), E>,
    ) -> Result<Result<Bought<E>, Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let caller = lock_with_teams(&mut tx, league_id, account_id, &[team_id]).await?;
        if let Err(refusal) = permitted(caller, Role::runs_the_league) {
            return Ok(Err(refusal));
        }
        // A player in two clubs' squads at once takes the role of the one they joined last.
        let Some(team) = sqlx::query!(
            r#"SELECT (SELECT document::text FROM league_rules WHERE league_season_id = $2
                       ORDER BY version DESC LIMIT 1) AS "rules!",
                      (SELECT role FROM squad_members
                       WHERE season_id = league_seasons.season_id AND player_id = $4
                         AND left_on IS NULL
                       ORDER BY joined_on DESC NULLS LAST LIMIT 1) AS "role: Position",
                      EXISTS (SELECT FROM roster_entries
                              WHERE league_season_id = $2 AND player_id = $4
                                AND released_at IS NULL) AS "taken!",
                      league_members.left_at IS NOT NULL AS "frozen!"
               FROM teams JOIN league_seasons ON league_seasons.id = teams.league_season_id
                    JOIN league_members ON league_members.id = teams.member_id
               WHERE teams.id = $1 AND teams.league_season_id = $2
                 AND league_seasons.league_id = $3
               FOR UPDATE OF teams"#,
            team_id,
            league_season_id,
            league_id,
            purchase.player_id,
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(Err(Refusal::NotFound));
        };
        if team.frozen {
            return Ok(Err(Refusal::Frozen(team_id)));
        }
        let Some(role) = team.role else {
            return Ok(Ok(Bought::NotInSquads));
        };
        if team.taken {
            return Ok(Ok(Bought::Taken));
        }
        if let Err(refused) = admit(&team.rules, role, &roster_entries(&mut *tx, team_id).await?) {
            return Ok(Ok(Bought::Refused(refused)));
        }
        // The statement's time, not the transaction's: a purchase that waited past a matchday's
        // deadline holds the player from after it.
        let entry = sqlx::query_as!(
            RosterEntry,
            r#"INSERT INTO roster_entries (team_id, league_season_id, player_id, role, price,
                                           acquired_at)
               VALUES ($1, $2, $3, $4, $5, statement_timestamp())
               RETURNING player_id, role AS "role: Position", price, refund, acquired_at"#,
            team_id,
            league_season_id,
            purchase.player_id,
            role as Position,
            purchase.price,
        )
        .fetch_one(&mut *tx)
        .await;
        let entry = match entry {
            Ok(entry) => entry,
            // Another purchase of the player committed after the check above.
            Err(sqlx::Error::Database(error))
                if error.constraint() == Some("roster_entries_held") =>
            {
                return Ok(Ok(Bought::Taken));
            }
            Err(error) => return Err(error.into()),
        };
        let change = Change::RosterChanged {
            league_season_id,
            team_ids: vec![team_id],
        };
        record(&mut tx, league_id, &change).await?;
        tx.commit().await?;
        Ok(Ok(Bought::Bought(entry)))
    }

    /// Releases `player_id` from `team_id` back to the pool. Owner and admins. While the team
    /// stays locked, `refund` sets what the team gets back from the league season's newest rules
    /// document and the price it paid.
    pub async fn release_player<E>(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        league_season_id: Uuid,
        team_id: Uuid,
        player_id: Uuid,
        refund: impl FnOnce(&str, i32) -> Result<i32, E>,
    ) -> Result<Result<Released<E>, Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let caller = lock_with_teams(&mut tx, league_id, account_id, &[team_id]).await?;
        if let Err(refusal) = permitted(caller, Role::runs_the_league) {
            return Ok(Err(refusal));
        }
        let rules = match lock_teams(&mut tx, league_id, league_season_id, &[team_id]).await? {
            Ok(rules) => rules,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let Some(held) = sqlx::query!(
            "SELECT id, price FROM roster_entries
             WHERE team_id = $1 AND player_id = $2 AND released_at IS NULL",
            team_id,
            player_id,
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(Ok(Released::NotHeld));
        };
        let refund = match refund(&rules, held.price) {
            Ok(refund) => refund,
            Err(refused) => return Ok(Ok(Released::Refused(refused))),
        };
        // The statement's time, not the transaction's: the transaction may have begun before the
        // purchase it waited on, and an entry cannot be released before it was acquired.
        let entry = sqlx::query_as!(
            RosterEntry,
            r#"UPDATE roster_entries SET released_at = statement_timestamp(), refund = $2
               WHERE id = $1
               RETURNING player_id, role AS "role: Position", price, refund, acquired_at"#,
            held.id,
            refund,
        )
        .fetch_one(&mut *tx)
        .await?;
        let change = Change::RosterChanged {
            league_season_id,
            team_ids: vec![team_id],
        };
        record(&mut tx, league_id, &change).await?;
        tx.commit().await?;
        Ok(Ok(Released::Released(entry)))
    }

    /// Moves each of `player_ids` from whichever of `team_ids` holds them to the other, at the
    /// price paid for them: the old entry is released with all of it back, and the new one costs
    /// the same. Owner and admins. While both teams stay locked, `fits` judges each team's entries
    /// after the trade against the league season's newest rules document.
    pub async fn trade<E>(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        league_season_id: Uuid,
        team_ids: [Uuid; 2],
        player_ids: &[Uuid],
        fits: impl Fn(&str, Uuid, &[RosterEntry]) -> Result<(), E>,
    ) -> Result<Result<Traded<E>, Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let caller = lock_with_teams(&mut tx, league_id, account_id, &team_ids).await?;
        if let Err(refusal) = permitted(caller, Role::runs_the_league) {
            return Ok(Err(refusal));
        }
        let rules = match lock_teams(&mut tx, league_id, league_season_id, &team_ids).await? {
            Ok(rules) => rules,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let released = sqlx::query!(
            "UPDATE roster_entries SET released_at = statement_timestamp(), refund = price
             WHERE team_id = ANY($1) AND player_id = ANY($2) AND released_at IS NULL
             RETURNING id, player_id",
            &team_ids,
            player_ids,
        )
        .fetch_all(&mut *tx)
        .await?;
        if let Some(&player_id) = player_ids
            .iter()
            .find(|&&player_id| !released.iter().any(|row| row.player_id == player_id))
        {
            return Ok(Ok(Traded::NotHeld(player_id)));
        }
        let [a, b] = team_ids;
        let moved = sqlx::query!(
            r#"INSERT INTO roster_entries (team_id, league_season_id, player_id, role, price,
                                           acquired_at)
               SELECT CASE team_id WHEN $2 THEN $3 ELSE $2 END, league_season_id, player_id,
                      role, price, released_at
               FROM roster_entries WHERE id = ANY($1)
               RETURNING team_id, player_id, role AS "role: Position", price, refund,
                         acquired_at"#,
            &released.iter().map(|row| row.id).collect::<Vec<_>>(),
            a,
            b,
        )
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|row| Moved {
            team_id: row.team_id,
            entry: RosterEntry {
                player_id: row.player_id,
                role: row.role,
                price: row.price,
                refund: row.refund,
                acquired_at: row.acquired_at,
            },
        })
        .collect();
        for team_id in team_ids {
            if let Err(refused) = fits(&rules, team_id, &roster_entries(&mut *tx, team_id).await?) {
                return Ok(Ok(Traded::Refused(refused)));
            }
        }
        let change = Change::RosterChanged {
            league_season_id,
            team_ids: vec![a, b],
        };
        record(&mut tx, league_id, &change).await?;
        tx.commit().await?;
        Ok(Ok(Traded::Traded(moved)))
    }

    /// A page of the league season's teams, ordered by id, after `after`.
    pub async fn teams(
        &self,
        league_season_id: Uuid,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<Team>, Error> {
        Ok(sqlx::query_as!(
            Team,
            "SELECT id, league_season_id, member_id, name, created_at FROM teams
             WHERE league_season_id = $1 AND ($2::uuid IS NULL OR id > $2)
             ORDER BY id
             LIMIT $3",
            league_season_id,
            after,
            limit,
        )
        .fetch_all(self.write())
        .await?)
    }

    pub async fn team(&self, league_season_id: Uuid, team_id: Uuid) -> Result<Option<Team>, Error> {
        Ok(sqlx::query_as!(
            Team,
            "SELECT id, league_season_id, member_id, name, created_at FROM teams
             WHERE league_season_id = $1 AND id = $2",
            league_season_id,
            team_id,
        )
        .fetch_optional(self.write())
        .await?)
    }

    /// Every player the team has had, held or released, in the order they joined.
    pub async fn roster_entries(&self, team_id: Uuid) -> Result<Vec<RosterEntry>, Error> {
        roster_entries(self.write(), team_id).await
    }
}

/// Locks `team_ids` in id order, so two writes locking the same pair cannot deadlock, and reads
/// the league season's newest rules document. Refused unless every team is in the league season
/// of the league and played by a current member.
async fn lock_teams(
    connection: &mut PgConnection,
    league_id: Uuid,
    league_season_id: Uuid,
    team_ids: &[Uuid],
) -> Result<Result<String, Refusal>, Error> {
    let rows = sqlx::query!(
        r#"SELECT teams.id, league_members.left_at IS NOT NULL AS "frozen!",
                  (SELECT document::text FROM league_rules WHERE league_season_id = $2
                   ORDER BY version DESC LIMIT 1) AS "rules!"
           FROM teams JOIN league_seasons ON league_seasons.id = teams.league_season_id
                JOIN league_members ON league_members.id = teams.member_id
           WHERE teams.id = ANY($1) AND teams.league_season_id = $2
             AND league_seasons.league_id = $3
           ORDER BY teams.id
           FOR UPDATE OF teams"#,
        team_ids,
        league_season_id,
        league_id,
    )
    .fetch_all(connection)
    .await?;
    if rows.len() != team_ids.len() {
        return Ok(Err(Refusal::NotFound));
    }
    if let Some(frozen) = rows.iter().find(|row| row.frozen) {
        return Ok(Err(Refusal::Frozen(frozen.id)));
    }
    Ok(rows
        .into_iter()
        .next()
        .map(|row| row.rules)
        .ok_or(Refusal::NotFound))
}

/// Puts every player the teams of `member_ids` hold back in the pool with no refund, as those
/// memberships end: nobody is left to hold the credits. Runs after the statement that ends them,
/// so it sees every roster write on their teams: those lock the memberships first, and any that
/// wait find the team frozen.
pub(crate) async fn release_departed(
    connection: &mut PgConnection,
    member_ids: &[Uuid],
) -> Result<(), Error> {
    sqlx::query!(
        "UPDATE roster_entries SET released_at = statement_timestamp(), refund = 0
         WHERE released_at IS NULL
           AND team_id IN (SELECT id FROM teams WHERE member_id = ANY($1))",
        member_ids,
    )
    .execute(connection)
    .await?;
    Ok(())
}

async fn roster_entries(
    executor: impl PgExecutor<'_>,
    team_id: Uuid,
) -> Result<Vec<RosterEntry>, Error> {
    Ok(sqlx::query_as!(
        RosterEntry,
        r#"SELECT player_id, role AS "role: Position", price, refund, acquired_at
           FROM roster_entries WHERE team_id = $1
           ORDER BY acquired_at, id"#,
        team_id,
    )
    .fetch_all(executor)
    .await?)
}
