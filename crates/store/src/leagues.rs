use std::time::Duration;

use time::OffsetDateTime;
use uuid::Uuid;

use crate::{Db, Error, TokenHash};

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "league_role", rename_all = "lowercase")]
pub enum Role {
    /// Exactly one per league: deletes it, hands it over, appoints admins.
    Owner,
    /// Runs the league day to day: name, seasons, invites, removing members.
    Admin,
    Member,
}

impl Role {
    #[must_use]
    pub fn runs_the_league(self) -> bool {
        matches!(self, Self::Owner | Self::Admin)
    }
}

/// A league as one of its members sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MyLeague {
    pub id: Uuid,
    pub name: String,
    pub created_at: OffsetDateTime,
    pub member_id: Uuid,
    pub role: Role,
}

/// A current member. `account_id` is `None` once the account behind it is deleted: the member
/// stays, so the league's history does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeagueMember {
    pub id: Uuid,
    pub account_id: Option<Uuid>,
    pub display_name: String,
    pub role: Role,
    pub joined_at: OffsetDateTime,
}

/// An invite that still admits people. Its code is never stored, only its hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invite {
    pub id: Uuid,
    pub created_by: Uuid,
    pub created_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
    pub max_uses: Option<i32>,
    pub uses: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Joined {
    Joined(MyLeague),
    /// The account is already a member; the invite was not used up.
    AlreadyMember,
    /// No such code, or it expired, was revoked or ran out of uses.
    Invalid,
}

/// A registry season a league plays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeagueSeason {
    pub id: Uuid,
    pub season_id: Uuid,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddedSeason {
    Added(LeagueSeason),
    AlreadyAdded,
    NoSuchSeason,
}

impl Db {
    /// A league owned by `account_id`, known in it as `display_name`. `None` when the account
    /// no longer exists.
    pub async fn create_league(
        &self,
        account_id: Uuid,
        name: &str,
        display_name: &str,
    ) -> Result<Option<MyLeague>, Error> {
        Ok(sqlx::query_as!(
            MyLeague,
            r#"WITH league AS (
                   INSERT INTO leagues (name) SELECT $2 FROM accounts WHERE id = $1
                   RETURNING id, name, created_at
               ), owner AS (
                   INSERT INTO league_members (league_id, account_id, display_name, role)
                   SELECT id, $1, $3, 'owner' FROM league
                   RETURNING id
               )
               SELECT league.id AS "id!", league.name AS "name!",
                      league.created_at AS "created_at!", owner.id AS "member_id!",
                      'owner'::league_role AS "role!: Role"
               FROM league, owner"#,
            account_id,
            name,
            display_name,
        )
        .fetch_optional(self.write())
        .await?)
    }

    /// The league as `account_id` sees it, if they are a member.
    pub async fn my_league(
        &self,
        account_id: Uuid,
        league_id: Uuid,
    ) -> Result<Option<MyLeague>, Error> {
        Ok(sqlx::query_as!(
            MyLeague,
            r#"SELECT leagues.id, leagues.name, leagues.created_at,
                      league_members.id AS member_id, league_members.role AS "role: Role"
               FROM league_members JOIN leagues ON leagues.id = league_members.league_id
               WHERE league_members.account_id = $1 AND league_members.league_id = $2
                 AND league_members.left_at IS NULL"#,
            account_id,
            league_id,
        )
        .fetch_optional(self.write())
        .await?)
    }

    /// A page of the leagues `account_id` belongs to, ordered by league, after `after`.
    pub async fn my_leagues(
        &self,
        account_id: Uuid,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<MyLeague>, Error> {
        Ok(sqlx::query_as!(
            MyLeague,
            r#"SELECT leagues.id, leagues.name, leagues.created_at,
                      league_members.id AS member_id, league_members.role AS "role: Role"
               FROM league_members JOIN leagues ON leagues.id = league_members.league_id
               WHERE league_members.account_id = $1 AND league_members.left_at IS NULL
                 AND ($2::uuid IS NULL OR league_members.league_id > $2)
               ORDER BY league_members.league_id
               LIMIT $3"#,
            account_id,
            after,
            limit,
        )
        .fetch_all(self.write())
        .await?)
    }

    pub async fn rename_league(&self, league_id: Uuid, name: &str) -> Result<bool, Error> {
        let renamed = sqlx::query!(
            "UPDATE leagues SET name = $2 WHERE id = $1",
            league_id,
            name
        )
        .execute(self.write())
        .await?
        .rows_affected();
        Ok(renamed == 1)
    }

    /// Deletes a league with its members, seasons and invites.
    pub async fn delete_league(&self, league_id: Uuid) -> Result<bool, Error> {
        let deleted = sqlx::query!("DELETE FROM leagues WHERE id = $1", league_id)
            .execute(self.write())
            .await?
            .rows_affected();
        Ok(deleted == 1)
    }

    /// A page of the league's current members, ordered by member id, after `after`.
    pub async fn members(
        &self,
        league_id: Uuid,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<LeagueMember>, Error> {
        Ok(sqlx::query_as!(
            LeagueMember,
            r#"SELECT id, account_id, display_name, role AS "role: Role", joined_at
               FROM league_members
               WHERE league_id = $1 AND left_at IS NULL AND ($2::uuid IS NULL OR id > $2)
               ORDER BY id
               LIMIT $3"#,
            league_id,
            after,
            limit,
        )
        .fetch_all(self.write())
        .await?)
    }

    pub async fn member(
        &self,
        league_id: Uuid,
        member_id: Uuid,
    ) -> Result<Option<LeagueMember>, Error> {
        Ok(sqlx::query_as!(
            LeagueMember,
            r#"SELECT id, account_id, display_name, role AS "role: Role", joined_at
               FROM league_members WHERE league_id = $1 AND id = $2 AND left_at IS NULL"#,
            league_id,
            member_id,
        )
        .fetch_optional(self.write())
        .await?)
    }

    /// Makes a current member an admin or a plain member. Ownership only moves by
    /// `transfer_ownership`, so the owner's row and `Role::Owner` are refused.
    pub async fn set_role(
        &self,
        league_id: Uuid,
        member_id: Uuid,
        role: Role,
    ) -> Result<bool, Error> {
        if role == Role::Owner {
            return Ok(false);
        }
        let updated = sqlx::query!(
            "UPDATE league_members SET role = $3
             WHERE league_id = $1 AND id = $2 AND left_at IS NULL AND role <> 'owner'",
            league_id,
            member_id,
            role as Role,
        )
        .execute(self.write())
        .await?
        .rows_affected();
        Ok(updated == 1)
    }

    /// Ends a membership, keeping its row for the league's history. Never the owner's.
    pub async fn remove_member(&self, league_id: Uuid, member_id: Uuid) -> Result<bool, Error> {
        let removed = sqlx::query!(
            "UPDATE league_members SET left_at = now()
             WHERE league_id = $1 AND id = $2 AND left_at IS NULL AND role <> 'owner'",
            league_id,
            member_id,
        )
        .execute(self.write())
        .await?
        .rows_affected();
        Ok(removed == 1)
    }

    /// Hands the league from its owner `owner_id` to another current member, who becomes owner;
    /// the old owner stays on as admin. False when `owner_id` is not the owner or `member_id` not
    /// another current member.
    pub async fn transfer_ownership(
        &self,
        league_id: Uuid,
        owner_id: Uuid,
        member_id: Uuid,
    ) -> Result<bool, Error> {
        if owner_id == member_id {
            return Ok(false);
        }
        let mut tx = self.write().begin().await?;
        let demoted = sqlx::query!(
            "UPDATE league_members SET role = 'admin'
             WHERE league_id = $1 AND id = $2 AND role = 'owner' AND left_at IS NULL",
            league_id,
            owner_id,
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let promoted = sqlx::query!(
            "UPDATE league_members SET role = 'owner'
             WHERE league_id = $1 AND id = $2 AND left_at IS NULL",
            league_id,
            member_id,
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if demoted == 1 && promoted == 1 {
            tx.commit().await?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// An invite to `league_id` by member `created_by`, good for `ttl` and, when given,
    /// `max_uses` accounts.
    pub async fn create_invite(
        &self,
        league_id: Uuid,
        created_by: Uuid,
        token_hash: &TokenHash,
        ttl: Duration,
        max_uses: Option<i32>,
    ) -> Result<Invite, Error> {
        Ok(sqlx::query_as!(
            Invite,
            "INSERT INTO league_invites (token_hash, league_id, created_by, expires_at, max_uses)
             VALUES ($1, $2, $3, now() + make_interval(secs => $4), $5)
             RETURNING id, created_by, created_at, expires_at, max_uses, uses",
            token_hash.as_slice(),
            league_id,
            created_by,
            ttl.as_secs_f64(),
            max_uses,
        )
        .fetch_one(self.write())
        .await?)
    }

    /// A page of the league's invites that still admit someone, after `after`.
    pub async fn invites(
        &self,
        league_id: Uuid,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<Invite>, Error> {
        Ok(sqlx::query_as!(
            Invite,
            "SELECT id, created_by, created_at, expires_at, max_uses, uses
             FROM league_invites
             WHERE league_id = $1 AND revoked_at IS NULL AND expires_at > now()
               AND (max_uses IS NULL OR uses < max_uses)
               AND ($2::uuid IS NULL OR id > $2)
             ORDER BY id
             LIMIT $3",
            league_id,
            after,
            limit,
        )
        .fetch_all(self.write())
        .await?)
    }

    pub async fn revoke_invite(&self, league_id: Uuid, invite_id: Uuid) -> Result<bool, Error> {
        let revoked = sqlx::query!(
            "UPDATE league_invites SET revoked_at = now()
             WHERE league_id = $1 AND id = $2 AND revoked_at IS NULL",
            league_id,
            invite_id,
        )
        .execute(self.write())
        .await?
        .rows_affected();
        Ok(revoked == 1)
    }

    /// Spends one use of the invite and makes `account_id` a member as `display_name`. Row locks
    /// on the invite serialize concurrent accepts, so `max_uses` holds.
    pub async fn accept_invite(
        &self,
        token_hash: &TokenHash,
        account_id: Uuid,
        display_name: &str,
    ) -> Result<Joined, Error> {
        let mut tx = self.write().begin().await?;
        let Some(league_id) = sqlx::query_scalar!(
            "UPDATE league_invites SET uses = uses + 1
             WHERE token_hash = $1 AND revoked_at IS NULL AND expires_at > now()
               AND (max_uses IS NULL OR uses < max_uses)
             RETURNING league_id",
            token_hash.as_slice(),
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(Joined::Invalid);
        };
        let Some(member_id) = sqlx::query_scalar!(
            "INSERT INTO league_members (league_id, account_id, display_name, role)
             SELECT $1, id, $3, 'member' FROM accounts WHERE id = $2
             ON CONFLICT (account_id, league_id) WHERE left_at IS NULL DO NOTHING
             RETURNING id",
            league_id,
            account_id,
            display_name,
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            let member = sqlx::query_scalar!(
                r#"SELECT EXISTS (SELECT FROM league_members
                                  WHERE league_id = $1 AND account_id = $2 AND left_at IS NULL)
                   AS "exists!""#,
                league_id,
                account_id,
            )
            .fetch_one(&mut *tx)
            .await?;
            return Ok(if member {
                Joined::AlreadyMember
            } else {
                Joined::Invalid
            });
        };
        let league = sqlx::query_as!(
            MyLeague,
            r#"SELECT id, name, created_at, $2::uuid AS "member_id!",
                      'member'::league_role AS "role!: Role"
               FROM leagues WHERE id = $1"#,
            league_id,
            member_id,
        )
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Joined::Joined(league))
    }

    /// Enters the league in a registry season.
    pub async fn add_season(&self, league_id: Uuid, season_id: Uuid) -> Result<AddedSeason, Error> {
        let added = sqlx::query_as!(
            LeagueSeason,
            "INSERT INTO league_seasons (league_id, season_id)
             SELECT $1, id FROM seasons WHERE id = $2
             ON CONFLICT (league_id, season_id) DO NOTHING
             RETURNING id, season_id, created_at",
            league_id,
            season_id,
        )
        .fetch_optional(self.write())
        .await?;
        if let Some(added) = added {
            return Ok(AddedSeason::Added(added));
        }
        let exists = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT FROM seasons WHERE id = $1) AS "exists!""#,
            season_id
        )
        .fetch_one(self.write())
        .await?;
        Ok(if exists {
            AddedSeason::AlreadyAdded
        } else {
            AddedSeason::NoSuchSeason
        })
    }

    /// A page of the seasons the league plays, ordered by id, after `after`.
    pub async fn league_seasons(
        &self,
        league_id: Uuid,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<LeagueSeason>, Error> {
        Ok(sqlx::query_as!(
            LeagueSeason,
            "SELECT id, season_id, created_at FROM league_seasons
             WHERE league_id = $1 AND ($2::uuid IS NULL OR id > $2)
             ORDER BY id
             LIMIT $3",
            league_id,
            after,
            limit,
        )
        .fetch_all(self.write())
        .await?)
    }
}
