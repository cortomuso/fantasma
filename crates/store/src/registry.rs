use sqlx::PgConnection;
use time::Date;
use uuid::Uuid;

use crate::{Db, Error};

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "registry_source", rename_all = "lowercase")]
pub enum Source {
    Wikidata,
    Openfootball,
}

impl Source {
    #[must_use]
    pub fn licence(self) -> Licence {
        match self {
            Self::Wikidata | Self::Openfootball => Licence::Cc0,
        }
    }
}

/// Postgres holds the same allowlist, so a row under any other licence cannot be stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "open_licence")]
pub enum Licence {
    #[sqlx(rename = "CC0-1.0")]
    Cc0,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "player_position", rename_all = "lowercase")]
pub enum Position {
    Goalkeeper,
    Defender,
    Midfielder,
    Forward,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Competition {
    pub source_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Season {
    pub source_id: String,
    pub name: String,
    pub starts_on: Date,
    pub ends_on: Date,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Club {
    pub source_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Player {
    pub source_id: String,
    pub name: String,
    pub date_of_birth: Option<Date>,
    pub position: Option<Position>,
}

/// A season as one source publishes it: its competition, the clubs entered and the players listed.
/// A `source_id` appears at most once among the clubs and once among the players.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeasonImport {
    pub source: Source,
    pub competition: Competition,
    pub season: Season,
    pub clubs: Vec<Club>,
    pub players: Vec<Player>,
}

/// Rows written because they were new or differed, and rows the source left as they were.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Written {
    pub changed: u64,
    pub unchanged: u64,
}

impl Written {
    fn of(changed: u64, total: usize) -> Self {
        Self {
            changed,
            unchanged: total as u64 - changed,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SavedSeason {
    pub competition: Written,
    pub season: Written,
    pub clubs: Written,
    pub season_clubs: Written,
    /// Clubs this source no longer lists for the season.
    pub season_clubs_removed: u64,
    pub players: Written,
}

impl Db {
    /// Upserts everything in one transaction, so a failed import leaves the registry as it was.
    /// A row's `updated_at` moves only when one of its values changes: entity tags derive from it.
    pub async fn save_season(&self, import: &SeasonImport) -> Result<SavedSeason, Error> {
        let source = import.source;
        let mut tx = self.write().begin().await?;
        let (competition_id, competition) =
            upsert_competition(&mut tx, source, &import.competition).await?;
        let (season_id, season) =
            upsert_season(&mut tx, source, competition_id, &import.season).await?;
        let clubs = upsert_clubs(&mut tx, source, &import.clubs).await?;
        let club_ids: Vec<&str> = import.clubs.iter().map(|c| c.source_id.as_str()).collect();
        let (season_clubs, season_clubs_removed) =
            replace_season_clubs(&mut tx, season_id, source, &club_ids).await?;
        let players = upsert_players(&mut tx, source, &import.players).await?;
        tx.commit().await?;
        Ok(SavedSeason {
            competition,
            season,
            clubs,
            season_clubs,
            season_clubs_removed,
            players,
        })
    }
}

async fn upsert_competition(
    tx: &mut PgConnection,
    source: Source,
    competition: &Competition,
) -> Result<(Uuid, Written), Error> {
    let row = sqlx::query!(
        r#"WITH upserted AS (
               INSERT INTO competitions (source, source_id, name, licence)
               VALUES ($1, $2, $3, $4)
               ON CONFLICT (source, source_id) DO UPDATE
               SET name = EXCLUDED.name, licence = EXCLUDED.licence, updated_at = now()
               WHERE (competitions.name, competitions.licence)
                     IS DISTINCT FROM (EXCLUDED.name, EXCLUDED.licence)
               RETURNING id
           )
           SELECT id AS "id!", true AS "changed!" FROM upserted
           UNION ALL
           SELECT id, false FROM competitions
           WHERE source = $1 AND source_id = $2 AND NOT EXISTS (SELECT FROM upserted)"#,
        source as Source,
        competition.source_id,
        competition.name,
        source.licence() as Licence,
    )
    .fetch_one(&mut *tx)
    .await?;
    Ok((row.id, Written::of(u64::from(row.changed), 1)))
}

async fn upsert_season(
    tx: &mut PgConnection,
    source: Source,
    competition_id: Uuid,
    season: &Season,
) -> Result<(Uuid, Written), Error> {
    let row = sqlx::query!(
        r#"WITH upserted AS (
               INSERT INTO seasons (source, source_id, competition_id, name, starts_on, ends_on,
                                    licence)
               VALUES ($1, $2, $3, $4, $5, $6, $7)
               ON CONFLICT (source, source_id) DO UPDATE
               SET competition_id = EXCLUDED.competition_id, name = EXCLUDED.name,
                   starts_on = EXCLUDED.starts_on, ends_on = EXCLUDED.ends_on,
                   licence = EXCLUDED.licence, updated_at = now()
               WHERE (seasons.competition_id, seasons.name, seasons.starts_on, seasons.ends_on,
                      seasons.licence)
                     IS DISTINCT FROM (EXCLUDED.competition_id, EXCLUDED.name, EXCLUDED.starts_on,
                                       EXCLUDED.ends_on, EXCLUDED.licence)
               RETURNING id
           )
           SELECT id AS "id!", true AS "changed!" FROM upserted
           UNION ALL
           SELECT id, false FROM seasons
           WHERE source = $1 AND source_id = $2 AND NOT EXISTS (SELECT FROM upserted)"#,
        source as Source,
        season.source_id,
        competition_id,
        season.name,
        season.starts_on,
        season.ends_on,
        source.licence() as Licence,
    )
    .fetch_one(&mut *tx)
    .await?;
    Ok((row.id, Written::of(u64::from(row.changed), 1)))
}

async fn upsert_clubs(
    tx: &mut PgConnection,
    source: Source,
    clubs: &[Club],
) -> Result<Written, Error> {
    let ids: Vec<&str> = clubs.iter().map(|c| c.source_id.as_str()).collect();
    let names: Vec<&str> = clubs.iter().map(|c| c.name.as_str()).collect();
    let changed = sqlx::query!(
        "INSERT INTO clubs (source, source_id, name, licence)
         SELECT $1, source_id, name, $2
         FROM UNNEST($3::text[], $4::text[]) AS input (source_id, name)
         ON CONFLICT (source, source_id) DO UPDATE
         SET name = EXCLUDED.name, licence = EXCLUDED.licence, updated_at = now()
         WHERE (clubs.name, clubs.licence) IS DISTINCT FROM (EXCLUDED.name, EXCLUDED.licence)",
        source as Source,
        source.licence() as Licence,
        &ids as &[&str],
        &names as &[&str],
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    Ok(Written::of(changed, clubs.len()))
}

/// Makes `source`'s clubs for the season exactly `club_ids`, leaving other sources' rows alone.
/// Returns the clubs written and the number removed.
async fn replace_season_clubs(
    tx: &mut PgConnection,
    season_id: Uuid,
    source: Source,
    club_ids: &[&str],
) -> Result<(Written, u64), Error> {
    let row = sqlx::query!(
        r#"WITH listed AS (
               SELECT id FROM clubs WHERE source = $2 AND source_id = ANY($3::text[])
           ),
           removed AS (
               DELETE FROM season_clubs
               WHERE season_id = $1 AND source = $2 AND club_id NOT IN (SELECT id FROM listed)
               RETURNING 1
           ),
           added AS (
               INSERT INTO season_clubs (season_id, club_id, source, licence)
               SELECT $1, id, $2, $4 FROM listed
               ON CONFLICT (season_id, club_id) DO NOTHING
               RETURNING 1
           )
           SELECT (SELECT count(*) FROM added) AS "added!",
                  (SELECT count(*) FROM removed) AS "removed!""#,
        season_id,
        source as Source,
        club_ids as &[&str],
        source.licence() as Licence,
    )
    .fetch_one(&mut *tx)
    .await?;
    Ok((
        Written::of(row.added.unsigned_abs(), club_ids.len()),
        row.removed.unsigned_abs(),
    ))
}

async fn upsert_players(
    tx: &mut PgConnection,
    source: Source,
    players: &[Player],
) -> Result<Written, Error> {
    let ids: Vec<&str> = players.iter().map(|p| p.source_id.as_str()).collect();
    let names: Vec<&str> = players.iter().map(|p| p.name.as_str()).collect();
    let births: Vec<Option<Date>> = players.iter().map(|p| p.date_of_birth).collect();
    let positions: Vec<Option<Position>> = players.iter().map(|p| p.position).collect();
    let changed = sqlx::query!(
        "INSERT INTO players (source, source_id, name, date_of_birth, position, licence)
         SELECT $1, source_id, name, date_of_birth, position, $2
         FROM UNNEST($3::text[], $4::text[], $5::date[], $6::player_position[])
              AS input (source_id, name, date_of_birth, position)
         ON CONFLICT (source, source_id) DO UPDATE
         SET name = EXCLUDED.name, date_of_birth = EXCLUDED.date_of_birth,
             position = EXCLUDED.position, licence = EXCLUDED.licence, updated_at = now()
         WHERE (players.name, players.date_of_birth, players.position, players.licence)
               IS DISTINCT FROM (EXCLUDED.name, EXCLUDED.date_of_birth, EXCLUDED.position,
                                 EXCLUDED.licence)",
        source as Source,
        source.licence() as Licence,
        &ids as &[&str],
        &names as &[&str],
        &births as &[Option<Date>],
        &positions as &[Option<Position>],
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    Ok(Written::of(changed, players.len()))
}
