use std::collections::{BTreeMap, BTreeSet};

use sqlx::{PgConnection, PgExecutor};
use time::{Date, OffsetDateTime};
use uuid::Uuid;

use crate::{Db, Error};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, sqlx::Type)]
#[sqlx(type_name = "registry_source", rename_all = "lowercase")]
pub enum Source {
    Wikidata,
    Openfootball,
    /// Italian Wikipedia.
    Itwiki,
}

impl Source {
    #[must_use]
    pub fn licence(self) -> Licence {
        match self {
            Self::Wikidata | Self::Openfootball => Licence::Cc0,
            Self::Itwiki => Licence::CcBySa4,
        }
    }
}

/// Postgres holds the same allowlist, so a row under any other licence cannot be stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "open_licence")]
pub enum Licence {
    #[sqlx(rename = "CC0-1.0")]
    Cc0,
    #[sqlx(rename = "CC-BY-SA-4.0")]
    CcBySa4,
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

/// A player of a season at their current club, or at the last one when they have left it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeasonPlayer {
    pub player: Stored<Player>,
    pub club_id: Uuid,
    pub role: Position,
    pub shirt_number: Option<i16>,
    pub left_on: Option<Date>,
    pub squad_source: Source,
    pub squad_licence: Licence,
    /// The revision of the club's page the squad was read from.
    pub squad_revision_id: i64,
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SavedSeason {
    pub competition: Written,
    pub season: Written,
    pub clubs: Written,
    pub season_clubs: Written,
    /// Clubs this source no longer lists for the season.
    pub season_clubs_removed: u64,
    /// Clubs this source no longer lists that stay in the season, by `source_id`, because they have
    /// squad memberships or fixtures. Clubs do not leave a season in progress, so the list is
    /// likely wrong.
    pub season_clubs_kept: Vec<String>,
    pub players: Written,
}

/// A player as a squad names them: the source that publishes the player and its key there.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PlayerKey {
    pub source: Source,
    pub source_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub player: PlayerKey,
    pub role: Position,
    pub shirt_number: Option<i16>,
}

/// A club's squad as one revision of the source lists it, each player at most once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Squad {
    pub club_id: Uuid,
    pub revision_id: i64,
    /// The day of that revision. A membership the squad no longer lists left on it, or on the day
    /// it was first seen when that is later.
    pub revised_on: Date,
    pub members: Vec<Member>,
}

/// One source's squads for a season. They replace the memberships that source listed before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SquadImport {
    pub source: Source,
    pub season_id: Uuid,
    /// The day of the import, which a membership seen for the first time joins on.
    pub seen_on: Date,
    /// Players the squads list that the registry may not hold yet, by the source that publishes
    /// them, each `source_id` at most once per source. They are upserted before the squads.
    pub players: Vec<(Source, Vec<Player>)>,
    pub squads: Vec<Squad>,
}

/// A match of a season's calendar, as both clubs' sources list it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fixture {
    pub matchday: i16,
    pub home_club_id: Uuid,
    pub away_club_id: Uuid,
    /// Known once both clubs' sources give the same kickoff.
    pub kicks_off_at: Option<OffsetDateTime>,
    pub home_revision_id: i64,
    pub away_revision_id: i64,
}

/// One source's calendar for a season: its matchdays and every fixture. The fixtures replace the
/// ones that source listed before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarImport {
    pub source: Source,
    pub season_id: Uuid,
    pub matchdays: Vec<Matchday>,
    pub fixtures: Vec<Fixture>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SavedCalendar {
    pub matchdays: Written,
    pub fixtures: Written,
    /// Fixtures this source no longer lists.
    pub fixtures_removed: u64,
}

/// Memberships of one squad import: new, changed or reopened, closed, and left as they were.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SavedSquads {
    pub added: u64,
    pub changed: u64,
    pub closed: u64,
    pub unchanged: u64,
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
        let (season_clubs, season_clubs_removed, season_clubs_kept) =
            replace_season_clubs(&mut tx, season_id, source, &club_ids).await?;
        let players = upsert_players(&mut tx, source, &import.players).await?;
        tx.commit().await?;
        Ok(SavedSeason {
            competition,
            season,
            clubs,
            season_clubs,
            season_clubs_removed,
            season_clubs_kept,
            players,
        })
    }

    /// The newest revision of each club's page that a squad or the calendar was read at, by club.
    /// Read from the primary, which the imports write to.
    pub async fn read_revisions(
        &self,
        source: Source,
        season_id: Uuid,
    ) -> Result<BTreeMap<Uuid, i64>, Error> {
        let rows = sqlx::query!(
            r#"SELECT club_id AS "club_id!", max(revision_id) AS "revision_id!" FROM (
                   SELECT club_id, revision_id FROM squad_members
                   WHERE season_id = $1 AND source = $2
                   UNION ALL
                   SELECT home_club_id, home_revision_id FROM fixtures
                   WHERE season_id = $1 AND source = $2
                   UNION ALL
                   SELECT away_club_id, away_revision_id FROM fixtures
                   WHERE season_id = $1 AND source = $2
               ) read GROUP BY club_id"#,
            season_id,
            source as Source,
        )
        .fetch_all(self.write())
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| (row.club_id, row.revision_id))
            .collect())
    }

    /// Which of `source_ids` the registry holds as players from `source`.
    pub async fn known_players(
        &self,
        source: Source,
        source_ids: &[&str],
    ) -> Result<BTreeSet<String>, Error> {
        let known = sqlx::query_scalar!(
            "SELECT source_id FROM players WHERE source = $1 AND source_id = ANY($2::text[])",
            source as Source,
            source_ids as &[&str],
        )
        .fetch_all(self.write())
        .await?;
        Ok(known.into_iter().collect())
    }

    /// Writes the squads in one transaction, which fails before writing anything when a club is
    /// not entered in the season. Memberships are never deleted: one a squad no longer lists gets
    /// a `left_on`, and one listed again is reopened.
    pub async fn save_squads(&self, import: &SquadImport) -> Result<SavedSquads, Error> {
        let mut tx = self.write().begin().await?;
        let club_ids: Vec<Uuid> = import.squads.iter().map(|squad| squad.club_id).collect();
        refuse_unentered(&mut tx, import.season_id, &club_ids).await?;
        for (source, players) in &import.players {
            upsert_players(&mut tx, *source, players).await?;
        }
        let members = Members::of(&import.squads);
        let written = upsert_members(&mut tx, import, &members).await?;
        let closed = close_unlisted(&mut tx, import, &members).await?;
        tx.commit().await?;
        let added = written.iter().filter(|&&added| added).count() as u64;
        let changed = written.len() as u64 - added;
        Ok(SavedSquads {
            added,
            changed,
            closed,
            unchanged: members.club_ids.len() as u64 - added - changed,
        })
    }

    /// Upserts the matchdays, then makes the source's fixtures for the season exactly the ones
    /// listed, in one transaction. Matchdays are never removed.
    pub async fn save_calendar(&self, import: &CalendarImport) -> Result<SavedCalendar, Error> {
        let mut tx = self.write().begin().await?;
        let club_ids: Vec<Uuid> = import
            .fixtures
            .iter()
            .flat_map(|fixture| [fixture.home_club_id, fixture.away_club_id])
            .collect();
        refuse_unentered(&mut tx, import.season_id, &club_ids).await?;
        let matchdays = upsert_matchdays(&mut tx, import).await?;
        let fixtures = Fixtures::of(&import.fixtures);
        let fixtures_removed = remove_unlisted_fixtures(&mut tx, import, &fixtures).await?;
        let changed = upsert_fixtures(&mut tx, import, &fixtures).await?;
        tx.commit().await?;
        Ok(SavedCalendar {
            matchdays,
            fixtures: Written::of(changed, import.fixtures.len()),
            fixtures_removed,
        })
    }
}

/// Fails with the first of `club_ids` not entered in the season.
async fn refuse_unentered(
    tx: &mut PgConnection,
    season_id: Uuid,
    club_ids: &[Uuid],
) -> Result<(), Error> {
    match sqlx::query_scalar!(
        r#"SELECT id AS "id!" FROM UNNEST($2::uuid[]) AS listed (id)
           WHERE NOT EXISTS (
               SELECT FROM season_clubs WHERE season_id = $1 AND club_id = listed.id
           )"#,
        season_id,
        club_ids,
    )
    .fetch_optional(&mut *tx)
    .await?
    {
        Some(club_id) => Err(Error::NotInSeason { club_id, season_id }),
        None => Ok(()),
    }
}

async fn upsert_matchdays(
    tx: &mut PgConnection,
    import: &CalendarImport,
) -> Result<Written, Error> {
    let numbers: Vec<i16> = import.matchdays.iter().map(|m| m.number).collect();
    let starts: Vec<Option<OffsetDateTime>> =
        import.matchdays.iter().map(|m| m.starts_at).collect();
    let ends: Vec<Option<OffsetDateTime>> = import.matchdays.iter().map(|m| m.ends_at).collect();
    let changed = sqlx::query!(
        "INSERT INTO matchdays (season_id, number, starts_at, ends_at, source, licence)
         SELECT $1, number, starts_at, ends_at, $2, $3
         FROM UNNEST($4::int2[], $5::timestamptz[], $6::timestamptz[])
              AS input (number, starts_at, ends_at)
         ON CONFLICT (season_id, number) DO UPDATE
         SET starts_at = EXCLUDED.starts_at, ends_at = EXCLUDED.ends_at, source = EXCLUDED.source,
             licence = EXCLUDED.licence, updated_at = now()
         WHERE (matchdays.starts_at, matchdays.ends_at, matchdays.source, matchdays.licence)
               IS DISTINCT FROM
               (EXCLUDED.starts_at, EXCLUDED.ends_at, EXCLUDED.source, EXCLUDED.licence)",
        import.season_id,
        import.source as Source,
        import.source.licence() as Licence,
        &numbers,
        &starts as &[Option<OffsetDateTime>],
        &ends as &[Option<OffsetDateTime>],
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    Ok(Written::of(changed, numbers.len()))
}

/// Every fixture as columns, for UNNEST.
#[derive(Default)]
struct Fixtures {
    matchdays: Vec<i16>,
    home_club_ids: Vec<Uuid>,
    away_club_ids: Vec<Uuid>,
    kickoffs: Vec<Option<OffsetDateTime>>,
    home_revision_ids: Vec<i64>,
    away_revision_ids: Vec<i64>,
}

impl Fixtures {
    fn of(fixtures: &[Fixture]) -> Self {
        let mut columns = Self::default();
        for fixture in fixtures {
            columns.matchdays.push(fixture.matchday);
            columns.home_club_ids.push(fixture.home_club_id);
            columns.away_club_ids.push(fixture.away_club_id);
            columns.kickoffs.push(fixture.kicks_off_at);
            columns.home_revision_ids.push(fixture.home_revision_id);
            columns.away_revision_ids.push(fixture.away_revision_id);
        }
        columns
    }
}

/// Deletes the source's fixtures for the season that pair clubs the import does not pair in that
/// matchday, before the upsert, so a reshuffled round never collides with its old pairings.
async fn remove_unlisted_fixtures(
    tx: &mut PgConnection,
    import: &CalendarImport,
    fixtures: &Fixtures,
) -> Result<u64, Error> {
    let removed = sqlx::query!(
        "DELETE FROM fixtures
         WHERE season_id = $1 AND source = $2
           AND (matchday, home_club_id, away_club_id) NOT IN (
               SELECT * FROM UNNEST($3::int2[], $4::uuid[], $5::uuid[])
           )",
        import.season_id,
        import.source as Source,
        &fixtures.matchdays,
        &fixtures.home_club_ids,
        &fixtures.away_club_ids,
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    Ok(removed)
}

/// Upserts every fixture. Returns how many rows were new or changed.
async fn upsert_fixtures(
    tx: &mut PgConnection,
    import: &CalendarImport,
    fixtures: &Fixtures,
) -> Result<u64, Error> {
    let changed = sqlx::query!(
        "INSERT INTO fixtures (season_id, matchday, home_club_id, away_club_id, kicks_off_at,
                               home_revision_id, away_revision_id, source, licence)
         SELECT $1, input.*, $2, $3
         FROM UNNEST($4::int2[], $5::uuid[], $6::uuid[], $7::timestamptz[], $8::int8[], $9::int8[])
              AS input (matchday, home_club_id, away_club_id, kicks_off_at, home_revision_id,
                        away_revision_id)
         ON CONFLICT (season_id, matchday, home_club_id) DO UPDATE
         SET kicks_off_at = EXCLUDED.kicks_off_at, home_revision_id = EXCLUDED.home_revision_id,
             away_revision_id = EXCLUDED.away_revision_id, source = EXCLUDED.source,
             licence = EXCLUDED.licence, updated_at = now()
         WHERE (fixtures.kicks_off_at, fixtures.home_revision_id, fixtures.away_revision_id,
                fixtures.source, fixtures.licence)
               IS DISTINCT FROM
               (EXCLUDED.kicks_off_at, EXCLUDED.home_revision_id, EXCLUDED.away_revision_id,
                EXCLUDED.source, EXCLUDED.licence)",
        import.season_id,
        import.source as Source,
        import.source.licence() as Licence,
        &fixtures.matchdays,
        &fixtures.home_club_ids,
        &fixtures.away_club_ids,
        &fixtures.kickoffs as &[Option<OffsetDateTime>],
        &fixtures.home_revision_ids,
        &fixtures.away_revision_ids,
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    Ok(changed)
}

/// Every squad's members as columns, for UNNEST.
#[derive(Default)]
struct Members<'a> {
    club_ids: Vec<Uuid>,
    sources: Vec<Source>,
    source_ids: Vec<&'a str>,
    roles: Vec<Position>,
    shirt_numbers: Vec<Option<i16>>,
    revision_ids: Vec<i64>,
}

impl<'a> Members<'a> {
    fn of(squads: &'a [Squad]) -> Self {
        let mut members = Self::default();
        for squad in squads {
            for member in &squad.members {
                members.club_ids.push(squad.club_id);
                members.sources.push(member.player.source);
                members.source_ids.push(&member.player.source_id);
                members.roles.push(member.role);
                members.shirt_numbers.push(member.shirt_number);
                members.revision_ids.push(squad.revision_id);
            }
        }
        members
    }
}

/// Upserts every listed membership, open. Returns whether each row written was new; rows whose
/// values already match are not written.
async fn upsert_members(
    tx: &mut PgConnection,
    import: &SquadImport,
    members: &Members<'_>,
) -> Result<Vec<bool>, Error> {
    // A LEFT JOIN, so a member whose player is missing fails the NOT NULL on player_id instead of
    // dropping out of the squad.
    let added = sqlx::query_scalar!(
        r#"INSERT INTO squad_members (season_id, club_id, player_id, role, shirt_number,
                                      revision_id, joined_on, source, licence)
           SELECT $1, input.club_id, players.id, input.role, input.shirt_number,
                  input.revision_id, $2, $3, $4
           FROM UNNEST($5::uuid[], $6::registry_source[], $7::text[], $8::player_position[],
                       $9::int2[], $10::int8[])
                AS input (club_id, source, source_id, role, shirt_number, revision_id)
           LEFT JOIN players
                  ON players.source = input.source AND players.source_id = input.source_id
           ON CONFLICT (season_id, player_id, club_id) DO UPDATE
           SET role = EXCLUDED.role, shirt_number = EXCLUDED.shirt_number,
               revision_id = EXCLUDED.revision_id, left_on = NULL, source = EXCLUDED.source,
               licence = EXCLUDED.licence, updated_at = now()
           WHERE (squad_members.role, squad_members.shirt_number, squad_members.revision_id,
                  squad_members.left_on, squad_members.source, squad_members.licence)
                 IS DISTINCT FROM (EXCLUDED.role, EXCLUDED.shirt_number, EXCLUDED.revision_id,
                                   NULL, EXCLUDED.source, EXCLUDED.licence)
           RETURNING old.season_id IS NULL AS "added!""#,
        import.season_id,
        import.seen_on,
        import.source as Source,
        import.source.licence() as Licence,
        &members.club_ids,
        &members.sources as &[Source],
        &members.source_ids as &[&str],
        &members.roles as &[Position],
        &members.shirt_numbers as &[Option<i16>],
        &members.revision_ids,
    )
    .fetch_all(&mut *tx)
    .await?;
    Ok(added)
}

/// Closes the source's open memberships that a squad no longer lists, on the squad's revision day
/// or the day the membership was first seen, whichever is later. Returns how many it closed.
async fn close_unlisted(
    tx: &mut PgConnection,
    import: &SquadImport,
    members: &Members<'_>,
) -> Result<u64, Error> {
    let club_ids: Vec<Uuid> = import.squads.iter().map(|squad| squad.club_id).collect();
    let revised_on: Vec<Date> = import.squads.iter().map(|squad| squad.revised_on).collect();
    let closed = sqlx::query!(
        "WITH listed AS (
             SELECT input.club_id, players.id AS player_id
             FROM UNNEST($5::uuid[], $6::registry_source[], $7::text[])
                  AS input (club_id, source, source_id)
             JOIN players ON players.source = input.source AND players.source_id = input.source_id
         )
         UPDATE squad_members
         SET left_on = GREATEST(squad_members.joined_on, squad.revised_on), updated_at = now()
         FROM UNNEST($3::uuid[], $4::date[]) AS squad (club_id, revised_on)
         WHERE squad_members.season_id = $1 AND squad_members.source = $2
           AND squad_members.club_id = squad.club_id AND squad_members.left_on IS NULL
           AND (squad_members.club_id, squad_members.player_id)
               NOT IN (SELECT club_id, player_id FROM listed)",
        import.season_id,
        import.source as Source,
        &club_ids,
        &revised_on,
        &members.club_ids,
        &members.sources as &[Source],
        &members.source_ids as &[&str],
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    Ok(closed)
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

    /// Every player of a season's squads, by name, or `None` when there is no such season.
    pub async fn season_players(
        &self,
        season_id: Uuid,
    ) -> Result<Option<Vec<SeasonPlayer>>, Error> {
        let players = season_players(self.read(), season_id, None).await?;
        if players.is_empty() {
            let exists = sqlx::query_scalar!(
                r#"SELECT EXISTS (SELECT FROM seasons WHERE id = $1) AS "exists!""#,
                season_id,
            )
            .fetch_one(self.read())
            .await?;
            return Ok(exists.then_some(players));
        }
        Ok(Some(players))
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

/// The players of the season's squads by name, or only `player_id`, each once. The squad that counts
/// is one they have not left, else the one they left last. Between two, it is the one they joined
/// last.
pub(crate) async fn season_players(
    executor: impl PgExecutor<'_>,
    season_id: Uuid,
    player_id: Option<Uuid>,
) -> Result<Vec<SeasonPlayer>, Error> {
    let rows = sqlx::query!(
        r#"SELECT players.id, players.name, players.date_of_birth,
                  players.position AS "position: Position", players.source AS "source: Source",
                  players.source_id, players.licence AS "licence: Licence",
                  squad.club_id, squad.role AS "role: Position", squad.shirt_number, squad.left_on,
                  squad.source AS "squad_source: Source",
                  squad.licence AS "squad_licence: Licence", squad.revision_id
           FROM (SELECT DISTINCT ON (player_id) * FROM squad_members
                 WHERE season_id = $1 AND ($2::uuid IS NULL OR player_id = $2)
                 ORDER BY player_id, left_on DESC NULLS FIRST, joined_on DESC NULLS LAST, club_id
                ) AS squad
           JOIN players ON players.id = squad.player_id
           ORDER BY players.name, players.id"#,
        season_id,
        player_id,
    )
    .fetch_all(executor)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| SeasonPlayer {
            player: Stored {
                id: row.id,
                source: row.source,
                licence: row.licence,
                value: Player {
                    source_id: row.source_id,
                    name: row.name,
                    date_of_birth: row.date_of_birth,
                    position: row.position,
                },
            },
            club_id: row.club_id,
            role: row.role,
            shirt_number: row.shirt_number,
            left_on: row.left_on,
            squad_source: row.squad_source,
            squad_licence: row.squad_licence,
            squad_revision_id: row.revision_id,
        })
        .collect())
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

/// Makes `source`'s clubs for the season exactly `club_ids`, leaving other sources' rows alone, and
/// keeping the clubs with squad memberships or fixtures in the season. Returns the clubs written, the number
/// removed and the `source_id`s of those kept.
async fn replace_season_clubs(
    tx: &mut PgConnection,
    season_id: Uuid,
    source: Source,
    club_ids: &[&str],
) -> Result<(Written, u64, Vec<String>), Error> {
    let row = sqlx::query!(
        r#"WITH listed AS (
               SELECT id FROM clubs WHERE source = $2 AND source_id = ANY($3::text[])
           ),
           unlisted AS (
               SELECT club_id,
                      EXISTS (SELECT 1 FROM squad_members m
                              WHERE m.season_id = $1 AND m.club_id = season_clubs.club_id)
                      OR EXISTS (SELECT 1 FROM fixtures f
                                 WHERE f.season_id = $1
                                   AND season_clubs.club_id IN (f.home_club_id, f.away_club_id))
                          AS in_use
               FROM season_clubs
               WHERE season_id = $1 AND source = $2 AND club_id NOT IN (SELECT id FROM listed)
           ),
           removed AS (
               DELETE FROM season_clubs
               WHERE season_id = $1
                 AND club_id IN (SELECT club_id FROM unlisted WHERE NOT in_use)
               RETURNING 1
           ),
           added AS (
               INSERT INTO season_clubs (season_id, club_id, source, licence)
               SELECT $1, id, $2, $4 FROM listed
               ON CONFLICT (season_id, club_id) DO NOTHING
               RETURNING 1
           )
           SELECT (SELECT count(*) FROM added) AS "added!",
                  (SELECT count(*) FROM removed) AS "removed!",
                  ARRAY(SELECT clubs.source_id FROM unlisted JOIN clubs ON clubs.id = unlisted.club_id
                        WHERE in_use ORDER BY 1) AS "kept!""#,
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
        row.kept,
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
