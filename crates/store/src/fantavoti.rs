use std::collections::BTreeMap;

use sqlx::{PgConnection, PgExecutor};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{Db, Error};

/// Most publishers one account may have. None is ever deleted, so this bounds the rows an account
/// can leave behind.
pub const MAX_PUBLISHERS: i64 = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Publisher {
    pub id: Uuid,
    pub name: String,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreatedPublisher {
    Created(Publisher),
    /// The account holds [`MAX_PUBLISHERS`] already.
    Full,
    NoSuchAccount,
}

/// The fantavoti one formula gives the players of a matchday.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fantavoti {
    pub season_id: Uuid,
    pub matchday: i16,
    /// Leagues match it by its exact text.
    pub formula: String,
    /// The publisher expects to add nothing. Only then is a player left out one who did not play.
    pub r#final: bool,
    /// Hundredths by player.
    pub by_player: BTreeMap<Uuid, i32>,
}

/// One version of what a publisher sent for a matchday and a formula.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FantavotiSet {
    pub id: Uuid,
    pub publisher_id: Uuid,
    pub version: i32,
    pub published_at: OffsetDateTime,
    pub fantavoti: Fantavoti,
}

/// What came of publishing fantavoti; only `Published` may have written anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishedFantavoti<E> {
    /// The newest version for the matchday and formula: a new one, or the current one when it
    /// already held these fantavoti.
    Published(FantavotiSet),
    /// The account has no such publisher.
    NoSuchPublisher,
    /// There is no such season, or it has no such matchday.
    NoSuchMatchday,
    NotStarted,
    /// Players no club has had in its squad in the season.
    NotInSeason(Vec<Uuid>),
    /// The formula check turned it down.
    Refused(E),
}

impl Db {
    pub async fn create_publisher(
        &self,
        account_id: Uuid,
        name: &str,
    ) -> Result<CreatedPublisher, Error> {
        let mut tx = self.write().begin().await?;
        if !lock_account(&mut tx, account_id).await? {
            return Ok(CreatedPublisher::NoSuchAccount);
        }
        let held = sqlx::query_scalar!(
            r#"SELECT count(*) AS "count!" FROM publishers WHERE account_id = $1"#,
            account_id,
        )
        .fetch_one(&mut *tx)
        .await?;
        if held >= MAX_PUBLISHERS {
            return Ok(CreatedPublisher::Full);
        }
        let publisher = sqlx::query_as!(
            Publisher,
            "INSERT INTO publishers (account_id, name) VALUES ($1, $2)
             RETURNING id, name, created_at",
            account_id,
            name,
        )
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(CreatedPublisher::Created(publisher))
    }

    /// Every publisher the account has, oldest first; at most [`MAX_PUBLISHERS`].
    /// Reads the primary: a caller looks here right after creating one.
    pub async fn publishers(&self, account_id: Uuid) -> Result<Vec<Publisher>, Error> {
        let mut connection = self.write().acquire().await?;
        publishers(&mut connection, account_id).await
    }

    /// Publishes the fantavoti of a matchday that has started, as the next version for its
    /// formula, and leaves the leagues a final one serves to be queued for scoring. `check` judges
    /// the formula, and is asked only when no publisher has used it yet.
    pub async fn publish_fantavoti<E>(
        &self,
        account_id: Uuid,
        publisher_id: Uuid,
        fantavoti: Fantavoti,
        check: impl FnOnce(&str) -> Result<(), E>,
    ) -> Result<PublishedFantavoti<E>, Error> {
        let (players, values): (Vec<Uuid>, Vec<i32>) = fantavoti.by_player.iter().unzip();
        let mut tx = self.write().begin().await?;
        // Numbers the publisher's versions one publication at a time.
        if sqlx::query!(
            "SELECT FROM publishers WHERE id = $1 AND account_id = $2 FOR NO KEY UPDATE",
            publisher_id,
            account_id,
        )
        .fetch_optional(&mut *tx)
        .await?
        .is_none()
        {
            return Ok(PublishedFantavoti::NoSuchPublisher);
        }
        let current = sqlx::query!(
            r#"SELECT id, version, published_at,
                      players = $5 AND fantavoti = $6 AND final = $7 AS "same!"
               FROM fantavoti_sets
               WHERE publisher_id = $1 AND season_id = $2 AND matchday = $3
                 AND formula_hash = fantavoto_formula_hash($4)
               ORDER BY version DESC LIMIT 1"#,
            publisher_id,
            fantavoti.season_id,
            fantavoti.matchday,
            fantavoti.formula,
            &players,
            &values,
            fantavoti.r#final,
        )
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(current) = &current
            && current.same
        {
            return Ok(PublishedFantavoti::Published(FantavotiSet {
                id: current.id,
                publisher_id,
                version: current.version,
                published_at: current.published_at,
                fantavoti,
            }));
        }
        match has_started(&mut tx, fantavoti.season_id, fantavoti.matchday).await? {
            None => return Ok(PublishedFantavoti::NoSuchMatchday),
            Some(false) => return Ok(PublishedFantavoti::NotStarted),
            Some(true) => {}
        }
        let strangers = not_in_season(&mut tx, fantavoti.season_id, &players).await?;
        if !strangers.is_empty() {
            return Ok(PublishedFantavoti::NotInSeason(strangers));
        }
        if current.is_none()
            && let Err(refused) = keep_formula(&mut tx, &fantavoti.formula, check).await?
        {
            return Ok(PublishedFantavoti::Refused(refused));
        }
        let set = sqlx::query!(
            "INSERT INTO fantavoti_sets (publisher_id, season_id, matchday, formula_hash, version,
                                         players, fantavoti, final, published_at)
             VALUES ($1, $2, $3, fantavoto_formula_hash($4), $5, $6, $7, $8,
                     statement_timestamp())
             RETURNING id, version, published_at",
            publisher_id,
            fantavoti.season_id,
            fantavoti.matchday,
            fantavoti.formula,
            current.map_or(1, |current| current.version + 1),
            &players,
            &values,
            fantavoti.r#final,
        )
        .fetch_one(&mut *tx)
        .await?;
        if fantavoti.r#final {
            sqlx::query!("INSERT INTO sets_to_queue (set_id) VALUES ($1)", set.id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(PublishedFantavoti::Published(FantavotiSet {
            id: set.id,
            publisher_id,
            version: set.version,
            published_at: set.published_at,
            fantavoti,
        }))
    }

    /// One version a publisher of the account sent.
    pub async fn fantavoti_set(
        &self,
        account_id: Uuid,
        publisher_id: Uuid,
        id: Uuid,
    ) -> Result<Option<FantavotiSet>, Error> {
        if !self.owns_publisher(account_id, publisher_id).await? {
            return Ok(None);
        }
        Ok(self
            .fantavoti_set_by_id(id)
            .await?
            .filter(|set| set.publisher_id == publisher_id))
    }

    pub(crate) async fn owns_publisher(
        &self,
        account_id: Uuid,
        publisher_id: Uuid,
    ) -> Result<bool, Error> {
        Ok(sqlx::query!(
            "SELECT FROM publishers WHERE id = $1 AND account_id = $2",
            publisher_id,
            account_id,
        )
        .fetch_optional(self.write())
        .await?
        .is_some())
    }

    /// The set with this id, for a caller already found to be allowed it. It never changes, so the
    /// replica answers when it has it, and the primary only when it lags.
    pub(crate) async fn fantavoti_set_by_id(
        &self,
        id: Uuid,
    ) -> Result<Option<FantavotiSet>, Error> {
        if let Some(set) = fantavoti_set(self.read(), id).await? {
            return Ok(Some(set));
        }
        fantavoti_set(self.write(), id).await
    }
}

/// Whether the account exists. Holds it until the transaction ends, so its publishers or passkeys
/// can be counted, or its publishers renamed with its memberships before it goes, with none created
/// meanwhile.
pub(crate) async fn lock_account(conn: &mut PgConnection, account_id: Uuid) -> Result<bool, Error> {
    Ok(
        sqlx::query!("SELECT FROM accounts WHERE id = $1 FOR UPDATE", account_id)
            .fetch_optional(conn)
            .await?
            .is_some(),
    )
}

pub(crate) async fn publishers(
    conn: &mut PgConnection,
    account_id: Uuid,
) -> Result<Vec<Publisher>, Error> {
    Ok(sqlx::query_as!(
        Publisher,
        "SELECT id, name, created_at FROM publishers WHERE account_id = $1 ORDER BY id",
        account_id,
    )
    .fetch_all(conn)
    .await?)
}

/// Whether the matchday has started by now; `None` when the season has none with this number.
async fn has_started(
    conn: &mut PgConnection,
    season_id: Uuid,
    matchday: i16,
) -> Result<Option<bool>, Error> {
    Ok(sqlx::query_scalar!(
        r#"SELECT coalesce(starts_at <= statement_timestamp(), false) AS "started!"
           FROM matchday_starts WHERE season_id = $1 AND number = $2"#,
        season_id,
        matchday,
    )
    .fetch_optional(conn)
    .await?)
}

/// Those of `players` in no squad of the season. One who left their club still counts as in it.
async fn not_in_season(
    conn: &mut PgConnection,
    season_id: Uuid,
    players: &[Uuid],
) -> Result<Vec<Uuid>, Error> {
    Ok(sqlx::query_scalar!(
        r#"SELECT id AS "id!" FROM UNNEST($2::uuid[]) AS listed (id)
           WHERE NOT EXISTS (
               SELECT FROM squad_members WHERE season_id = $1 AND player_id = listed.id
           )
           ORDER BY id"#,
        season_id,
        players,
    )
    .fetch_all(conn)
    .await?)
}

/// Stores the formula unless some publisher already used it, once `check` passes it.
async fn keep_formula<E>(
    conn: &mut PgConnection,
    formula: &str,
    check: impl FnOnce(&str) -> Result<(), E>,
) -> Result<Result<(), E>, Error> {
    let known = sqlx::query_scalar!(
        r#"SELECT EXISTS (
               SELECT FROM fantavoto_formulas WHERE hash = fantavoto_formula_hash($1)
           ) AS "known!""#,
        formula,
    )
    .fetch_one(&mut *conn)
    .await?;
    if known {
        return Ok(Ok(()));
    }
    if let Err(refused) = check(formula) {
        return Ok(Err(refused));
    }
    // Another publisher may have stored it since.
    sqlx::query!(
        "INSERT INTO fantavoto_formulas (hash, source)
         VALUES (fantavoto_formula_hash($1), $1)
         ON CONFLICT DO NOTHING",
        formula,
    )
    .execute(conn)
    .await?;
    Ok(Ok(()))
}

pub(crate) async fn fantavoti_set(
    executor: impl PgExecutor<'_>,
    id: Uuid,
) -> Result<Option<FantavotiSet>, Error> {
    Ok(sqlx::query!(
        "SELECT sets.publisher_id, sets.version, sets.published_at, sets.season_id, sets.matchday,
                sets.players, sets.fantavoti, sets.final, fantavoto_formulas.source AS formula
         FROM fantavoti_sets AS sets
              JOIN fantavoto_formulas ON fantavoto_formulas.hash = sets.formula_hash
         WHERE sets.id = $1",
        id,
    )
    .fetch_optional(executor)
    .await?
    .map(|row| FantavotiSet {
        id,
        publisher_id: row.publisher_id,
        version: row.version,
        published_at: row.published_at,
        fantavoti: Fantavoti {
            season_id: row.season_id,
            matchday: row.matchday,
            formula: row.formula,
            r#final: row.r#final,
            by_player: row.players.into_iter().zip(row.fantavoti).collect(),
        },
    }))
}
