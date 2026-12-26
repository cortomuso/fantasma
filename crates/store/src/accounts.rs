use std::time::Duration;

use sqlx::postgres::PgArguments;
use sqlx::query::Query;
use sqlx::{PgConnection, PgPool, Postgres};
use time::OffsetDateTime;
use tokio::time::Instant;
use uuid::Uuid;

use crate::{Db, Error};

/// SHA-256 of a secret token. The tokens themselves are never stored.
pub type TokenHash = [u8; 32];

/// Most rows one sweep statement deletes.
pub const SWEEP_BATCH: i64 = 1_000;

/// How long sign-in and sign-out wait for the replica to catch up. They look again after
/// `REPLICA_POLL`, doubling the gap up to `REPLICA_POLL_MAX`: at most about 15 looks per wait.
pub const REPLICA_WAIT: Duration = Duration::from_secs(2);
const REPLICA_POLL: Duration = Duration::from_millis(10);
const REPLICA_POLL_MAX: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: Uuid,
    pub email: String,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignIn {
    pub account: Account,
    pub return_to: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub account: Account,
    /// When the holder proved control of the address: the `auth_time` claim.
    pub authenticated_at: OffsetDateTime,
    /// Time since `authenticated_at` by the database clock, so freshness checks agree across instances.
    pub age: Duration,
}

impl Db {
    /// Stores a sign-in link for `email` unless one was issued within `cooldown`.
    /// Returns whether the link was stored and should be sent.
    pub async fn issue_magic_link(
        &self,
        token_hash: &TokenHash,
        email: &str,
        return_to: Option<&str>,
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
            "INSERT INTO magic_links (token_hash, email, return_to, expires_at)
             SELECT $1, $2, $3, now() + make_interval(secs => $4)
             WHERE NOT EXISTS (
                 SELECT 1 FROM magic_links
                 WHERE email = $2 AND created_at > now() - make_interval(secs => $5)
             )",
            &token_hash[..],
            email,
            return_to,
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

    /// The address an unexpired sign-in link signs in to, without consuming it. Reads the primary,
    /// where a link sent a moment ago already is.
    pub async fn magic_link_email(&self, link: &TokenHash) -> Result<Option<String>, Error> {
        Ok(sqlx::query_scalar!(
            "SELECT email FROM magic_links WHERE token_hash = $1 AND expires_at > now()",
            &link[..],
        )
        .fetch_optional(self.write())
        .await?)
    }

    /// Ends every session of an account, the caller's own `session` among them, and waits for the
    /// replica to drop it; the others went in the same commit. Fails like [`Db::end_session`].
    pub async fn end_all_sessions(
        &self,
        account_id: Uuid,
        session: &TokenHash,
    ) -> Result<(), Error> {
        sqlx::query!("DELETE FROM sessions WHERE account_id = $1", account_id)
            .execute(self.write())
            .await?;
        self.await_replica(session, false).await
    }

    /// Consumes an unexpired sign-in link, creating its account on first use, and opens a session.
    /// Returns `None` when the link is unknown, used or expired, or goes with its account. The
    /// account is taken before the link is spent, as in its deletion.
    pub async fn sign_in_with_magic_link(
        &self,
        link: &TokenHash,
        session: &TokenHash,
        session_ttl: Duration,
    ) -> Result<Option<SignIn>, Error> {
        let mut tx = self.write().begin().await?;
        let Some(email) = sqlx::query_scalar!(
            "SELECT email FROM magic_links WHERE token_hash = $1 AND expires_at > now()",
            &link[..],
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        // A separate SELECT, not a CTE: its fresh snapshot sees an account a concurrent sign-in
        // just committed, and returning accounts are only locked, never rewritten.
        let created = sqlx::query_as!(
            Account,
            "INSERT INTO accounts (email) VALUES ($1)
             ON CONFLICT (email) DO NOTHING
             RETURNING id, email, created_at",
            email,
        )
        .fetch_optional(&mut *tx)
        .await?;
        let account = match created {
            None => {
                sqlx::query_as!(
                    Account,
                    "SELECT id, email, created_at FROM accounts WHERE email = $1 FOR KEY SHARE",
                    email,
                )
                .fetch_optional(&mut *tx)
                .await?
            }
            created => created,
        };
        let Some(account) = account else {
            return Ok(None);
        };
        let Some(return_to) = sqlx::query_scalar!(
            "DELETE FROM magic_links WHERE token_hash = $1 AND expires_at > now()
             RETURNING return_to",
            &link[..],
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        open_session(&mut tx, account.id, session, session_ttl).await?;
        tx.commit().await?;
        self.await_sign_in(session).await;
        Ok(Some(SignIn { account, return_to }))
    }

    /// The unexpired session behind a token, read from the replica only, so an unknown token costs
    /// the primary nothing. Sign-out waits for the replica, so a miss after it is final; a sign-in
    /// whose wait gave up can miss too, which [`Db::fresh_session`] covers.
    pub async fn session(&self, session: &TokenHash) -> Result<Option<Session>, Error> {
        session_on(self.read(), session).await
    }

    /// Like [`Db::session`], but a miss falls back to the primary: for a browser that signed in
    /// moments ago, before the replica caught up. Sign-out deletes on the primary first, so the
    /// fallback never revives an ended session.
    pub async fn fresh_session(&self, session: &TokenHash) -> Result<Option<Session>, Error> {
        match self.session(session).await? {
            None => session_on(self.write(), session).await,
            found => Ok(found),
        }
    }

    /// Ends a session and waits until the replica, which `session()` reads, stops accepting it.
    /// Fails when the replica does not confirm, so a caller never reports a sign-out that a
    /// lagging replica would still honour. Ending again is harmless, so the caller can retry.
    pub async fn end_session(&self, session: &TokenHash) -> Result<(), Error> {
        sqlx::query!("DELETE FROM sessions WHERE token_hash = $1", &session[..])
            .execute(self.write())
            .await?;
        self.await_replica(session, false).await
    }

    /// Failing after a sign-in commits would strand the user: what they signed in with is spent.
    /// Until the replica catches up, [`Db::fresh_session`] finds the session on the primary.
    pub(crate) async fn await_sign_in(&self, session: &TokenHash) {
        if let Err(error) = self.await_replica(session, true).await {
            tracing::warn!(%error, "sign-in not yet on the replica");
        }
    }

    /// Waits until the replica sees the session as live or ended, so the request after a sign-in
    /// or sign-out sees it too. Fails on a replica error or after `REPLICA_WAIT`.
    pub(crate) async fn await_replica(&self, session: &TokenHash, live: bool) -> Result<(), Error> {
        let Some(replica) = &self.replica else {
            return Ok(());
        };
        let deadline = Instant::now() + REPLICA_WAIT;
        let mut poll = REPLICA_POLL;
        loop {
            if session_on(replica, session).await?.is_some() == live {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Error::ReplicaBehind);
            }
            tokio::time::sleep(poll.min(deadline.saturating_duration_since(Instant::now()))).await;
            poll = (poll * 2).min(REPLICA_POLL_MAX);
        }
    }

    pub async fn account(&self, id: Uuid) -> Result<Option<Account>, Error> {
        Ok(sqlx::query_as!(
            Account,
            "SELECT id, email, created_at FROM accounts WHERE id = $1",
            id
        )
        .fetch_optional(self.read())
        .await?)
    }

    /// Deletes expired links, sessions, passkey ceremonies, authorization codes and refresh tokens,
    /// and retired signing keys;
    /// returns how many rows went. Each statement deletes at most [`SWEEP_BATCH`] rows, so a backlog
    /// never holds its locks or writes its WAL in one burst, and concurrent sweeps skip each other's rows.
    pub async fn sweep_expired(&self) -> Result<u64, Error> {
        let statements: [fn() -> Query<'static, Postgres, PgArguments>; 6] = [
            || {
                sqlx::query!(
                    "DELETE FROM magic_links WHERE token_hash IN (
                         SELECT token_hash FROM magic_links WHERE expires_at <= now()
                         LIMIT $1 FOR UPDATE SKIP LOCKED)",
                    SWEEP_BATCH,
                )
            },
            || {
                sqlx::query!(
                    "DELETE FROM sessions WHERE token_hash IN (
                         SELECT token_hash FROM sessions WHERE expires_at <= now()
                         LIMIT $1 FOR UPDATE SKIP LOCKED)",
                    SWEEP_BATCH,
                )
            },
            || {
                sqlx::query!(
                    "DELETE FROM authorization_codes WHERE code_hash IN (
                         SELECT code_hash FROM authorization_codes WHERE expires_at <= now()
                         LIMIT $1 FOR UPDATE SKIP LOCKED)",
                    SWEEP_BATCH,
                )
            },
            || {
                sqlx::query!(
                    "DELETE FROM signing_keys WHERE kid IN (
                         SELECT kid FROM signing_keys WHERE retires_at <= now()
                         LIMIT $1 FOR UPDATE SKIP LOCKED)",
                    SWEEP_BATCH,
                )
            },
            || {
                sqlx::query!(
                    "DELETE FROM webauthn_ceremonies WHERE id IN (
                         SELECT id FROM webauthn_ceremonies WHERE expires_at <= now()
                         LIMIT $1 FOR UPDATE SKIP LOCKED)",
                    SWEEP_BATCH,
                )
            },
            || {
                sqlx::query!(
                    "DELETE FROM refresh_tokens WHERE family_id IN (
                         SELECT family_id FROM refresh_tokens WHERE expires_at <= now()
                         LIMIT $1 FOR UPDATE SKIP LOCKED)",
                    SWEEP_BATCH,
                )
            },
        ];
        let mut swept = 0;
        for delete in statements {
            loop {
                let deleted = delete().execute(self.write()).await?.rows_affected();
                swept += deleted;
                if deleted < SWEEP_BATCH.unsigned_abs() {
                    break;
                }
            }
        }
        Ok(swept)
    }
}

pub(crate) async fn open_session(
    tx: &mut PgConnection,
    account_id: Uuid,
    session: &TokenHash,
    ttl: Duration,
) -> Result<(), Error> {
    sqlx::query!(
        "INSERT INTO sessions (token_hash, account_id, expires_at)
         VALUES ($1, $2, now() + make_interval(secs => $3))",
        &session[..],
        account_id,
        ttl.as_secs_f64(),
    )
    .execute(tx)
    .await?;
    Ok(())
}

async fn session_on(pool: &PgPool, session: &TokenHash) -> Result<Option<Session>, Error> {
    let row = sqlx::query!(
        "SELECT accounts.id, accounts.email, accounts.created_at,
                sessions.created_at AS authenticated_at,
                extract(epoch FROM now() - sessions.created_at)::float8 AS \"age!\"
         FROM sessions JOIN accounts ON accounts.id = sessions.account_id
         WHERE sessions.token_hash = $1 AND sessions.expires_at > now()",
        &session[..],
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|row| Session {
        account: Account {
            id: row.id,
            email: row.email,
            created_at: row.created_at,
        },
        authenticated_at: row.authenticated_at,
        age: Duration::try_from_secs_f64(row.age).unwrap_or_default(),
    }))
}
