use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::changes::{Change, record};
use crate::leagues::{lock, permitted};
use crate::scoring::requeue;
use crate::{Db, Error, LeagueSeason, Refusal, Role};

/// One version of a league season's rules. The document is stored as given, once checked by
/// `fantasma_domain::Rules`; the store does not read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RulesVersion {
    pub version: i32,
    pub effective_from_matchday: i16,
    pub schema_version: i16,
    /// JSON text.
    pub document: String,
    /// The member who published it.
    pub created_by: Uuid,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Published {
    Published(RulesVersion),
    /// The registry season has no such matchday.
    NoSuchMatchday,
    /// The matchday, or a later one the rules would reach, has kicked off: its rules are settled.
    Started,
}

impl Db {
    /// The league season, when it belongs to `league_id`.
    pub async fn league_season(
        &self,
        league_id: Uuid,
        league_season_id: Uuid,
    ) -> Result<Option<LeagueSeason>, Error> {
        Ok(sqlx::query_as!(
            LeagueSeason,
            "SELECT id, season_id, created_at FROM league_seasons WHERE id = $1 AND league_id = $2",
            league_season_id,
            league_id,
        )
        .fetch_optional(self.write())
        .await?)
    }

    /// Publishes the next version of a league season's rules, applying from
    /// `effective_from_matchday` on. Owner and admins; refused when that matchday or any later
    /// one has started.
    pub async fn publish_rules(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        league_season_id: Uuid,
        effective_from_matchday: i16,
        schema_version: i16,
        document: &str,
    ) -> Result<Result<Published, Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let (caller, _) = lock(&mut tx, league_id, account_id, None).await?;
        let caller = match permitted(caller, Role::runs_the_league) {
            Ok(caller) => caller,
            Err(refusal) => return Ok(Err(refusal)),
        };
        // Locking the league season numbers its versions one publication at a time.
        let Some(season_id) = sqlx::query_scalar!(
            "SELECT season_id FROM league_seasons
             WHERE id = $1 AND league_id = $2
             FOR NO KEY UPDATE",
            league_season_id,
            league_id,
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(Err(Refusal::NotFound));
        };
        // A version governs its matchday and every later one until a newer version, so none of
        // them may have started: rounds get postponed, so a later one can start first.
        let matchdays = sqlx::query!(
            r#"SELECT coalesce(bool_or(number = $2), false) AS "exists!",
                      coalesce(bool_or(starts_at <= statement_timestamp()), false) AS "started!"
               FROM matchday_starts WHERE season_id = $1 AND number >= $2"#,
            season_id,
            effective_from_matchday,
        )
        .fetch_one(&mut *tx)
        .await?;
        if !matchdays.exists {
            return Ok(Ok(Published::NoSuchMatchday));
        }
        let started = matchdays.started;
        if started {
            return Ok(Ok(Published::Started));
        }
        let rules = sqlx::query_as!(
            RulesVersion,
            r#"INSERT INTO league_rules (league_season_id, version, effective_from_matchday,
                                         schema_version, document, created_by)
               SELECT $1, coalesce(max(version), 0) + 1, $2, $3, $4::text::jsonb, $5
               FROM league_rules WHERE league_season_id = $1
               RETURNING version, effective_from_matchday, schema_version,
                         document::text AS "document!", created_by, created_at"#,
            league_season_id,
            effective_from_matchday,
            schema_version,
            document,
            caller.id,
        )
        .fetch_one(&mut *tx)
        .await?;
        // A matchday put off after it was played may have a set for this formula.
        requeue(&mut tx, league_season_id, effective_from_matchday).await?;
        let change = Change::RulesPublished {
            league_season_id,
            version: rules.version,
        };
        record(&mut tx, league_id, &change).await?;
        tx.commit().await?;
        Ok(Ok(Published::Published(rules)))
    }

    /// A page of the league season's rules versions, oldest first, after `after`.
    pub async fn rules_versions(
        &self,
        league_season_id: Uuid,
        after: Option<i32>,
        limit: i64,
    ) -> Result<Vec<RulesVersion>, Error> {
        Ok(sqlx::query_as!(
            RulesVersion,
            r#"SELECT version, effective_from_matchday, schema_version,
                      document::text AS "document!", created_by, created_at
               FROM league_rules
               WHERE league_season_id = $1 AND ($2::integer IS NULL OR version > $2)
               ORDER BY version
               LIMIT $3"#,
            league_season_id,
            after,
            limit,
        )
        .fetch_all(self.read())
        .await?)
    }

    pub async fn rules_version(
        &self,
        league_season_id: Uuid,
        version: i32,
    ) -> Result<Option<RulesVersion>, Error> {
        Ok(sqlx::query_as!(
            RulesVersion,
            r#"SELECT version, effective_from_matchday, schema_version,
                      document::text AS "document!", created_by, created_at
               FROM league_rules WHERE league_season_id = $1 AND version = $2"#,
            league_season_id,
            version,
        )
        .fetch_optional(self.read())
        .await?)
    }

    /// The league season's newest version, whichever matchday it applies from. A league season
    /// has rules from the transaction that creates it, so the replica not having any only means it
    /// lags: then the primary answers.
    pub async fn newest_rules(
        &self,
        league_season_id: Uuid,
    ) -> Result<Option<RulesVersion>, Error> {
        if let Some(rules) = newest_rules(self.read(), league_season_id).await? {
            return Ok(Some(rules));
        }
        newest_rules(self.write(), league_season_id).await
    }

    /// The rules a matchday is played under: the newest version that applies from it or earlier.
    pub async fn rules_for_matchday(
        &self,
        league_season_id: Uuid,
        matchday: i16,
    ) -> Result<Option<RulesVersion>, Error> {
        Ok(sqlx::query_as!(
            RulesVersion,
            r#"SELECT version AS "version!", effective_from_matchday AS "effective_from_matchday!",
                      schema_version AS "schema_version!", document::text AS "document!",
                      created_by AS "created_by!", created_at AS "created_at!"
               FROM rules_in_effect($1, $2)"#,
            league_season_id,
            matchday,
        )
        .fetch_optional(self.read())
        .await?)
    }
}

async fn newest_rules(
    pool: &PgPool,
    league_season_id: Uuid,
) -> Result<Option<RulesVersion>, Error> {
    Ok(sqlx::query_as!(
        RulesVersion,
        r#"SELECT version, effective_from_matchday, schema_version,
                  document::text AS "document!", created_by, created_at
           FROM league_rules WHERE league_season_id = $1
           ORDER BY version DESC
           LIMIT 1"#,
        league_season_id,
    )
    .fetch_optional(pool)
    .await?)
}
