use std::time::Duration;

use time::OffsetDateTime;
use uuid::Uuid;

use crate::grants::lock_parties;
use crate::{Db, Error, Gone, TokenHash};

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
pub enum Redemption {
    /// The code was live and is now spent.
    Redeemed(RedeemedCode),
    /// The code was spent before, so it leaked. The refresh family its first redemption created is gone.
    Replayed,
    /// Unknown or expired.
    Invalid,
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
    pub async fn create_authorization_code(
        &self,
        code_hash: &TokenHash,
        grant: &CodeGrant,
        ttl: Duration,
    ) -> Result<Result<(), Gone>, Error> {
        let mut tx = self.write().begin().await?;
        if let Err(gone) = lock_parties(&mut tx, grant.account_id, grant.client_id).await? {
            return Ok(Err(gone));
        }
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
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Ok(()))
    }

    /// Spends an unexpired code. A spent code is kept until it expires, so presenting it again
    /// revokes the refresh family its first redemption created (RFC 6749 §4.1.2).
    pub async fn redeem_authorization_code(
        &self,
        code_hash: &TokenHash,
    ) -> Result<Redemption, Error> {
        let row = sqlx::query!(
            "WITH code AS (
                 UPDATE authorization_codes SET redeemed_at = now()
                 WHERE code_hash = $1 AND redeemed_at IS NULL AND expires_at > now()
                 RETURNING *
             )
             SELECT code.client_id, code.account_id, code.redirect_uri, code.scope,
                    code.code_challenge, code.nonce, code.auth_time, accounts.email
             FROM code JOIN accounts ON accounts.id = code.account_id",
            &code_hash[..],
        )
        .fetch_optional(self.write())
        .await?;
        if let Some(row) = row {
            return Ok(Redemption::Redeemed(RedeemedCode {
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
            }));
        }
        let mut tx = self.write().begin().await?;
        let spent = sqlx::query!(
            r#"DELETE FROM authorization_codes WHERE code_hash = $1
               RETURNING redeemed_at IS NOT NULL AS "redeemed!", refresh_family_id"#,
            &code_hash[..],
        )
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(family_id) = spent.as_ref().and_then(|spent| spent.refresh_family_id) {
            // Its own statement, so it sees a family committed while the delete above waited on the code.
            sqlx::query!("DELETE FROM refresh_tokens WHERE family_id = $1", family_id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(if spent.is_some_and(|spent| spent.redeemed) {
            Redemption::Replayed
        } else {
            Redemption::Invalid
        })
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

    /// Whether [`Db::rotate_signing_key`] would store a successor now: lets callers skip minting
    /// one, which is costly, on every tick but the one in 30 days that needs it.
    pub async fn rotation_due(&self, policy: RotationPolicy) -> Result<bool, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT NOT (coalesce(bool_or(created_at > now() - make_interval(secs => $1)), false)
                       AND count(*) FILTER (WHERE retires_at IS NULL OR retires_at > now()) > 0) AS "due!"
               FROM signing_keys"#,
            policy.rotate_after.as_secs_f64(),
        )
        .fetch_one(self.write())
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
