use time::OffsetDateTime;
use uuid::Uuid;

use crate::teams::release_departed;
use crate::{Account, Db, Error, Grant, Passkey, Role, TokenHash};

/// What a membership is called once its account is deleted.
pub const DELETED_MEMBER: &str = "Deleted user";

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
                      league_members.left_at
               FROM league_members JOIN leagues ON leagues.id = league_members.league_id
               WHERE league_members.account_id = $1
               ORDER BY league_members.joined_at, league_members.id"#,
            account_id,
        )
        .fetch_all(&mut *tx)
        .await?;
        let teams = sqlx::query_as!(
            TeamRecord,
            "SELECT teams.id AS team_id, league_members.league_id, teams.league_season_id,
                    teams.name, teams.created_at
             FROM teams JOIN league_members ON league_members.id = teams.member_id
             WHERE league_members.account_id = $1
             ORDER BY teams.created_at, teams.id",
            account_id,
        )
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(AccountData {
            account,
            sessions,
            passkeys,
            grants,
            refresh_tokens,
            memberships,
            teams,
        }))
    }

    /// Deletes an account and everything hanging off it: sessions, passkeys, grants, refresh
    /// tokens, codes and sign-in links to its address. Its league memberships stay, so other
    /// members' history does, but end and lose their name, and their teams put every player they
    /// hold back in the pool with no refund. A league it owned passes to its
    /// longest-standing admin, else its longest-standing member, and is deleted when nobody with
    /// an account is left. Then waits for the replica to drop
    /// `session`, the one asking, as sign-out does; unlike sign-out it does not fail when the
    /// replica lags, since the deletion has happened and the next request cannot undo it.
    /// Returns whether there was an account.
    pub async fn delete_account(
        &self,
        account_id: Uuid,
        session: &TokenHash,
    ) -> Result<bool, Error> {
        let mut tx = self.write().begin().await?;
        let owned = sqlx::query_scalar!(
            "SELECT league_id FROM league_members
             WHERE account_id = $1 AND role = 'owner' AND left_at IS NULL
             FOR UPDATE",
            account_id,
        )
        .fetch_all(&mut *tx)
        .await?;
        let ended = sqlx::query_scalar!(
            "UPDATE league_members SET display_name = $2, left_at = coalesce(left_at, now())
             WHERE account_id = $1
             RETURNING id",
            account_id,
            DELETED_MEMBER,
        )
        .fetch_all(&mut *tx)
        .await?;
        release_departed(&mut tx, &ended).await?;
        for league_id in owned {
            let successor = sqlx::query_scalar!(
                "SELECT id FROM league_members
                 WHERE league_id = $1 AND left_at IS NULL AND account_id IS NOT NULL
                 ORDER BY role = 'admin' DESC, joined_at, id
                 LIMIT 1
                 FOR UPDATE",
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
            } else {
                sqlx::query!("DELETE FROM leagues WHERE id = $1", league_id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        let Some(email) = sqlx::query_scalar!(
            "DELETE FROM accounts WHERE id = $1 RETURNING email",
            account_id
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(false);
        };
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
