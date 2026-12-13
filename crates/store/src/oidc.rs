use std::time::Duration;

use time::OffsetDateTime;
use uuid::Uuid;

use crate::{Db, Error, TokenHash};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub id: Uuid,
    pub name: String,
    pub redirect_uris: Vec<String>,
    pub secret_hash: Option<Vec<u8>>,
}

/// What an authorization code stands for, fixed when the user approves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeGrant {
    pub client_id: Uuid,
    pub account_id: Uuid,
    pub redirect_uri: String,
    pub scope: String,
    pub code_challenge: String,
    pub nonce: Option<String>,
    pub auth_time: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedeemedCode {
    pub grant: CodeGrant,
    pub email: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredKey {
    pub kid: String,
    pub sealed_pkcs8: Vec<u8>,
    pub activates_at: OffsetDateTime,
    /// Milliseconds from now until `activates_at` by the database clock; negative once active.
    /// Instances schedule activation from this, so their own clock skew does not matter.
    pub activates_in_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RotationPolicy {
    /// Age of the newest key past which a successor is minted.
    pub rotate_after: Duration,
    /// How long a successor is published before it signs, so caches holding the old JWKS learn it first.
    pub publish_ahead: Duration,
    /// How long a predecessor stays published after its successor activates; at least the longest token lifetime.
    pub retire_after: Duration,
}

/// Arbitrary constant naming the advisory lock that serializes rotation across instances.
const ROTATION_LOCK: i64 = 0x6b65_7973;

impl Db {
    pub async fn create_client(
        &self,
        name: &str,
        redirect_uris: &[String],
        secret_hash: Option<&TokenHash>,
    ) -> Result<Client, Error> {
        Ok(sqlx::query_as!(
            Client,
            "INSERT INTO clients (name, redirect_uris, secret_hash) VALUES ($1, $2, $3)
             RETURNING id, name, redirect_uris, secret_hash",
            name,
            redirect_uris,
            secret_hash.map(|hash| &hash[..]),
        )
        .fetch_one(self.write())
        .await?)
    }

    pub async fn client(&self, id: Uuid) -> Result<Option<Client>, Error> {
        Ok(sqlx::query_as!(
            Client,
            "SELECT id, name, redirect_uris, secret_hash FROM clients WHERE id = $1",
            id
        )
        .fetch_optional(self.read())
        .await?)
    }

    pub async fn create_authorization_code(
        &self,
        code_hash: &TokenHash,
        grant: &CodeGrant,
        ttl: Duration,
    ) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO authorization_codes
                 (code_hash, client_id, account_id, redirect_uri, scope, code_challenge, nonce, auth_time, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now() + make_interval(secs => $9))",
            &code_hash[..],
            grant.client_id,
            grant.account_id,
            grant.redirect_uri,
            grant.scope,
            grant.code_challenge,
            grant.nonce,
            grant.auth_time,
            ttl.as_secs_f64(),
        )
        .execute(self.write())
        .await?;
        Ok(())
    }

    /// Consumes an unexpired code. A code is gone after its first redemption, valid or not.
    pub async fn redeem_authorization_code(
        &self,
        code_hash: &TokenHash,
    ) -> Result<Option<RedeemedCode>, Error> {
        let row = sqlx::query!(
            "WITH code AS (
                 DELETE FROM authorization_codes WHERE code_hash = $1 RETURNING *
             )
             SELECT code.client_id, code.account_id, code.redirect_uri, code.scope,
                    code.code_challenge, code.nonce, code.auth_time, accounts.email
             FROM code JOIN accounts ON accounts.id = code.account_id
             WHERE code.expires_at > now()",
            &code_hash[..],
        )
        .fetch_optional(self.write())
        .await?;
        Ok(row.map(|row| RedeemedCode {
            grant: CodeGrant {
                client_id: row.client_id,
                account_id: row.account_id,
                redirect_uri: row.redirect_uri,
                scope: row.scope,
                code_challenge: row.code_challenge,
                nonce: row.nonce,
                auth_time: row.auth_time,
            },
            email: row.email,
        }))
    }

    /// Keys still published, oldest activation first.
    pub async fn signing_keys(&self) -> Result<Vec<StoredKey>, Error> {
        Ok(sqlx::query_as!(
            StoredKey,
            r#"SELECT kid, sealed_pkcs8, activates_at,
                    (extract(epoch FROM activates_at - now()) * 1000)::int8 AS "activates_in_ms!"
             FROM signing_keys
             WHERE retires_at IS NULL OR retires_at > now()
             ORDER BY activates_at"#,
        )
        .fetch_all(self.write())
        .await?)
    }

    /// Stores `kid` as the next signing key when the newest key is older than `policy.rotate_after`
    /// or none is published, and schedules its predecessors' retirement. Returns whether it was stored.
    /// Concurrent callers serialize on an advisory lock, so only one successor is ever minted.
    pub async fn rotate_signing_key(
        &self,
        kid: &str,
        sealed_pkcs8: &[u8],
        policy: RotationPolicy,
    ) -> Result<bool, Error> {
        let mut tx = self.write().begin().await?;
        sqlx::query!("SELECT pg_advisory_xact_lock($1)", ROTATION_LOCK)
            .execute(&mut *tx)
            .await?;
        let state = sqlx::query!(
            r#"SELECT
                 coalesce(bool_or(created_at > now() - make_interval(secs => $1)), false) AS "fresh!",
                 count(*) FILTER (WHERE retires_at IS NULL OR retires_at > now()) AS "published!"
               FROM signing_keys"#,
            policy.rotate_after.as_secs_f64(),
        )
        .fetch_one(&mut *tx)
        .await?;
        if state.fresh && state.published > 0 {
            return Ok(false);
        }
        // The first key signs at once; there is no cached JWKS to wait for.
        let lead = if state.published == 0 {
            0.0
        } else {
            policy.publish_ahead.as_secs_f64()
        };
        let activates_at = sqlx::query_scalar!(
            "INSERT INTO signing_keys (kid, sealed_pkcs8, activates_at)
             VALUES ($1, $2, now() + make_interval(secs => $3))
             RETURNING activates_at",
            kid,
            sealed_pkcs8,
            lead,
        )
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query!(
            "UPDATE signing_keys SET retires_at = $1::timestamptz + make_interval(secs => $2)
             WHERE retires_at IS NULL AND kid <> $3",
            activates_at,
            policy.retire_after.as_secs_f64(),
            kid,
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }
}
