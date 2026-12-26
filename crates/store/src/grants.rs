use time::OffsetDateTime;
use uuid::Uuid;

use crate::{Db, Error};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub client_id: Uuid,
    pub client_name: String,
    pub scopes: Vec<String>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

impl Db {
    /// The scopes `account_id` has allowed `client_id`, if any.
    pub async fn granted_scopes(
        &self,
        account_id: Uuid,
        client_id: Uuid,
    ) -> Result<Option<Vec<String>>, Error> {
        Ok(sqlx::query_scalar!(
            "SELECT scopes FROM grants WHERE account_id = $1 AND client_id = $2",
            account_id,
            client_id,
        )
        .fetch_optional(self.write())
        .await?)
    }

    /// Adds `scopes` to what `account_id` allows `client_id`; consent only ever widens a grant.
    pub async fn save_grant(
        &self,
        account_id: Uuid,
        client_id: Uuid,
        scopes: &[String],
    ) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO grants (account_id, client_id, scopes)
             VALUES ($1, $2, ARRAY(SELECT DISTINCT unnest($3::text[]) ORDER BY 1))
             ON CONFLICT (account_id, client_id) DO UPDATE SET
                 scopes = ARRAY(SELECT DISTINCT unnest(grants.scopes || EXCLUDED.scopes) ORDER BY 1),
                 updated_at = now()",
            account_id,
            client_id,
            scopes,
        )
        .execute(self.write())
        .await?;
        Ok(())
    }

    /// A page of `account_id`'s grants ordered by client, starting after `after`.
    pub async fn grants(
        &self,
        account_id: Uuid,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<Grant>, Error> {
        Ok(sqlx::query_as!(
            Grant,
            "SELECT grants.client_id, clients.name AS client_name, grants.scopes,
                    grants.created_at, grants.updated_at
             FROM grants JOIN clients ON clients.id = grants.client_id
             WHERE grants.account_id = $1 AND ($2::uuid IS NULL OR grants.client_id > $2)
             ORDER BY grants.client_id
             LIMIT $3",
            account_id,
            after,
            limit,
        )
        .fetch_all(self.write())
        .await?)
    }

    /// Withdraws everything `account_id` allowed `client_id`: the grant, its refresh token families
    /// and any code not yet redeemed. Access tokens already issued lapse within their lifetime.
    /// Returns whether there was a grant. The account and the client are locked first, as in their
    /// deletion, and codes go before tokens, so a code being exchanged leaves no family behind.
    pub async fn revoke_grant(&self, account_id: Uuid, client_id: Uuid) -> Result<bool, Error> {
        let mut tx = self.write().begin().await?;
        let parties = sqlx::query!(
            "SELECT FROM accounts, clients WHERE accounts.id = $1 AND clients.id = $2 FOR KEY SHARE",
            account_id,
            client_id,
        )
        .fetch_optional(&mut *tx)
        .await?;
        if parties.is_none() {
            return Ok(false);
        }
        let revoked = sqlx::query!(
            "DELETE FROM grants WHERE account_id = $1 AND client_id = $2",
            account_id,
            client_id,
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        sqlx::query!(
            "DELETE FROM authorization_codes WHERE account_id = $1 AND client_id = $2",
            account_id,
            client_id,
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query!(
            "DELETE FROM refresh_tokens WHERE account_id = $1 AND client_id = $2",
            account_id,
            client_id,
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(revoked == 1)
    }
}
