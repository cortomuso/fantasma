use std::time::Duration;

use time::OffsetDateTime;
use uuid::Uuid;

use sqlx::{PgConnection, PgExecutor};

use crate::changes::{Change, record};
use crate::teams::release_departed;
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

    /// Whether a member in this role may end `target`'s membership, someone else's.
    fn may_remove(self, target: Self) -> bool {
        matches!(
            (self, target),
            (Self::Owner, _) | (Self::Admin, Self::Member)
        )
    }
}

/// Why a league write was refused; nothing was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The caller is not a current member, so the league is none of their business.
    NotMember,
    /// The caller's role does not allow it.
    NotAllowed,
    /// No such current member, invite or season in the league.
    NotFound,
    /// The write would change the owner, who leaves or steps down only by handing the league
    /// over.
    Owner,
    /// The member has an account, so nobody else can be invited to their seat.
    Seated,
    /// The member who plays this team has left the league, so the team changes no more.
    Frozen(Uuid),
}

/// A league as one of its members sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MyLeague {
    pub id: Uuid,
    pub name: String,
    pub created_at: OffsetDateTime,
    pub member_id: Uuid,
    pub role: Role,
    /// The number of the newest change in the league; 0 before the first.
    pub last_change: i64,
    /// When it came in as a file, if it did.
    pub imported_at: Option<OffsetDateTime>,
}

/// A current member. `account_id` is `None` for one who came with an imported league: their place
/// and their history are there, and nobody has taken them.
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
    /// The member without an account whose seat it gives; `None` for one that adds a member.
    pub member_id: Option<Uuid>,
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
    /// No such code, or it expired, was revoked or ran out of uses, or its seat is not free.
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

/// A current membership, locked until its transaction ends so its role cannot change under a
/// write that depends on it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Locked {
    pub(crate) id: Uuid,
    pub(crate) account_id: Option<Uuid>,
    pub(crate) role: Role,
}

/// Locks the caller's membership of the league and, when given, `member_id`'s, in id order so
/// two writes locking the same pair cannot deadlock. Returns (caller, member); the caller is
/// `None` when not a current member.
pub(crate) async fn lock(
    connection: &mut PgConnection,
    league_id: Uuid,
    account_id: Uuid,
    member_id: Option<Uuid>,
) -> Result<(Option<Locked>, Option<Locked>), Error> {
    let rows = sqlx::query_as!(
        Locked,
        r#"SELECT id, account_id, role AS "role: Role" FROM league_members
           WHERE league_id = $1 AND left_at IS NULL AND (account_id = $2 OR id = $3)
           ORDER BY id
           FOR UPDATE"#,
        league_id,
        account_id,
        member_id,
    )
    .fetch_all(connection)
    .await?;
    let caller = rows
        .iter()
        .copied()
        .find(|row| row.account_id == Some(account_id));
    let member = rows.iter().copied().find(|row| Some(row.id) == member_id);
    Ok((caller, member))
}

/// Locks the caller's membership of the league and those of the members who play `team_ids`, in
/// id order as `lock` does, so no membership ends while a write changes its team. Returns the
/// caller, `None` when not a current member.
pub(crate) async fn lock_with_teams(
    connection: &mut PgConnection,
    league_id: Uuid,
    account_id: Uuid,
    team_ids: &[Uuid],
) -> Result<Option<Locked>, Error> {
    let rows = sqlx::query_as!(
        Locked,
        r#"SELECT id, account_id, role AS "role: Role" FROM league_members
           WHERE league_id = $1 AND left_at IS NULL
             AND (account_id = $2 OR id IN (SELECT member_id FROM teams WHERE id = ANY($3)))
           ORDER BY id
           FOR UPDATE"#,
        league_id,
        account_id,
        team_ids,
    )
    .fetch_all(connection)
    .await?;
    Ok(rows
        .into_iter()
        .find(|row| row.account_id == Some(account_id)))
}

/// Locks every current membership of the leagues, in id order as `lock` does. Whatever changes a
/// roster, a lineup, the rules or the publisher holds one of them, so none of it changes under the
/// caller.
pub(crate) async fn lock_all(
    connection: &mut PgConnection,
    league_ids: &[Uuid],
) -> Result<Vec<Locked>, Error> {
    Ok(sqlx::query_as!(
        Locked,
        r#"SELECT id, account_id, role AS "role: Role" FROM league_members
           WHERE league_id = ANY($1) AND left_at IS NULL
           ORDER BY id
           FOR UPDATE"#,
        league_ids,
    )
    .fetch_all(connection)
    .await?)
}

/// Locks what deleting the leagues and the account writes: every membership of theirs, the former
/// ones too. One statement takes them all, in id order as `lock` does, because a write that waited
/// may still lock as current a membership that has ended. Returns the current ones.
pub(crate) async fn lock_to_delete(
    connection: &mut PgConnection,
    league_ids: &[Uuid],
    account_id: Option<Uuid>,
) -> Result<Vec<Locked>, Error> {
    Ok(sqlx::query_as!(
        Locked,
        r#"WITH locked AS (
               SELECT id, account_id, role, left_at FROM league_members
               WHERE league_id = ANY($1) OR account_id = $2
               ORDER BY id
               FOR UPDATE
           )
           SELECT id, account_id, role AS "role: Role" FROM locked WHERE left_at IS NULL"#,
        league_ids,
        account_id,
    )
    .fetch_all(connection)
    .await?)
}

/// The registry season of the league's `league_season_id`, whose rules and competitions nobody
/// else changes until the transaction ends.
pub(crate) async fn lock_season(
    conn: &mut PgConnection,
    league_id: Uuid,
    league_season_id: Uuid,
) -> Result<Option<Uuid>, Error> {
    Ok(sqlx::query_scalar!(
        "SELECT season_id FROM league_seasons WHERE id = $1 AND league_id = $2 FOR NO KEY UPDATE",
        league_season_id,
        league_id,
    )
    .fetch_optional(conn)
    .await?)
}

pub(crate) async fn has_season(
    conn: &mut PgConnection,
    league_id: Uuid,
    league_season_id: Uuid,
) -> Result<bool, Error> {
    Ok(sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT FROM league_seasons WHERE id = $1 AND league_id = $2)
                  AS "exists!""#,
        league_season_id,
        league_id,
    )
    .fetch_one(conn)
    .await?)
}

/// The caller, when a current member whose role passes `allowed`.
pub(crate) fn permitted(
    caller: Option<Locked>,
    allowed: fn(Role) -> bool,
) -> Result<Locked, Refusal> {
    let caller = caller.ok_or(Refusal::NotMember)?;
    if allowed(caller.role) {
        Ok(caller)
    } else {
        Err(Refusal::NotAllowed)
    }
}

/// The league as `account_id` sees it, if they are a member.
pub(crate) async fn my_league(
    executor: impl PgExecutor<'_>,
    account_id: Uuid,
    league_id: Uuid,
) -> Result<Option<MyLeague>, Error> {
    Ok(sqlx::query_as!(
        MyLeague,
        r#"SELECT leagues.id, leagues.name, leagues.created_at,
                      league_members.id AS member_id, league_members.role AS "role: Role",
                      leagues.last_change, imports.imported_at AS "imported_at?"
               FROM league_members JOIN leagues ON leagues.id = league_members.league_id
                    LEFT JOIN league_imports AS imports ON imports.league_id = leagues.id
               WHERE league_members.account_id = $1 AND league_members.league_id = $2
                 AND league_members.left_at IS NULL"#,
        account_id,
        league_id,
    )
    .fetch_optional(executor)
    .await?)
}

/// The league as the current member `member_id`, whose role is `role`, sees it.
async fn league_as_seen(
    conn: &mut PgConnection,
    league_id: Uuid,
    member_id: Uuid,
    role: Role,
) -> Result<MyLeague, Error> {
    Ok(sqlx::query_as!(
        MyLeague,
        r#"SELECT id, name, created_at, $2::uuid AS "member_id!", $3::league_role AS "role!: Role",
                  last_change,
                  (SELECT imported_at FROM league_imports WHERE league_id = $1) AS imported_at
           FROM leagues WHERE id = $1"#,
        league_id,
        member_id,
        role as Role,
    )
    .fetch_one(conn)
    .await?)
}

pub(crate) fn is_owner(role: Role) -> bool {
    role == Role::Owner
}

impl Db {
    /// A league owned by `account_id`, known in it as `display_name`. `None` when the account
    /// no longer exists. The lock on the account keeps it until its membership is in.
    pub async fn create_league(
        &self,
        account_id: Uuid,
        name: &str,
        display_name: &str,
    ) -> Result<Option<MyLeague>, Error> {
        Ok(sqlx::query_as!(
            MyLeague,
            r#"WITH league AS (
                   INSERT INTO leagues (name)
                   SELECT $2 FROM accounts WHERE id = $1 FOR KEY SHARE
                   RETURNING id, name, created_at, last_change
               ), owner AS (
                   INSERT INTO league_members (league_id, account_id, display_name, role)
                   SELECT id, $1, $3, 'owner' FROM league
                   RETURNING id
               )
               SELECT league.id AS "id!", league.name AS "name!",
                      league.created_at AS "created_at!", owner.id AS "member_id!",
                      'owner'::league_role AS "role!: Role", league.last_change AS "last_change!",
                      NULL::timestamptz AS imported_at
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
        my_league(self.write(), account_id, league_id).await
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
                      league_members.id AS member_id, league_members.role AS "role: Role",
                      leagues.last_change, imports.imported_at AS "imported_at?"
               FROM league_members JOIN leagues ON leagues.id = league_members.league_id
                    LEFT JOIN league_imports AS imports ON imports.league_id = leagues.id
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

    /// Renames the league. Owner and admins.
    pub async fn rename_league(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        name: &str,
    ) -> Result<Result<MyLeague, Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let (caller, _) = lock(&mut tx, league_id, account_id, None).await?;
        let caller = match permitted(caller, Role::runs_the_league) {
            Ok(caller) => caller,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let renamed = sqlx::query_scalar!(
            r#"UPDATE leagues SET name = $2 WHERE id = $1 RETURNING old.name <> new.name AS "renamed!""#,
            league_id,
            name,
        )
        .fetch_one(&mut *tx)
        .await?;
        if renamed {
            record(&mut tx, league_id, &Change::LeagueRenamed {}).await?;
        }
        let league = league_as_seen(&mut tx, league_id, caller.id, caller.role).await?;
        tx.commit().await?;
        Ok(Ok(league))
    }

    /// Deletes the league with its members, seasons and invites. Owner only.
    pub async fn delete_league(
        &self,
        account_id: Uuid,
        league_id: Uuid,
    ) -> Result<Result<(), Refusal>, Error> {
        // Only an owner gets to lock the league: others could keep its writes waiting.
        match self.my_league(account_id, league_id).await? {
            None => return Ok(Err(Refusal::NotMember)),
            Some(league) if !is_owner(league.role) => return Ok(Err(Refusal::NotAllowed)),
            Some(_) => {}
        }
        let mut tx = self.write().begin().await?;
        let caller = lock_to_delete(&mut tx, &[league_id], None)
            .await?
            .into_iter()
            .find(|member| member.account_id == Some(account_id));
        if let Err(refusal) = permitted(caller, is_owner) {
            return Ok(Err(refusal));
        }
        sqlx::query!("DELETE FROM leagues WHERE id = $1", league_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Ok(()))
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

    /// Makes another current member an admin or a plain member. Owner only; ownership itself
    /// moves only by `transfer_ownership`.
    pub async fn set_role(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        member_id: Uuid,
        role: Role,
    ) -> Result<Result<LeagueMember, Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let (caller, member) = lock(&mut tx, league_id, account_id, Some(member_id)).await?;
        if let Err(refusal) = permitted(caller, is_owner) {
            return Ok(Err(refusal));
        }
        let Some(member) = member else {
            return Ok(Err(Refusal::NotFound));
        };
        if role == Role::Owner || member.role == Role::Owner {
            return Ok(Err(Refusal::Owner));
        }
        let changed = member.role != role;
        let member = sqlx::query_as!(
            LeagueMember,
            r#"UPDATE league_members SET role = $2 WHERE id = $1
               RETURNING id, account_id, display_name, role AS "role: Role", joined_at"#,
            member.id,
            role as Role,
        )
        .fetch_one(&mut *tx)
        .await?;
        if changed {
            let member_ids = vec![member.id];
            record(&mut tx, league_id, &Change::MemberChanged { member_ids }).await?;
        }
        tx.commit().await?;
        Ok(Ok(member))
    }

    /// Ends a membership, keeping its row for the league's history, and puts every player its
    /// teams hold back in the pool with no refund. Members may leave, except the owner; admins
    /// remove plain members and the owner removes anyone.
    pub async fn remove_member(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        member_id: Uuid,
    ) -> Result<Result<(), Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let (caller, member) = lock(&mut tx, league_id, account_id, Some(member_id)).await?;
        let Some(caller) = caller else {
            return Ok(Err(Refusal::NotMember));
        };
        let Some(member) = member else {
            return Ok(Err(Refusal::NotFound));
        };
        let refusal = if member.id == caller.id {
            (member.role == Role::Owner).then_some(Refusal::Owner)
        } else {
            (!caller.role.may_remove(member.role)).then_some(Refusal::NotAllowed)
        };
        if let Some(refusal) = refusal {
            return Ok(Err(refusal));
        }
        sqlx::query!(
            "UPDATE league_members SET left_at = now() WHERE id = $1",
            member.id
        )
        .execute(&mut *tx)
        .await?;
        release_departed(&mut tx, &[member.id]).await?;
        let member_ids = vec![member.id];
        record(&mut tx, league_id, &Change::MemberLeft { member_ids }).await?;
        tx.commit().await?;
        Ok(Ok(()))
    }

    /// Hands the league from its owner, the caller, to another current member who still has an
    /// account; the old owner stays on as admin.
    pub async fn transfer_ownership(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        member_id: Uuid,
    ) -> Result<Result<(), Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let (caller, member) = lock(&mut tx, league_id, account_id, Some(member_id)).await?;
        let caller = match permitted(caller, is_owner) {
            Ok(caller) => caller,
            Err(refusal) => return Ok(Err(refusal)),
        };
        // A member whose account is gone could never act as owner.
        let Some(member) =
            member.filter(|member| member.id != caller.id && member.account_id.is_some())
        else {
            return Ok(Err(Refusal::NotFound));
        };
        // The owner steps down first: the league may never have two.
        sqlx::query!(
            "UPDATE league_members SET role = 'admin' WHERE id = $1",
            caller.id
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query!(
            "UPDATE league_members SET role = 'owner' WHERE id = $1",
            member.id
        )
        .execute(&mut *tx)
        .await?;
        let member_ids = vec![caller.id, member.id];
        record(&mut tx, league_id, &Change::MemberChanged { member_ids }).await?;
        tx.commit().await?;
        Ok(Ok(()))
    }

    /// An invite to the league, good for `ttl` and, when given, `max_uses` accounts. Owner and
    /// admins; the invite admits people only while its creator stays one.
    pub async fn create_invite(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        token_hash: &TokenHash,
        ttl: Duration,
        max_uses: Option<i32>,
    ) -> Result<Result<Invite, Refusal>, Error> {
        self.invite(account_id, league_id, None, token_hash, ttl, max_uses)
            .await
    }

    /// An invite for one person, good for `ttl`, to take the seat of `member_id`, a current member
    /// without an account. Otherwise as `create_invite`.
    pub async fn create_seat_invite(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        member_id: Uuid,
        token_hash: &TokenHash,
        ttl: Duration,
    ) -> Result<Result<Invite, Refusal>, Error> {
        let seat = Some(member_id);
        self.invite(account_id, league_id, seat, token_hash, ttl, Some(1))
            .await
    }

    async fn invite(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        member_id: Option<Uuid>,
        token_hash: &TokenHash,
        ttl: Duration,
        max_uses: Option<i32>,
    ) -> Result<Result<Invite, Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let (caller, member) = lock(&mut tx, league_id, account_id, member_id).await?;
        let caller = match permitted(caller, Role::runs_the_league) {
            Ok(caller) => caller,
            Err(refusal) => return Ok(Err(refusal)),
        };
        if member_id.is_some() {
            match member {
                None => return Ok(Err(Refusal::NotFound)),
                Some(member) if member.account_id.is_some() => return Ok(Err(Refusal::Seated)),
                Some(_) => {}
            }
        }
        let invite = sqlx::query_as!(
            Invite,
            "INSERT INTO league_invites (token_hash, league_id, created_by, expires_at, max_uses,
                                         member_id)
             VALUES ($1, $2, $3, now() + make_interval(secs => $4), $5, $6)
             RETURNING id, member_id, created_by, created_at, expires_at, max_uses, uses",
            token_hash.as_slice(),
            league_id,
            caller.id,
            ttl.as_secs_f64(),
            max_uses,
            member_id,
        )
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Ok(invite))
    }

    /// A page of the league's invites that still admit someone, after `after`: not revoked,
    /// expired or used up, made by a member who is still owner or admin, and to a seat still free
    /// if to a seat.
    pub async fn invites(
        &self,
        league_id: Uuid,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<Invite>, Error> {
        Ok(sqlx::query_as!(
            Invite,
            "SELECT league_invites.id, league_invites.member_id, league_invites.created_by,
                    league_invites.created_at, league_invites.expires_at, league_invites.max_uses,
                    league_invites.uses
             FROM league_invites JOIN league_members ON league_members.id = league_invites.created_by
                                 LEFT JOIN league_members AS seats
                                           ON seats.id = league_invites.member_id
             WHERE league_invites.league_id = $1 AND league_invites.revoked_at IS NULL
               AND league_invites.expires_at > now()
               AND (league_invites.max_uses IS NULL OR league_invites.uses < league_invites.max_uses)
               AND league_members.left_at IS NULL AND league_members.role IN ('owner', 'admin')
               AND (league_invites.member_id IS NULL
                    OR seats.left_at IS NULL AND seats.account_id IS NULL)
               AND ($2::uuid IS NULL OR league_invites.id > $2)
             ORDER BY league_invites.id
             LIMIT $3",
            league_id,
            after,
            limit,
        )
        .fetch_all(self.write())
        .await?)
    }

    /// Revokes an invite. Owner and admins.
    pub async fn revoke_invite(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        invite_id: Uuid,
    ) -> Result<Result<(), Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let (caller, _) = lock(&mut tx, league_id, account_id, None).await?;
        if let Err(refusal) = permitted(caller, Role::runs_the_league) {
            return Ok(Err(refusal));
        }
        let revoked = sqlx::query!(
            "UPDATE league_invites SET revoked_at = now()
             WHERE league_id = $1 AND id = $2 AND revoked_at IS NULL",
            league_id,
            invite_id,
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(if revoked == 1 {
            Ok(())
        } else {
            Err(Refusal::NotFound)
        })
    }

    /// Makes `account_id` a member as `display_name`, spending one use of the invite, or puts it on
    /// the membership whose seat the invite gives, which keeps its name.
    ///
    /// The lock on the account keeps it until its membership is in, comes first, as in its
    /// deletion, and lets it accept one invite at a time. The locks on the invite's creator, who
    /// has to stay owner or admin until the member is in, and on the seat come before the invite,
    /// as when it is revoked. Row locks on the invite serialize concurrent accepts, so `max_uses`
    /// holds.
    pub async fn accept_invite(
        &self,
        token_hash: &TokenHash,
        account_id: Uuid,
        display_name: &str,
    ) -> Result<Joined, Error> {
        let mut tx = self.write().begin().await?;
        let account = sqlx::query!(
            "SELECT FROM accounts WHERE id = $1 FOR NO KEY UPDATE",
            account_id
        )
        .fetch_optional(&mut *tx)
        .await?;
        if account.is_none() {
            return Ok(Joined::Invalid);
        }
        let Some(invite) = sqlx::query!(
            "SELECT league_id, created_by, member_id FROM league_invites WHERE token_hash = $1",
            token_hash.as_slice(),
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(Joined::Invalid);
        };
        let league_id = invite.league_id;
        let locked = sqlx::query_as!(
            Locked,
            r#"SELECT id, account_id, role AS "role: Role" FROM league_members
               WHERE left_at IS NULL AND id IN ($1, $2)
               ORDER BY id
               FOR NO KEY UPDATE"#,
            invite.created_by,
            invite.member_id,
        )
        .fetch_all(&mut *tx)
        .await?;
        let creator = locked.iter().find(|member| member.id == invite.created_by);
        if !creator.is_some_and(|creator| creator.role.runs_the_league()) {
            return Ok(Joined::Invalid);
        }
        let spent = sqlx::query!(
            "UPDATE league_invites
             SET uses = CASE WHEN member_id IS NULL THEN uses + 1 ELSE uses END
             WHERE token_hash = $1 AND revoked_at IS NULL AND expires_at > now()
               AND (max_uses IS NULL OR uses < max_uses)",
            token_hash.as_slice(),
        )
        .execute(&mut *tx)
        .await?;
        if spent.rows_affected() == 0 {
            return Ok(Joined::Invalid);
        }
        let already_member = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT FROM league_members
                              WHERE league_id = $1 AND account_id = $2 AND left_at IS NULL)
               AS "exists!""#,
            league_id,
            account_id,
        )
        .fetch_one(&mut *tx)
        .await?;
        if already_member {
            return Ok(Joined::AlreadyMember);
        }
        let (member_id, role, change) = if let Some(member_id) = invite.member_id {
            let Some(seat) = locked
                .iter()
                .find(|member| member.id == member_id && member.account_id.is_none())
            else {
                return Ok(Joined::Invalid);
            };
            sqlx::query!(
                "UPDATE league_members SET account_id = $2 WHERE id = $1",
                member_id,
                account_id,
            )
            .execute(&mut *tx)
            .await?;
            let member_ids = vec![member_id];
            (member_id, seat.role, Change::MemberChanged { member_ids })
        } else {
            let member_id = sqlx::query_scalar!(
                "INSERT INTO league_members (league_id, account_id, display_name, role)
                 VALUES ($1, $2, $3, 'member')
                 RETURNING id",
                league_id,
                account_id,
                display_name,
            )
            .fetch_one(&mut *tx)
            .await?;
            let member_ids = vec![member_id];
            (member_id, Role::Member, Change::MemberJoined { member_ids })
        };
        record(&mut tx, league_id, &change).await?;
        let league = league_as_seen(&mut tx, league_id, member_id, role).await?;
        tx.commit().await?;
        Ok(Joined::Joined(league))
    }

    /// Enters the league in a registry season, with `rules` as its first rules version. Owner and
    /// admins.
    pub async fn add_season(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        season_id: Uuid,
        rules_schema_version: i16,
        rules: &str,
    ) -> Result<Result<AddedSeason, Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let (caller, _) = lock(&mut tx, league_id, account_id, None).await?;
        let caller = match permitted(caller, Role::runs_the_league) {
            Ok(caller) => caller,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let added = sqlx::query_as!(
            LeagueSeason,
            "INSERT INTO league_seasons (league_id, season_id)
             SELECT $1, id FROM seasons WHERE id = $2
             ON CONFLICT (league_id, season_id) DO NOTHING
             RETURNING id, season_id, created_at",
            league_id,
            season_id,
        )
        .fetch_optional(&mut *tx)
        .await?;
        let added = if let Some(added) = added {
            // Nothing can have been scored for the league before it joined the season, so its
            // first rules apply from the first matchday, started or not.
            sqlx::query!(
                "INSERT INTO league_rules (league_season_id, version, effective_from_matchday,
                                           schema_version, document, created_by)
                 VALUES ($1, 1, 1, $2, $3::text::jsonb, $4)",
                added.id,
                rules_schema_version,
                rules,
                caller.id,
            )
            .execute(&mut *tx)
            .await?;
            let league_season_id = added.id;
            record(
                &mut tx,
                league_id,
                &Change::SeasonAdded { league_season_id },
            )
            .await?;
            AddedSeason::Added(added)
        } else {
            let exists = sqlx::query_scalar!(
                r#"SELECT EXISTS (SELECT FROM seasons WHERE id = $1) AS "exists!""#,
                season_id
            )
            .fetch_one(&mut *tx)
            .await?;
            if exists {
                AddedSeason::AlreadyAdded
            } else {
                AddedSeason::NoSuchSeason
            }
        };
        tx.commit().await?;
        Ok(Ok(added))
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
