use sqlx::PgConnection;
use uuid::Uuid;

use crate::changes::{Change, record};
use crate::leagues::{lock, permitted};
use crate::scoring::requeue;
use crate::{Db, Error, FantavotiSet, Refusal, Role};

/// The publisher a league season plays with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowedPublisher {
    pub id: Uuid,
    pub name: String,
    /// Its account was deleted, so it will publish nothing more. What it published stays.
    pub deleted: bool,
}

/// What came of following a publisher; only `Following` has written anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Followed {
    Following(FollowedPublisher),
    NoSuchPublisher,
    /// Its account was deleted.
    PublisherDeleted,
}

/// The fantavoti a league season plays a matchday with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeagueFantavoti {
    /// The newest version the followed publisher sent for the formula in effect.
    Set(FantavotiSet),
    /// The league has no such season, or the season no such matchday.
    NoSuchMatchday,
    /// The league season follows nobody.
    NoPublisher,
    /// The publisher sent nothing for the formula in effect.
    NoSet { publisher_deleted: bool },
}

/// A formula that leagues play a matchday with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeededFormula {
    pub hash: Vec<u8>,
    pub formula: String,
    pub leagues: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NeededFormulas {
    Page(Vec<NeededFormula>),
    /// The account has no such publisher.
    NoSuchPublisher,
    /// There is no such season, or it has no such matchday.
    NoSuchMatchday,
}

impl Db {
    /// Makes the league season play with the publisher's fantavoti, instead of any other's, and
    /// queues the matchdays they can score. One already scored keeps its result. Owner and admins.
    /// An account deleted at the same time leaves the season following a deleted publisher, as if
    /// it had gone right after.
    pub async fn follow_publisher(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        league_season_id: Uuid,
        publisher_id: Uuid,
    ) -> Result<Result<Followed, Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let (caller, _) = lock(&mut tx, league_id, account_id, None).await?;
        if let Err(refusal) = permitted(caller, Role::runs_the_league) {
            return Ok(Err(refusal));
        }
        let Some(publisher) = sqlx::query_as!(
            FollowedPublisher,
            r#"SELECT id, name, account_id IS NULL AS "deleted!" FROM publishers WHERE id = $1"#,
            publisher_id,
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(Ok(Followed::NoSuchPublisher));
        };
        if publisher.deleted {
            return Ok(Ok(Followed::PublisherDeleted));
        }
        if !set_publisher(&mut tx, league_id, league_season_id, Some(publisher_id)).await? {
            return Ok(Err(Refusal::NotFound));
        }
        tx.commit().await?;
        Ok(Ok(Followed::Following(publisher)))
    }

    /// Makes the league season follow nobody. Owner and admins.
    pub async fn unfollow_publisher(
        &self,
        account_id: Uuid,
        league_id: Uuid,
        league_season_id: Uuid,
    ) -> Result<Result<(), Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        let (caller, _) = lock(&mut tx, league_id, account_id, None).await?;
        if let Err(refusal) = permitted(caller, Role::runs_the_league) {
            return Ok(Err(refusal));
        }
        if !set_publisher(&mut tx, league_id, league_season_id, None).await? {
            return Ok(Err(Refusal::NotFound));
        }
        tx.commit().await?;
        Ok(Ok(()))
    }

    /// The publisher the league season follows. Reads the primary: an admin looks here right after
    /// switching.
    pub async fn followed_publisher(
        &self,
        league_season_id: Uuid,
    ) -> Result<Option<FollowedPublisher>, Error> {
        Ok(sqlx::query_as!(
            FollowedPublisher,
            r#"SELECT publishers.id, publishers.name, publishers.account_id IS NULL AS "deleted!"
               FROM league_seasons JOIN publishers ON publishers.id = league_seasons.publisher_id
               WHERE league_seasons.id = $1"#,
            league_season_id,
        )
        .fetch_optional(self.write())
        .await?)
    }

    /// The fantavoti the league season plays the matchday with. The primary says which set, so a
    /// correction or a switch shows at once; the set never changes, so the replica serves it.
    pub async fn league_fantavoti(
        &self,
        league_id: Uuid,
        league_season_id: Uuid,
        matchday: i16,
    ) -> Result<LeagueFantavoti, Error> {
        let Some(serving) = sqlx::query!(
            r#"SELECT publishers.id AS "publisher_id?",
                      publishers.account_id IS NULL AS "publisher_deleted!",
                      (SELECT sets.id
                       FROM rules_in_effect(league_seasons.id, matchdays.number) AS rules
                            JOIN fantavoti_sets AS sets ON sets.formula_hash = rules.formula_hash
                       WHERE sets.publisher_id = publishers.id
                         AND sets.season_id = matchdays.season_id
                         AND sets.matchday = matchdays.number
                       ORDER BY sets.version DESC
                       LIMIT 1) AS set_id
               FROM league_seasons
                    JOIN matchdays ON matchdays.season_id = league_seasons.season_id
                    LEFT JOIN publishers ON publishers.id = league_seasons.publisher_id
               WHERE league_seasons.id = $1 AND league_seasons.league_id = $2
                 AND matchdays.number = $3"#,
            league_season_id,
            league_id,
            matchday,
        )
        .fetch_optional(self.write())
        .await?
        else {
            return Ok(LeagueFantavoti::NoSuchMatchday);
        };
        if serving.publisher_id.is_none() {
            return Ok(LeagueFantavoti::NoPublisher);
        }
        let set = match serving.set_id {
            Some(id) => self.fantavoti_set_by_id(id).await?,
            None => None,
        };
        Ok(set.map_or(
            LeagueFantavoti::NoSet {
                publisher_deleted: serving.publisher_deleted,
            },
            LeagueFantavoti::Set,
        ))
    }

    /// A page of the formulas the leagues following the publisher play the matchday with, by hash,
    /// after `after`. Counting reads every one of those leagues, so the replica does it.
    pub async fn needed_formulas(
        &self,
        account_id: Uuid,
        publisher_id: Uuid,
        season_id: Uuid,
        matchday: i16,
        after: Option<&[u8]>,
        limit: i64,
    ) -> Result<NeededFormulas, Error> {
        if !self.owns_publisher(account_id, publisher_id).await? {
            return Ok(NeededFormulas::NoSuchPublisher);
        }
        let exists = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT FROM matchdays WHERE season_id = $1 AND number = $2)
               AS "exists!""#,
            season_id,
            matchday,
        )
        .fetch_one(self.read())
        .await?;
        if !exists {
            return Ok(NeededFormulas::NoSuchMatchday);
        }
        // The hashes find and count the formulas from the index alone; then one league of each
        // gives the text.
        let formulas = sqlx::query_as!(
            NeededFormula,
            r#"SELECT needed.hash AS "hash!", needed.leagues AS "leagues!",
                      rules.document ->> 'fantavoto' AS "formula!"
               FROM (
                   SELECT rules.formula_hash AS hash, count(*) AS leagues,
                          any_value(league_seasons.id) AS example
                   FROM league_seasons CROSS JOIN rules_in_effect(league_seasons.id, $3) AS rules
                   WHERE league_seasons.publisher_id = $1 AND league_seasons.season_id = $2
                     AND rules.formula_hash > coalesce($4::bytea, '')
                   GROUP BY rules.formula_hash
                   ORDER BY rules.formula_hash
                   LIMIT $5
               ) AS needed CROSS JOIN rules_in_effect(needed.example, $3) AS rules
               ORDER BY needed.hash"#,
            publisher_id,
            season_id,
            matchday,
            after,
            limit,
        )
        .fetch_all(self.read())
        .await?;
        Ok(NeededFormulas::Page(formulas))
    }
}

/// Queues what the publisher can score and records the change, if it is one. Returns whether the
/// league has this season.
async fn set_publisher(
    conn: &mut PgConnection,
    league_id: Uuid,
    league_season_id: Uuid,
    publisher_id: Option<Uuid>,
) -> Result<bool, Error> {
    let Some(changed) = sqlx::query_scalar!(
        r#"UPDATE league_seasons SET publisher_id = $3 WHERE id = $1 AND league_id = $2
           RETURNING old.publisher_id IS DISTINCT FROM new.publisher_id AS "changed!""#,
        league_season_id,
        league_id,
        publisher_id,
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(false);
    };
    requeue(conn, league_season_id, 1).await?;
    if changed {
        record(
            conn,
            league_id,
            &Change::PublisherChanged { league_season_id },
        )
        .await?;
    }
    Ok(true)
}
