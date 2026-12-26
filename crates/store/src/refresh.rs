use std::time::Duration;

use time::OffsetDateTime;
use uuid::Uuid;

use crate::{Db, Error, TokenHash};

/// What a refresh token family stands for, fixed when it is created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshGrant {
    pub client_id: Uuid,
    pub account_id: Uuid,
    pub scope: String,
    pub auth_time: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshLifetime {
    /// How long a token stays usable without being rotated.
    pub idle: Duration,
    /// How long a family lives from its first token, however often it rotates.
    pub absolute: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rotation {
    /// The presented secret was current; the family now answers only to the new one.
    Rotated { grant: RefreshGrant, email: String },
    /// The family is live but the secret is stale: an old token was replayed, so the family is gone.
    Replayed,
    /// Unknown, expired, or issued to another client.
    Invalid,
    /// The requested scope goes beyond the grant; the presented secret stays current.
    Widened,
}

/// A live refresh token, as introspection reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveRefresh {
    pub grant: RefreshGrant,
    pub rotated_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
}

impl Db {
    /// Starts the family that redeeming `code_hash` grants and records it on the code, so presenting
    /// the code again revokes the family. Returns false, creating nothing, when a second presentation
    /// already deleted the code, or it went with its account or client, which are locked before it
    /// as in their deletion.
    pub async fn create_refresh_family(
        &self,
        code_hash: &TokenHash,
        family_id: Uuid,
        token_hash: &TokenHash,
        grant: &RefreshGrant,
        lifetime: &RefreshLifetime,
    ) -> Result<bool, Error> {
        let created = sqlx::query!(
            "WITH parties AS (
                 SELECT FROM accounts, clients WHERE accounts.id = $5 AND clients.id = $4 FOR KEY SHARE
             ), code AS (
                 UPDATE authorization_codes SET refresh_family_id = $1
                 FROM parties WHERE code_hash = $2 RETURNING 1
             )
             INSERT INTO refresh_tokens
                 (family_id, token_hash, client_id, account_id, scope, auth_time, expires_at, absolute_expires_at)
             SELECT $1, $3, $4, $5, $6, $7,
                    now() + make_interval(secs => least($8::float8, $9::float8)), now() + make_interval(secs => $9)
             FROM code",
            family_id,
            &code_hash[..],
            &token_hash[..],
            grant.client_id,
            grant.account_id,
            grant.scope,
            grant.auth_time,
            lifetime.idle.as_secs_f64(),
            lifetime.absolute.as_secs_f64(),
        )
        .execute(self.write())
        .await?
        .rows_affected();
        Ok(created == 1)
    }

    /// Swaps the family's current secret `presented` for `next`. Concurrent rotations serialize on
    /// the family row, so of two requests racing with the same token one rotates and the other,
    /// now holding a stale secret, revokes the family: replay detection cannot tell them apart.
    /// Only the owning client can trigger replay detection. `narrow` is the space-separated scope
    /// the caller wants for this access token; anything outside the grant refuses the rotation.
    pub async fn rotate_refresh_token(
        &self,
        family_id: Uuid,
        presented: &TokenHash,
        next: &TokenHash,
        client_id: Uuid,
        narrow: Option<&str>,
        idle: Duration,
    ) -> Result<Rotation, Error> {
        let mut tx = self.write().begin().await?;
        let Some(family) = sqlx::query!(
            r#"SELECT refresh_tokens.token_hash, refresh_tokens.client_id, refresh_tokens.account_id,
                      refresh_tokens.scope, refresh_tokens.auth_time, accounts.email,
                      refresh_tokens.expires_at > now() AS "live!"
               FROM refresh_tokens JOIN accounts ON accounts.id = refresh_tokens.account_id
               WHERE refresh_tokens.family_id = $1
               FOR UPDATE OF refresh_tokens"#,
            family_id,
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(Rotation::Invalid);
        };
        if family.client_id != client_id {
            return Ok(Rotation::Invalid);
        }
        if family.token_hash != presented[..] {
            sqlx::query!("DELETE FROM refresh_tokens WHERE family_id = $1", family_id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Ok(Rotation::Replayed);
        }
        if !family.live {
            return Ok(Rotation::Invalid);
        }
        if narrow.is_some_and(|narrow| {
            narrow
                .split(' ')
                .any(|scope| !family.scope.split(' ').any(|granted| granted == scope))
        }) {
            return Ok(Rotation::Widened);
        }
        sqlx::query!(
            "UPDATE refresh_tokens
             SET token_hash = $2, rotated_at = now(),
                 expires_at = least(now() + make_interval(secs => $3), absolute_expires_at)
             WHERE family_id = $1",
            family_id,
            &next[..],
            idle.as_secs_f64(),
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Rotation::Rotated {
            grant: RefreshGrant {
                client_id: family.client_id,
                account_id: family.account_id,
                scope: family.scope,
                auth_time: family.auth_time,
            },
            email: family.email,
        })
    }

    /// Ends a client's refresh token family. Returns whether there was one to end.
    ///
    /// Any token of the family will do, stale or current, as the secret is never checked: a stale
    /// token presented to [`Db::rotate_refresh_token`] ends the family through replay detection
    /// anyway, so requiring the current secret here would protect nothing.
    pub async fn revoke_refresh_family(
        &self,
        family_id: Uuid,
        client_id: Uuid,
    ) -> Result<bool, Error> {
        let revoked = sqlx::query!(
            "DELETE FROM refresh_tokens WHERE family_id = $1 AND client_id = $2",
            family_id,
            client_id,
        )
        .execute(self.write())
        .await?
        .rows_affected();
        Ok(revoked == 1)
    }

    /// The family behind a current, unexpired secret.
    pub async fn active_refresh_token(
        &self,
        family_id: Uuid,
        token_hash: &TokenHash,
    ) -> Result<Option<ActiveRefresh>, Error> {
        let row = sqlx::query!(
            "SELECT client_id, account_id, scope, auth_time, rotated_at, expires_at
             FROM refresh_tokens
             WHERE family_id = $1 AND token_hash = $2 AND expires_at > now()",
            family_id,
            &token_hash[..],
        )
        .fetch_optional(self.write())
        .await?;
        Ok(row.map(|row| ActiveRefresh {
            grant: RefreshGrant {
                client_id: row.client_id,
                account_id: row.account_id,
                scope: row.scope,
                auth_time: row.auth_time,
            },
            rotated_at: row.rotated_at,
            expires_at: row.expires_at,
        }))
    }
}
