use time::OffsetDateTime;
use uuid::Uuid;

use crate::{Account, Db, Error, Grant, Passkey, TokenHash};

/// Everything Fantasma keeps about an account, read from one snapshot. Secrets are left out:
/// sessions, tokens and links are stored only as hashes, and those are not the user's data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountData {
    pub account: Account,
    pub sessions: Vec<SessionRecord>,
    pub passkeys: Vec<Passkey>,
    pub grants: Vec<Grant>,
    pub refresh_tokens: Vec<RefreshRecord>,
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
        tx.commit().await?;
        Ok(Some(AccountData {
            account,
            sessions,
            passkeys,
            grants,
            refresh_tokens,
        }))
    }

    /// Deletes an account and everything hanging off it: sessions, passkeys, grants, refresh
    /// tokens, codes and sign-in links to its address. Then waits for the replica to drop
    /// `session`, the one asking, as sign-out does; unlike sign-out it does not fail when the
    /// replica lags, since the deletion has happened and the next request cannot undo it.
    /// Returns whether there was an account.
    pub async fn delete_account(
        &self,
        account_id: Uuid,
        session: &TokenHash,
    ) -> Result<bool, Error> {
        let mut tx = self.write().begin().await?;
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
