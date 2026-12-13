use std::time::Duration;

use time::OffsetDateTime;
use uuid::Uuid;

use crate::{Db, Error};

/// SHA-256 of a secret token. The tokens themselves are never stored.
pub type TokenHash = [u8; 32];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: Uuid,
    pub email: String,
    pub created_at: OffsetDateTime,
}

impl Db {
    /// Stores a sign-in link for `email` unless one was issued within `cooldown`.
    /// Returns whether the link was stored and should be sent.
    pub async fn issue_magic_link(
        &self,
        token_hash: &TokenHash,
        email: &str,
        ttl: Duration,
        cooldown: Duration,
    ) -> Result<bool, Error> {
        let mut tx = self.write().begin().await?;
        // Serializes requests for one address so concurrent ones cannot all pass the cooldown check.
        // The insert runs as its own statement, so its snapshot sees links committed while it waited.
        sqlx::query!(
            "SELECT FROM pg_advisory_xact_lock(hashtextextended($1, 0))",
            email
        )
        .execute(&mut *tx)
        .await?;
        let stored = sqlx::query!(
            "INSERT INTO magic_links (token_hash, email, expires_at)
             SELECT $1, $2, now() + make_interval(secs => $3)
             WHERE NOT EXISTS (
                 SELECT 1 FROM magic_links
                 WHERE email = $2 AND created_at > now() - make_interval(secs => $4)
             )",
            &token_hash[..],
            email,
            ttl.as_secs_f64(),
            cooldown.as_secs_f64(),
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(stored == 1)
    }

    /// Withdraws a link that was never delivered, lifting the cooldown on its address.
    pub async fn revoke_magic_link(&self, token_hash: &TokenHash) -> Result<(), Error> {
        sqlx::query!(
            "DELETE FROM magic_links WHERE token_hash = $1",
            &token_hash[..]
        )
        .execute(self.write())
        .await?;
        Ok(())
    }

    /// Consumes an unexpired sign-in link, creating its account on first use, and opens a session.
    /// Returns `None` when the link is unknown, used or expired.
    pub async fn sign_in_with_magic_link(
        &self,
        link: &TokenHash,
        session: &TokenHash,
        session_ttl: Duration,
    ) -> Result<Option<Account>, Error> {
        let mut tx = self.write().begin().await?;
        let Some(email) = sqlx::query_scalar!(
            "DELETE FROM magic_links WHERE token_hash = $1 AND expires_at > now() RETURNING email",
            &link[..],
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let account = sqlx::query_as!(
            Account,
            "INSERT INTO accounts (email) VALUES ($1)
             ON CONFLICT (email) DO UPDATE SET email = EXCLUDED.email
             RETURNING id, email, created_at",
            email,
        )
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query!(
            "INSERT INTO sessions (token_hash, account_id, expires_at)
             VALUES ($1, $2, now() + make_interval(secs => $3))",
            &session[..],
            account.id,
            session_ttl.as_secs_f64(),
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(account))
    }

    /// The account behind an unexpired session. Reads the primary so a session works right after sign-in.
    pub async fn session_account(&self, session: &TokenHash) -> Result<Option<Account>, Error> {
        Ok(sqlx::query_as!(
            Account,
            "SELECT accounts.id, accounts.email, accounts.created_at
             FROM sessions JOIN accounts ON accounts.id = sessions.account_id
             WHERE sessions.token_hash = $1 AND sessions.expires_at > now()",
            &session[..],
        )
        .fetch_optional(self.write())
        .await?)
    }

    pub async fn end_session(&self, session: &TokenHash) -> Result<(), Error> {
        sqlx::query!("DELETE FROM sessions WHERE token_hash = $1", &session[..])
            .execute(self.write())
            .await?;
        Ok(())
    }

    /// Deletes expired links and sessions; returns how many rows went.
    pub async fn sweep_expired(&self) -> Result<u64, Error> {
        let links = sqlx::query!("DELETE FROM magic_links WHERE expires_at <= now()")
            .execute(self.write())
            .await?
            .rows_affected();
        let sessions = sqlx::query!("DELETE FROM sessions WHERE expires_at <= now()")
            .execute(self.write())
            .await?
            .rows_affected();
        Ok(links + sessions)
    }
}
