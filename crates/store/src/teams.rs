use time::OffsetDateTime;
use uuid::Uuid;

use crate::leagues::lock;
use crate::{Db, Error, Position, Refusal};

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

/// A player a team holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterEntry {
    pub player_id: Uuid,
    /// The registry's role for the player when they joined.
    pub role: Position,
    /// Credits paid, at least 1.
    pub price: i32,
    pub acquired_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreatedTeam {
    Created(Team),
    /// The member already has a team for the league season.
    AlreadyHasTeam,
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
            CreatedTeam::Created(team)
        } else {
            let exists = sqlx::query_scalar!(
                r#"SELECT EXISTS (SELECT FROM league_seasons WHERE id = $1 AND league_id = $2)
                   AS "exists!""#,
                league_season_id,
                league_id,
            )
            .fetch_one(&mut *tx)
            .await?;
            if !exists {
                return Ok(Err(Refusal::NotFound));
            }
            CreatedTeam::AlreadyHasTeam
        };
        tx.commit().await?;
        Ok(Ok(created))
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

    /// The players the team holds now, in the order they joined.
    pub async fn roster(&self, team_id: Uuid) -> Result<Vec<RosterEntry>, Error> {
        Ok(sqlx::query_as!(
            RosterEntry,
            r#"SELECT player_id, role AS "role: Position", price, acquired_at FROM roster_entries
               WHERE team_id = $1 AND released_at IS NULL
               ORDER BY acquired_at, id"#,
            team_id,
        )
        .fetch_all(self.write())
        .await?)
    }
}
