mod check;

use std::error::Error;

use axum::Json;
use axum::body::Body;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use fantasma_domain::Rules;
use fantasma_store::{Imported, KnownSeason, LeagueToImport, Source};
use http_body_util::{BodyExt, LengthLimitError};
use serde::{Deserialize, Serialize};
use serde_json::error::Category;
use sha2::{Digest, Sha256};
use tokio::sync::OwnedSemaphorePermit;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::LeagueFile;
use crate::auth::unavailable;
use crate::document::AnyObject;
use crate::leagues::{LeagueView, MAX_DISPLAY_NAME, WRITE, database, private, problem, trimmed};
use crate::limits::MAX_LEAGUE_FILE_BYTES;
use crate::oidc::bearer_account;
use crate::problem::CONTENT_TYPE;
use crate::registry::source_named;
use crate::{AppState, Problem};

/// What is wrong may quote the file, which is as long as its author likes.
const MAX_DETAIL: usize = 500;

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ImportQuery {
    /// The id in the file of the member you are, or `none` when you are not one of them. They
    /// must still be in the league. You own the new league either way.
    #[param(required = true, example = "m1")]
    seat: Option<String>,
    /// What the league calls you, with `seat=none` only. 1 to 40 characters.
    display_name: Option<String>,
}

/// Who the importer becomes.
enum Seat {
    Taken(String),
    New { display_name: String },
}

impl TryFrom<ImportQuery> for Seat {
    type Error = String;

    fn try_from(query: ImportQuery) -> Result<Self, String> {
        match (query.seat, query.display_name) {
            (None, _) => {
                Err("seat is missing: the id in the file of the member you are, or none".to_owned())
            }
            (Some(seat), Some(name)) if seat == "none" => trimmed(&name, MAX_DISPLAY_NAME)
                .map(|name| Self::New {
                    display_name: name.to_owned(),
                })
                .map_err(|error| format!("display_name {error}")),
            (Some(seat), None) if seat == "none" => {
                Err("seat=none needs a display_name, which the league will call you".to_owned())
            }
            (Some(_), Some(_)) => {
                Err("display_name is only for seat=none: a member keeps their name".to_owned())
            }
            (Some(seat), None) => Ok(Self::Taken(seat)),
        }
    }
}

/// An entry of the file this server's football registry does not have.
#[derive(Debug, Serialize, ToSchema)]
pub struct MissingEntry {
    #[schema(example = "wikidata")]
    source: String,
    source_id: String,
    /// As the file has it.
    name: String,
}

/// RFC 9457 problem details of a refused file.
#[derive(Debug, Serialize, ToSchema)]
pub struct ImportProblem {
    #[serde(flatten)]
    problem: Problem,
    /// Every season missing from the registry. Comes with `missing_players`, when either has any.
    #[serde(skip_serializing_if = "Option::is_none")]
    missing_seasons: Option<Vec<MissingEntry>>,
    /// Every player missing from the registry.
    #[serde(skip_serializing_if = "Option::is_none")]
    missing_players: Option<Vec<MissingEntry>>,
}

impl IntoResponse for ImportProblem {
    fn into_response(self) -> Response {
        let headers = [(header::CONTENT_TYPE, CONTENT_TYPE)];
        (StatusCode::UNPROCESSABLE_ENTITY, headers, Json(self)).into_response()
    }
}

/// The entries of the registry a file names, `None` where the registry has none.
struct Registry {
    seasons: Vec<Option<KnownSeason>>,
    players: Vec<Option<Uuid>>,
}

/// Rules of the file still to be checked, and where they are.
struct Unchecked {
    place: String,
    rules: Rules,
}

fn refuse(detail: &str) -> Response {
    let detail: String = if detail.chars().count() > MAX_DETAIL {
        detail
            .chars()
            .take(MAX_DETAIL)
            .chain("...".chars())
            .collect()
    } else {
        detail.to_owned()
    };
    problem(StatusCode::UNPROCESSABLE_ENTITY, &detail)
}

/// The body and its SHA-256.
async fn receive(body: Body) -> Result<(Vec<u8>, [u8; 32]), Response> {
    let mut body = body;
    let mut bytes = Vec::new();
    let mut hash = Sha256::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|error| unreadable(&error))?;
        if let Ok(data) = frame.into_data() {
            hash.update(&data);
            bytes.extend_from_slice(&data);
        }
    }
    Ok((bytes, hash.finalize().into()))
}

fn unreadable(error: &axum::Error) -> Response {
    let mut cause: Option<&(dyn Error + 'static)> = Some(error);
    while let Some(error) = cause {
        if error.is::<LengthLimitError>() {
            return too_large();
        }
        cause = error.source();
    }
    problem(StatusCode::BAD_REQUEST, "the file did not arrive whole")
}

fn too_large() -> Response {
    problem(
        StatusCode::PAYLOAD_TOO_LARGE,
        &format!("a league file has at most {MAX_LEAGUE_FILE_BYTES} bytes"),
    )
}

fn parse(bytes: &[u8]) -> Result<LeagueFile, String> {
    #[derive(Deserialize)]
    struct Versioned {
        version: serde_json::Number,
    }
    serde_json::from_slice(bytes).map_err(|error| {
        // Another version may have fields this one does not, and they would come up first.
        match serde_json::from_slice(bytes) {
            Ok(Versioned { version })
                if error.classify() == Category::Data && version != 1.into() =>
            {
                format!("version {version} of the format is not supported, only 1 is")
            }
            _ => error.to_string(),
        }
    })
}

async fn registry(state: &AppState, file: &LeagueFile) -> Result<Registry, Response> {
    let seasons: Vec<_> = file
        .seasons
        .iter()
        .map(|season| named(&season.source, &season.source_id))
        .collect();
    let players: Vec<_> = file
        .players
        .iter()
        .map(|player| named(&player.source, &player.source_id))
        .collect();
    let ask: Vec<_> = seasons.iter().flatten().copied().collect();
    let known = state.db.seasons_named(&ask).await;
    let seasons = answers(&seasons, known.map_err(|error| database(&error))?);
    let ask: Vec<_> = players.iter().flatten().copied().collect();
    let known = state.db.players_named(&ask).await;
    let players = answers(&players, known.map_err(|error| database(&error))?);
    Ok(Registry { seasons, players })
}

/// An entry the registry could have.
fn named<'a>(source: &str, source_id: &'a str) -> Option<(Source, &'a str)> {
    // Postgres takes no text with NUL characters.
    source_named(source)
        .filter(|_| !source_id.contains('\0'))
        .map(|source| (source, source_id))
}

/// Puts the answers to what was asked back in the places of all entries.
fn answers<Q, A>(entries: &[Option<Q>], answers: Vec<Option<A>>) -> Vec<Option<A>> {
    let mut answers = answers.into_iter();
    entries
        .iter()
        .map(|entry| entry.as_ref().and_then(|_| answers.next().flatten()))
        .collect()
}

/// What the registry lacks, if anything.
fn missing(file: &LeagueFile, registry: &Registry) -> Option<ImportProblem> {
    let seasons: Vec<_> = file
        .seasons
        .iter()
        .zip(&registry.seasons)
        .filter(|(_, known)| known.is_none())
        .map(|(season, _)| MissingEntry {
            source: season.source.clone(),
            source_id: season.source_id.clone(),
            name: season.name.clone(),
        })
        .collect();
    let players: Vec<_> = file
        .players
        .iter()
        .zip(&registry.players)
        .filter(|(_, known)| known.is_none())
        .map(|(player, _)| MissingEntry {
            source: player.source.clone(),
            source_id: player.source_id.clone(),
            name: player.name.clone(),
        })
        .collect();
    if seasons.is_empty() && players.is_empty() {
        return None;
    }
    let problem = Problem::new(StatusCode::UNPROCESSABLE_ENTITY).with_detail(format!(
        "the football registry of this server lacks {} of the league's seasons and {} of its \
         players, listed in missing_seasons and missing_players",
        seasons.len(),
        players.len()
    ));
    Some(ImportProblem {
        problem,
        missing_seasons: Some(seasons),
        missing_players: Some(players),
    })
}

/// Parses and checks the file, all but its rules. Gives `place` back for as long as the league is
/// in memory.
async fn read(
    state: &AppState,
    place: OwnedSemaphorePermit,
    bytes: Vec<u8>,
    seat: Seat,
) -> Result<(OwnedSemaphorePermit, LeagueToImport, Vec<Unchecked>), Response> {
    // A request that times out does not stop the work in progress, so the guards go with it.
    let guards = (place, state.limits.turn_to_read().await);
    let (guards, file) = tokio::task::spawn_blocking(move || (guards, parse(&bytes)))
        .await
        .map_err(|error| unavailable(&error).into_response())?;
    let file = file.map_err(|error| refuse(&error))?;
    let registry = registry(state, &file).await?;
    if let Some(problem) = missing(&file, &registry) {
        return Err(problem.into_response());
    }
    tokio::task::spawn_blocking(move || {
        let (place, _turn) = guards;
        let (league, rules) = check::league(file, registry, seat)?;
        Ok((place, league, rules))
    })
    .await
    .map_err(|error| unavailable(&error).into_response())?
    .map_err(|error: String| refuse(&error))
}

/// Makes a new league of a file from `/v1/leagues/{league_id}/export`, of this server or another.
/// The caller owns it. They take the place of the member `seat` names, with their team and
/// results; everyone else in the file is a member without an account, whatever their role was,
/// until they accept a code from `POST /v1/leagues/{league_id}/members/{member_id}/invites`.
/// The whole file is imported or nothing is. Sending the same file again returns the league it
/// made, while the caller is in it.
///
/// Anyone can edit a file, so this server vouches for none of it: the league has `imported_at`
/// and its scoring runs say `imported`. Every season and player must be in the football registry
/// of this server, and a matchday scored in the file must have started here. An account imports 3
/// files, then one every 10 minutes.
#[utoipa::path(
    post,
    path = "/v1/leagues/import",
    operation_id = "import_league",
    tag = "leagues",
    params(ImportQuery),
    request_body(content = inline(AnyObject), description = "A league file in the format of `/schemas/league/v1.json`, up to 16 MiB", content_type = "application/json"),
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 200, description = "The caller imported this file before; the league it made", body = LeagueView),
        (status = 201, description = "Imported", body = LeagueView),
        (status = 400, description = "The body did not arrive whole", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`"),
        (status = 413, description = "The file is larger than 16 MiB", body = Problem, content_type = "application/problem+json"),
        (status = 422, description = "`seat` is missing or names nobody in the league, the file is of another version or breaks a rule of the format, with the place in the file, or this server's football registry lacks some of its seasons or players, all listed", body = ImportProblem, content_type = "application/problem+json"),
        (status = 429, description = "The account imported too many files, or the server is reading as many as it can", body = Problem, content_type = "application/problem+json", headers(("retry-after" = i64, description = "Seconds to wait")))
    )
)]
pub async fn import(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<ImportQuery>, QueryRejection>,
    body: Body,
) -> Result<Response, Response> {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let seat = query
        .map_err(|rejection| rejection.body_text())
        .and_then(|Query(query)| Seat::try_from(query))
        .map_err(|error| refuse(&error))?;
    let place = state
        .limits
        .admit_import(account_id)
        .map_err(IntoResponse::into_response)?;
    let (bytes, hash) = receive(body).await?;
    if let Some(league) = state
        .db
        .imported_league(account_id, &hash)
        .await
        .map_err(|error| database(&error))?
    {
        return Ok(private(StatusCode::OK, LeagueView::from(league)));
    }
    let (_place, league, rules) = read(&state, place, bytes, seat).await?;
    for Unchecked { place, rules } in rules {
        state
            .limits
            .in_turn(move || rules.check().map(drop))
            .await?
            .map_err(|invalid| refuse(&format!("{place}: {invalid}")))?;
    }
    let imported = state
        .db
        .import_league(account_id, &hash, league)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(|| problem(StatusCode::UNAUTHORIZED, "the account no longer exists"))?;
    Ok(match imported {
        Imported::New(league) => private(StatusCode::CREATED, LeagueView::from(league)),
        Imported::Already(league) => private(StatusCode::OK, LeagueView::from(league)),
    })
}
