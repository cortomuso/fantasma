use std::time::Duration;

use time::OffsetDateTime;
use uuid::Uuid;

use crate::accounts::open_session;
use crate::fantavoti::lock_account;
use crate::{Account, Db, Error, TokenHash};

/// Most passkeys one account may hold, so a hijacked session cannot grow a list without bound.
pub const MAX_PASSKEYS: i64 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ceremony {
    /// Adding a passkey to the signed-in account.
    Register,
    /// Signing in with a passkey the browser finds; the account is not known until it answers.
    Authenticate,
}

impl Ceremony {
    fn as_str(self) -> &'static str {
        match self {
            Self::Register => "register",
            Self::Authenticate => "authenticate",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Passkey {
    pub id: Uuid,
    pub name: String,
    pub credential_id: Vec<u8>,
    pub created_at: OffsetDateTime,
    pub last_used_at: Option<OffsetDateTime>,
}

/// A passkey as sign-in needs it: whose it is and the credential to verify against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasskeyCredential {
    pub id: Uuid,
    pub account_id: Uuid,
    /// The serialised credential, JSON.
    pub credential: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Added {
    Added(Passkey),
    /// Some account already holds this credential.
    Duplicate,
    /// The account holds [`MAX_PASSKEYS`] already.
    Full,
    NoSuchAccount,
}

impl Db {
    /// Keeps the state (JSON) of a passkey being added to `account_id` until `ttl` passes or it is
    /// taken. Returns the ceremony's id, or `None` when there is no such account.
    pub async fn start_registration_ceremony(
        &self,
        account_id: Uuid,
        state: &str,
        ttl: Duration,
    ) -> Result<Option<Uuid>, Error> {
        Ok(sqlx::query_scalar!(
            "INSERT INTO webauthn_ceremonies (kind, account_id, state, expires_at)
             SELECT $1, id, $3::text::jsonb, now() + make_interval(secs => $4)
             FROM accounts WHERE id = $2 FOR KEY SHARE
             RETURNING id",
            Ceremony::Register.as_str(),
            account_id,
            state,
            ttl.as_secs_f64(),
        )
        .fetch_optional(self.write())
        .await?)
    }

    /// Keeps the state (JSON) of a sign-in until `ttl` passes or it is taken. Returns the
    /// ceremony's id.
    pub async fn start_sign_in_ceremony(&self, state: &str, ttl: Duration) -> Result<Uuid, Error> {
        Ok(sqlx::query_scalar!(
            "INSERT INTO webauthn_ceremonies (kind, state, expires_at)
             VALUES ($1, $2::text::jsonb, now() + make_interval(secs => $3))
             RETURNING id",
            Ceremony::Authenticate.as_str(),
            state,
            ttl.as_secs_f64(),
        )
        .fetch_one(self.write())
        .await?)
    }

    /// Consumes an unexpired ceremony of `kind` started for `account_id`; each is answered once.
    pub async fn take_ceremony(
        &self,
        id: Uuid,
        kind: Ceremony,
        account_id: Option<Uuid>,
    ) -> Result<Option<String>, Error> {
        Ok(sqlx::query_scalar!(
            "DELETE FROM webauthn_ceremonies
             WHERE id = $1 AND kind = $2 AND account_id IS NOT DISTINCT FROM $3
               AND expires_at > now()
             RETURNING state::text AS \"state!\"",
            id,
            kind.as_str(),
            account_id,
        )
        .fetch_optional(self.write())
        .await?)
    }

    /// Registers a credential to `account_id` unless another account holds it or this one is full.
    pub async fn add_passkey(
        &self,
        account_id: Uuid,
        credential_id: &[u8],
        name: &str,
        credential: &str,
    ) -> Result<Added, Error> {
        let mut tx = self.write().begin().await?;
        // Serializes additions to one account so concurrent ones cannot all pass the cap.
        if !lock_account(&mut tx, account_id).await? {
            return Ok(Added::NoSuchAccount);
        }
        let held = sqlx::query_scalar!(
            "SELECT count(*) AS \"count!\" FROM passkeys WHERE account_id = $1",
            account_id
        )
        .fetch_one(&mut *tx)
        .await?;
        if held >= MAX_PASSKEYS {
            return Ok(Added::Full);
        }
        let added = sqlx::query_as!(
            Passkey,
            "INSERT INTO passkeys (account_id, credential_id, name, credential)
             VALUES ($1, $2, $3, $4::text::jsonb)
             ON CONFLICT (credential_id) DO NOTHING
             RETURNING id, name, credential_id, created_at, last_used_at",
            account_id,
            credential_id,
            name,
            credential,
        )
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(added.map_or(Added::Duplicate, Added::Added))
    }

    /// Every passkey `account_id` holds, oldest first; at most [`MAX_PASSKEYS`].
    pub async fn passkeys(&self, account_id: Uuid) -> Result<Vec<Passkey>, Error> {
        Ok(sqlx::query_as!(
            Passkey,
            "SELECT id, name, credential_id, created_at, last_used_at
             FROM passkeys WHERE account_id = $1 ORDER BY id",
            account_id,
        )
        .fetch_all(self.write())
        .await?)
    }

    pub async fn passkey_credential(
        &self,
        credential_id: &[u8],
    ) -> Result<Option<PasskeyCredential>, Error> {
        Ok(sqlx::query_as!(
            PasskeyCredential,
            "SELECT id, account_id, credential::text AS \"credential!\"
             FROM passkeys WHERE credential_id = $1",
            credential_id,
        )
        .fetch_optional(self.write())
        .await?)
    }

    /// Records a verified use of a passkey, storing its `updated` credential (a newer signature
    /// counter) if any, and opens a session for its account. `None` when the passkey was removed
    /// while the browser was signing. The account is locked before the passkey, as in its deletion.
    pub async fn sign_in_with_passkey(
        &self,
        passkey_id: Uuid,
        updated: Option<&str>,
        session: &TokenHash,
        session_ttl: Duration,
    ) -> Result<Option<Account>, Error> {
        let mut tx = self.write().begin().await?;
        let Some(account) = sqlx::query_as!(
            Account,
            "WITH account AS (
                 SELECT id, email, created_at FROM accounts
                 WHERE id = (SELECT account_id FROM passkeys WHERE id = $1)
                 FOR KEY SHARE
             )
             UPDATE passkeys SET last_used_at = now(),
                                 credential = coalesce($2::text::jsonb, credential)
             FROM account WHERE passkeys.id = $1
             RETURNING account.id, account.email, account.created_at",
            passkey_id,
            updated,
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        open_session(&mut tx, account.id, session, session_ttl).await?;
        tx.commit().await?;
        self.await_sign_in(session).await;
        Ok(Some(account))
    }

    /// Returns whether `account_id` held the passkey.
    pub async fn remove_passkey(&self, account_id: Uuid, id: Uuid) -> Result<bool, Error> {
        Ok(sqlx::query!(
            "DELETE FROM passkeys WHERE account_id = $1 AND id = $2",
            account_id,
            id,
        )
        .execute(self.write())
        .await?
        .rows_affected()
            == 1)
    }
}
