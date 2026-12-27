use axum::body::Bytes;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use fantasma_store::{
    Club, Competition, Db, Licence, Matchday, Player, Season, SeasonPlayer, Source, Stored,
};
use serde::{Deserialize, Serialize};
use time::{Date, OffsetDateTime};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::auth::unavailable;
use crate::{Problem, cached, etag};

/// Registry rows change only when an import runs, so caches may keep a copy for a minute and
/// serve it for five more while they revalidate by `ETag`.
const CACHE_CONTROL: HeaderValue =
    HeaderValue::from_static("public, max-age=60, stale-while-revalidate=300");

const MAX_LIMIT: u16 = 500;

/// Players per page.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(try_from = "u16")]
struct Limit(u16);

impl Default for Limit {
    fn default() -> Self {
        Self(100)
    }
}

impl TryFrom<u16> for Limit {
    type Error = String;

    fn try_from(limit: u16) -> Result<Self, String> {
        if (1..=MAX_LIMIT).contains(&limit) {
            Ok(Self(limit))
        } else {
            Err(format!("limit must be between 1 and {MAX_LIMIT}"))
        }
    }
}

/// A Wikidata item id such as `Q20010812`.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "String")]
struct WikidataId(String);

impl TryFrom<String> for WikidataId {
    type Error = &'static str;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        let digits = id.strip_prefix('Q').unwrap_or_default();
        if !digits.is_empty()
            && !digits.starts_with('0')
            && digits.bytes().all(|byte| byte.is_ascii_digit())
        {
            Ok(Self(id))
        } else {
            Err("wikidata must be an item id like Q20010812")
        }
    }
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PlayersQuery {
    /// The `id` of the last player of the previous page.
    #[param(value_type = Option<String>, format = "uuid")]
    after: Option<Uuid>,
    #[serde(default)]
    #[param(value_type = Option<u16>, minimum = 1, maximum = 500, default = 100)]
    limit: Limit,
    /// Only the player Wikidata knows by this item id, for clients that map their own ids to
    /// Wikidata. The page then holds at most one player.
    #[param(value_type = Option<String>, example = "Q20010812")]
    wikidata: Option<WikidataId>,
}

pub(crate) fn source_name(source: Source) -> &'static str {
    match source {
        Source::Wikidata => "wikidata",
        Source::Openfootball => "openfootball",
        Source::Itwiki => "itwiki",
    }
}

pub(crate) fn source_named(name: &str) -> Option<Source> {
    [Source::Wikidata, Source::Openfootball, Source::Itwiki]
        .into_iter()
        .find(|source| source_name(*source) == name)
}

pub(crate) fn licence_name(licence: Licence) -> &'static str {
    match licence {
        Licence::Cc0 => "CC0-1.0",
        Licence::CcBySa4 => "CC-BY-SA-4.0",
    }
}

/// Who published a row and under which licence, so clients can honour its provenance.
#[derive(Debug, Serialize, ToSchema)]
pub struct Attribution {
    #[schema(example = "wikidata")]
    source: &'static str,
    /// The source's own id for the row.
    #[schema(example = "Q631")]
    source_id: String,
    /// The SPDX id of the licence the source published the row under.
    #[schema(example = "CC0-1.0")]
    licence: &'static str,
}

impl Attribution {
    fn new(source: Source, source_id: String, licence: Licence) -> Self {
        Self {
            source: source_name(source),
            source_id,
            licence: licence_name(licence),
        }
    }
}

/// A matchday's attribution. Sources know matchdays by season and number, not by an id.
#[derive(Debug, Serialize, ToSchema)]
pub struct MatchdayAttribution {
    #[schema(example = "openfootball")]
    source: &'static str,
    #[schema(example = "CC0-1.0")]
    licence: &'static str,
}

/// Who published a club's squad and under which licence.
#[derive(Debug, Serialize, ToSchema)]
pub struct SquadAttribution {
    #[schema(example = "itwiki")]
    source: &'static str,
    /// The revision of the source's page that lists the squad. For `itwiki` the page to credit is
    /// `https://it.wikipedia.org/w/index.php?oldid=` followed by this number.
    #[schema(example = 153_816_895)]
    revision_id: i64,
    #[schema(example = "CC-BY-SA-4.0")]
    licence: &'static str,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Position {
    Goalkeeper,
    Defender,
    Midfielder,
    Forward,
}

impl From<fantasma_store::Position> for Position {
    fn from(position: fantasma_store::Position) -> Self {
        match position {
            fantasma_store::Position::Goalkeeper => Self::Goalkeeper,
            fantasma_store::Position::Defender => Self::Defender,
            fantasma_store::Position::Midfielder => Self::Midfielder,
            fantasma_store::Position::Forward => Self::Forward,
        }
    }
}

impl From<Position> for fantasma_store::Position {
    fn from(position: Position) -> Self {
        match position {
            Position::Goalkeeper => Self::Goalkeeper,
            Position::Defender => Self::Defender,
            Position::Midfielder => Self::Midfielder,
            Position::Forward => Self::Forward,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PlayerView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    #[schema(example = "Lautaro Martínez")]
    name: String,
    #[schema(value_type = Option<String>, format = Date)]
    date_of_birth: Option<Date>,
    position: Option<Position>,
    attribution: Attribution,
}

impl From<Stored<Player>> for PlayerView {
    fn from(stored: Stored<Player>) -> Self {
        let Stored {
            id,
            source,
            licence,
            value: player,
        } = stored;
        Self {
            id,
            name: player.name,
            date_of_birth: player.date_of_birth,
            position: player.position.map(Position::from),
            attribution: Attribution::new(source, player.source_id, licence),
        }
    }
}

/// A player in the squads of a season.
#[derive(Debug, Serialize, ToSchema)]
pub struct SeasonPlayerView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    #[schema(example = "Lautaro Martínez")]
    name: String,
    #[schema(value_type = Option<String>, format = Date)]
    date_of_birth: Option<Date>,
    /// The club they play for, or the last one when `left_on` is set.
    #[schema(value_type = String, format = "uuid")]
    club_id: Uuid,
    /// The role for the season, which a team that buys the player now gets.
    role: Position,
    shirt_number: Option<i16>,
    /// The day they left the club, when they are in no squad of the season any more. No team can
    /// buy them then.
    #[schema(value_type = Option<String>, format = Date)]
    left_on: Option<Date>,
    /// Attributes the name and the date of birth.
    attribution: Attribution,
    /// Attributes the club, the role, the shirt number and the day they left.
    squad_attribution: SquadAttribution,
}

impl From<SeasonPlayer> for SeasonPlayerView {
    fn from(listed: SeasonPlayer) -> Self {
        let Stored {
            id,
            source,
            licence,
            value: player,
        } = listed.player;
        Self {
            id,
            name: player.name,
            date_of_birth: player.date_of_birth,
            club_id: listed.club_id,
            role: listed.role.into(),
            shirt_number: listed.shirt_number,
            left_on: listed.left_on,
            attribution: Attribution::new(source, player.source_id, licence),
            squad_attribution: SquadAttribution {
                source: source_name(listed.squad_source),
                revision_id: listed.squad_revision_id,
                licence: licence_name(listed.squad_licence),
            },
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ClubView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    #[schema(example = "Inter")]
    name: String,
    attribution: Attribution,
}

impl From<Stored<Club>> for ClubView {
    fn from(stored: Stored<Club>) -> Self {
        Self {
            id: stored.id,
            name: stored.value.name,
            attribution: Attribution::new(stored.source, stored.value.source_id, stored.licence),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CompetitionView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    #[schema(example = "Serie A")]
    name: String,
    attribution: Attribution,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SeasonView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    #[schema(example = "2026-27")]
    name: String,
    #[schema(value_type = String, format = Date)]
    starts_on: Date,
    #[schema(value_type = String, format = Date)]
    ends_on: Date,
    competition: CompetitionView,
    attribution: Attribution,
}

impl From<(Stored<Season>, Stored<Competition>)> for SeasonView {
    fn from((season, competition): (Stored<Season>, Stored<Competition>)) -> Self {
        Self {
            id: season.id,
            name: season.value.name,
            starts_on: season.value.starts_on,
            ends_on: season.value.ends_on,
            competition: CompetitionView {
                id: competition.id,
                name: competition.value.name,
                attribution: Attribution::new(
                    competition.source,
                    competition.value.source_id,
                    competition.licence,
                ),
            },
            attribution: Attribution::new(season.source, season.value.source_id, season.licence),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MatchdayView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    #[schema(example = 1)]
    number: i16,
    /// The first kickoff, once the calendar has it.
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    starts_at: Option<OffsetDateTime>,
    /// The last kickoff, once the calendar has it.
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    ends_at: Option<OffsetDateTime>,
    attribution: MatchdayAttribution,
}

impl From<Stored<Matchday>> for MatchdayView {
    fn from(stored: Stored<Matchday>) -> Self {
        Self {
            id: stored.id,
            number: stored.value.number,
            starts_at: stored.value.starts_at,
            ends_at: stored.value.ends_at,
            attribution: MatchdayAttribution {
                source: source_name(stored.source),
                licence: licence_name(stored.licence),
            },
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Seasons {
    seasons: Vec<SeasonView>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Clubs {
    clubs: Vec<ClubView>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Matchdays {
    matchdays: Vec<MatchdayView>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SeasonPlayers {
    players: Vec<SeasonPlayerView>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PlayersPage {
    players: Vec<PlayerView>,
    /// The path of the next page, or null on the last one. To ask for it by parameters, pass the
    /// `id` of the last player here as `after`.
    #[schema(example = "/v1/players?after=01a276f3-8119-7034-859e-f616a38255da&limit=100")]
    next: Option<String>,
}

/// Serializes `view` once and serves those bytes with an `ETag` hashed from them.
fn reply(headers: &HeaderMap, view: &impl Serialize) -> Response {
    match serde_json::to_vec(view) {
        Ok(body) => {
            let body = Bytes::from(body);
            cached(headers, body.clone(), &etag(&body), CACHE_CONTROL)
        }
        Err(error) => {
            tracing::error!(%error, "a registry view did not serialize");
            Problem::new(StatusCode::INTERNAL_SERVER_ERROR).into_response()
        }
    }
}

fn id(path: Result<Path<Uuid>, PathRejection>) -> Result<Uuid, Problem> {
    let Path(id) = path.map_err(|rejection| {
        Problem::new(StatusCode::BAD_REQUEST).with_detail(rejection.body_text())
    })?;
    Ok(id)
}

fn not_found() -> Problem {
    Problem::new(StatusCode::NOT_FOUND)
}

/// The seasons a league can play.
#[utoipa::path(
    get,
    path = "/v1/seasons",
    operation_id = "list_seasons",
    tag = "registry",
    responses(
        (status = 200, description = "Every season with its competition, the latest first", body = Seasons),
        (status = 304, description = "The cached copy is current"),
        (status = 503, description = "The registry is unavailable", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn seasons(State(db): State<Db>, headers: HeaderMap) -> Result<Response, Problem> {
    let seasons = db.seasons().await.map_err(|error| unavailable(&error))?;
    let seasons = seasons.into_iter().map(SeasonView::from).collect();
    Ok(reply(&headers, &Seasons { seasons }))
}

/// The clubs of a season.
#[utoipa::path(
    get,
    path = "/v1/seasons/{id}/clubs",
    operation_id = "list_season_clubs",
    tag = "registry",
    params(("id" = String, Path, format = "uuid", description = "The season")),
    responses(
        (status = 200, description = "The clubs entered in the season, by name", body = Clubs),
        (status = 304, description = "The cached copy is current"),
        (status = 400, description = "The id is not a uuid", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such season", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "The registry is unavailable", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn season_clubs(
    State(db): State<Db>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Result<Response, Problem> {
    let clubs = db
        .season_clubs(id(path)?)
        .await
        .map_err(|error| unavailable(&error))?
        .ok_or_else(not_found)?;
    let clubs = clubs.into_iter().map(ClubView::from).collect();
    Ok(reply(&headers, &Clubs { clubs }))
}

/// The matchdays of a season with their fixtures. A kick-off that is not known yet is left out.
#[utoipa::path(
    get,
    path = "/v1/seasons/{id}/matchdays",
    operation_id = "list_season_matchdays",
    tag = "registry",
    params(("id" = String, Path, format = "uuid", description = "The season")),
    responses(
        (status = 200, description = "The season's matchdays in order; empty until its calendar is imported", body = Matchdays),
        (status = 304, description = "The cached copy is current"),
        (status = 400, description = "The id is not a uuid", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such season", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "The registry is unavailable", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn season_matchdays(
    State(db): State<Db>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Result<Response, Problem> {
    let matchdays = db
        .season_matchdays(id(path)?)
        .await
        .map_err(|error| unavailable(&error))?
        .ok_or_else(not_found)?;
    let matchdays = matchdays.into_iter().map(MatchdayView::from).collect();
    Ok(reply(&headers, &Matchdays { matchdays }))
}

/// The players of a season with their club and role. A player who changed club is listed once, at
/// the current one.
#[utoipa::path(
    get,
    path = "/v1/seasons/{id}/players",
    operation_id = "list_season_players",
    tag = "registry",
    params(("id" = String, Path, format = "uuid", description = "The season")),
    responses(
        (status = 200, description = "Every player of the season by name; empty until its squads are imported", body = SeasonPlayers),
        (status = 304, description = "The cached copy is current"),
        (status = 400, description = "The id is not a uuid", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such season", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "The registry is unavailable", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn season_players(
    State(db): State<Db>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Result<Response, Problem> {
    let players = db
        .season_players(id(path)?)
        .await
        .map_err(|error| unavailable(&error))?
        .ok_or_else(not_found)?;
    let players = players.into_iter().map(SeasonPlayerView::from).collect();
    Ok(reply(&headers, &SeasonPlayers { players }))
}

/// A club.
#[utoipa::path(
    get,
    path = "/v1/clubs/{id}",
    operation_id = "read_club",
    tag = "registry",
    params(("id" = String, Path, format = "uuid", description = "The club")),
    responses(
        (status = 200, description = "The club", body = ClubView),
        (status = 304, description = "The cached copy is current"),
        (status = 400, description = "The id is not a uuid", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such club", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "The registry is unavailable", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn club(
    State(db): State<Db>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Result<Response, Problem> {
    let club = db
        .club(id(path)?)
        .await
        .map_err(|error| unavailable(&error))?
        .ok_or_else(not_found)?;
    Ok(reply(&headers, &ClubView::from(club)))
}

/// Every player of the registry, of any season.
#[utoipa::path(
    get,
    path = "/v1/players",
    operation_id = "list_players",
    tag = "registry",
    params(PlayersQuery),
    responses(
        (status = 200, description = "A page of players in id order", body = PlayersPage),
        (status = 304, description = "The cached copy is current"),
        (status = 400, description = "`after` is not a uuid, `limit` is not 1 to 500, or `wikidata` is not an item id or comes with `after`", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "The registry is unavailable", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn players(
    State(db): State<Db>,
    headers: HeaderMap,
    query: Result<Query<PlayersQuery>, QueryRejection>,
) -> Result<Response, Problem> {
    let Query(PlayersQuery {
        after,
        limit: Limit(limit),
        wikidata,
    }) = query.map_err(|rejection| {
        Problem::new(StatusCode::BAD_REQUEST).with_detail(rejection.body_text())
    })?;
    if let Some(WikidataId(qid)) = wikidata {
        if after.is_some() {
            return Err(Problem::new(StatusCode::BAD_REQUEST)
                .with_detail("wikidata names one player, so it takes no after"));
        }
        let players = db
            .player_by_source_id(Source::Wikidata, &qid)
            .await
            .map_err(|error| unavailable(&error))?
            .into_iter()
            .map(PlayerView::from)
            .collect();
        return Ok(reply(
            &headers,
            &PlayersPage {
                players,
                next: None,
            },
        ));
    }
    // One row past the page tells whether another page follows.
    let mut players = db
        .players(after, i64::from(limit) + 1)
        .await
        .map_err(|error| unavailable(&error))?;
    let next = if players.len() > usize::from(limit) {
        players.truncate(usize::from(limit));
        players
            .last()
            .map(|last| format!("/v1/players?after={}&limit={limit}", last.id))
    } else {
        None
    };
    let players = players.into_iter().map(PlayerView::from).collect();
    Ok(reply(&headers, &PlayersPage { players, next }))
}

/// A player with their clubs.
#[utoipa::path(
    get,
    path = "/v1/players/{id}",
    operation_id = "read_player",
    tag = "registry",
    params(("id" = String, Path, format = "uuid", description = "The player")),
    responses(
        (status = 200, description = "The player", body = PlayerView),
        (status = 304, description = "The cached copy is current"),
        (status = 400, description = "The id is not a uuid", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such player", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "The registry is unavailable", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn player(
    State(db): State<Db>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Result<Response, Problem> {
    let player = db
        .player(id(path)?)
        .await
        .map_err(|error| unavailable(&error))?
        .ok_or_else(not_found)?;
    Ok(reply(&headers, &PlayerView::from(player)))
}
