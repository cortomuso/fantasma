use sqlx::PgConnection;
use time::{Date, OffsetDateTime};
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

/// A season's round of fixtures. Kickoff times are unknown until the calendar is published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matchday {
    pub number: i16,
    pub starts_at: Option<OffsetDateTime>,
    pub ends_at: Option<OffsetDateTime>,
}

/// A registry row as read back: Fantasma's id for it, and who published it under which licence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored<T> {
    pub id: Uuid,
    pub source: Source,
    pub licence: Licence,
    pub value: T,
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

struct PlayerRow {
    id: Uuid,
    name: String,
    date_of_birth: Option<Date>,
    position: Option<Position>,
    source: Source,
    source_id: String,
    licence: Licence,
}

impl From<PlayerRow> for Stored<Player> {
    fn from(row: PlayerRow) -> Self {
        Self {
            id: row.id,
            source: row.source,
            licence: row.licence,
            value: Player {
                source_id: row.source_id,
                name: row.name,
                date_of_birth: row.date_of_birth,
                position: row.position,
            },
        }
    }
}

/// Reads go to the replica, whose lag matters little: registry rows change only when an import runs.
impl Db {
    /// Every season with its competition, the latest first.
    pub async fn seasons(&self) -> Result<Vec<(Stored<Season>, Stored<Competition>)>, Error> {
        let rows = sqlx::query!(
            r#"SELECT seasons.id, seasons.name, seasons.starts_on, seasons.ends_on,
                      seasons.source AS "source: Source", seasons.source_id,
                      seasons.licence AS "licence: Licence",
                      competitions.id AS competition_id, competitions.name AS competition_name,
                      competitions.source AS "competition_source: Source",
                      competitions.source_id AS competition_source_id,
                      competitions.licence AS "competition_licence: Licence"
               FROM seasons JOIN competitions ON competitions.id = seasons.competition_id
               ORDER BY seasons.starts_on DESC, seasons.id"#
        )
        .fetch_all(self.read())
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let season = Stored {
                    id: row.id,
                    source: row.source,
                    licence: row.licence,
                    value: Season {
                        source_id: row.source_id,
                        name: row.name,
                        starts_on: row.starts_on,
                        ends_on: row.ends_on,
                    },
                };
                let competition = Stored {
                    id: row.competition_id,
                    source: row.competition_source,
                    licence: row.competition_licence,
                    value: Competition {
                        source_id: row.competition_source_id,
                        name: row.competition_name,
                    },
                };
                (season, competition)
            })
            .collect())
    }

    /// The clubs entered in a season, by name, or `None` when there is no such season.
    pub async fn season_clubs(&self, season_id: Uuid) -> Result<Option<Vec<Stored<Club>>>, Error> {
        let rows = sqlx::query!(
            r#"SELECT clubs.id AS "id?", clubs.name AS "name?", clubs.source AS "source?: Source",
                      clubs.source_id AS "source_id?", clubs.licence AS "licence?: Licence"
               FROM seasons
               LEFT JOIN (season_clubs JOIN clubs ON clubs.id = season_clubs.club_id)
                      ON season_clubs.season_id = seasons.id
               WHERE seasons.id = $1
               ORDER BY clubs.name, clubs.id"#,
            season_id,
        )
        .fetch_all(self.read())
        .await?;
        if rows.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            rows.into_iter()
                .filter_map(|row| {
                    Some(Stored {
                        id: row.id?,
                        source: row.source?,
                        licence: row.licence?,
                        value: Club {
                            source_id: row.source_id?,
                            name: row.name?,
                        },
                    })
                })
                .collect(),
        ))
    }

    /// A season's matchdays in order, or `None` when there is no such season.
    pub async fn season_matchdays(
        &self,
        season_id: Uuid,
    ) -> Result<Option<Vec<Stored<Matchday>>>, Error> {
        let rows = sqlx::query!(
            r#"SELECT matchdays.id AS "id?", matchdays.number AS "number?",
                      matchdays.starts_at, matchdays.ends_at,
                      matchdays.source AS "source?: Source", matchdays.licence AS "licence?: Licence"
               FROM seasons LEFT JOIN matchdays ON matchdays.season_id = seasons.id
               WHERE seasons.id = $1
               ORDER BY matchdays.number"#,
            season_id,
        )
        .fetch_all(self.read())
        .await?;
        if rows.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            rows.into_iter()
                .filter_map(|row| {
                    Some(Stored {
                        id: row.id?,
                        source: row.source?,
                        licence: row.licence?,
                        value: Matchday {
                            number: row.number?,
                            starts_at: row.starts_at,
                            ends_at: row.ends_at,
                        },
                    })
                })
                .collect(),
        ))
    }

    pub async fn club(&self, id: Uuid) -> Result<Option<Stored<Club>>, Error> {
        let row = sqlx::query!(
            r#"SELECT id, name, source AS "source: Source", source_id, licence AS "licence: Licence"
               FROM clubs WHERE id = $1"#,
            id,
        )
        .fetch_optional(self.read())
        .await?;
        Ok(row.map(|row| Stored {
            id: row.id,
            source: row.source,
            licence: row.licence,
            value: Club {
                source_id: row.source_id,
                name: row.name,
            },
        }))
    }

    pub async fn player(&self, id: Uuid) -> Result<Option<Stored<Player>>, Error> {
        let row = sqlx::query_as!(
            PlayerRow,
            r#"SELECT id, name, date_of_birth, position AS "position: Position",
                      source AS "source: Source", source_id, licence AS "licence: Licence"
               FROM players WHERE id = $1"#,
            id,
        )
        .fetch_optional(self.read())
        .await?;
        Ok(row.map(Stored::from))
    }

    /// Up to `limit` players in id order, after `after` when given.
    pub async fn players(
        &self,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<Stored<Player>>, Error> {
        // Every uuidv7 sorts after the nil uuid, so the first page is the same index range scan as
        // the others rather than a plan that must also handle a null bound.
        let rows = sqlx::query_as!(
            PlayerRow,
            r#"SELECT id, name, date_of_birth, position AS "position: Position",
                      source AS "source: Source", source_id, licence AS "licence: Licence"
               FROM players WHERE id > $1 ORDER BY id LIMIT $2"#,
            after.unwrap_or(Uuid::nil()),
            limit,
        )
        .fetch_all(self.read())
        .await?;
        Ok(rows.into_iter().map(Stored::from).collect())
    }

    /// The player a source knows by `source_id`, such as a Wikidata QID.
    pub async fn player_by_source_id(
        &self,
        source: Source,
        source_id: &str,
    ) -> Result<Option<Stored<Player>>, Error> {
        let row = sqlx::query_as!(
            PlayerRow,
            r#"SELECT id, name, date_of_birth, position AS "position: Position",
                      source AS "source: Source", source_id, licence AS "licence: Licence"
               FROM players WHERE source = $1 AND source_id = $2"#,
            source as Source,
            source_id,
        )
        .fetch_optional(self.read())
        .await?;
        Ok(row.map(Stored::from))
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
