use std::collections::BTreeMap;

use axum::body::Bytes;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Json, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use fantasma_domain::formula::{Formula, Hook};
use fantasma_store::{
    CreatedPublisher, Fantavoti, FantavotiSet, MAX_PUBLISHERS, PublishedFantavoti, Publisher,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::leagues::{body, bounded, database, id, not_found, private, problem};
use crate::oidc::bearer_account;
use crate::rules::VERSION_CACHE_CONTROL;
use crate::{AppState, Problem, cached, etag};

const SCOPE: &str = "fantavoti:write";
const MAX_NAME: usize = 80;
/// A matchday fields some 320 players. This many still fit in a request body with the longest
/// formula.
const MAX_PLAYERS: usize = 800;
/// Hundredths, either way. Far past any score a formula means to give.
const MAX_FANTAVOTO: i32 = 10_000;

type Reply = Result<Response, Response>;

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewPublisher {
    /// 1 to 80 characters.
    #[schema(min_length = 1, max_length = 80)]
    name: String,
}

/// Who fantavoti come from. Its id is what an account gives a league to follow.
#[derive(Debug, Serialize, ToSchema)]
pub struct PublisherView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    name: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
}

impl From<Publisher> for PublisherView {
    fn from(publisher: Publisher) -> Self {
        Self {
            id: publisher.id,
            name: publisher.name,
            created_at: publisher.created_at,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PublishersView {
    /// Oldest first.
    publishers: Vec<PublisherView>,
}

/// What one formula gives the players of a matchday. Votes, stats and events stay with the client:
/// a request that carries any other field is refused.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewFantavoti {
    /// The fantavoto formula they were computed with, exactly as the league rules have it: another
    /// spacing is another formula.
    #[schema(max_length = 4096)]
    formula: String,
    /// In any order, each player once. A player left out did not play.
    #[schema(min_items = 1, max_items = 800)]
    fantavoti: Vec<PlayerFantavoto>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PlayerFantavoto {
    #[schema(value_type = String, format = "uuid")]
    player_id: Uuid,
    /// In hundredths, so 650 is 6.5.
    #[schema(minimum = -10_000, maximum = 10_000)]
    fantavoto: i32,
}

/// One version of a matchday's fantavoti. It never changes.
#[derive(Debug, Serialize, ToSchema)]
pub struct FantavotiSetView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    #[schema(value_type = String, format = "uuid")]
    publisher_id: Uuid,
    #[schema(value_type = String, format = "uuid")]
    season_id: Uuid,
    #[schema(minimum = 1)]
    matchday: i16,
    formula: String,
    /// Counts what the publisher sent for the matchday and the formula.
    #[schema(minimum = 1)]
    version: i32,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    published_at: OffsetDateTime,
    /// Ordered by player id.
    fantavoti: Vec<PlayerFantavoto>,
}

impl From<FantavotiSet> for FantavotiSetView {
    fn from(set: FantavotiSet) -> Self {
        let Fantavoti {
            season_id,
            matchday,
            formula,
            by_player,
        } = set.fantavoti;
        Self {
            id: set.id,
            publisher_id: set.publisher_id,
            season_id,
            matchday,
            formula,
            version: set.version,
            published_at: set.published_at,
            fantavoti: by_player
                .into_iter()
                .map(|(player_id, fantavoto)| PlayerFantavoto {
                    player_id,
                    fantavoto,
                })
                .collect(),
        }
    }
}

fn refuse(detail: &str) -> Response {
    problem(StatusCode::BAD_REQUEST, detail)
}

/// The fantavoti by player, when their number and values are within bounds and no player repeats.
fn by_player(entries: &[PlayerFantavoto]) -> Result<BTreeMap<Uuid, i32>, Response> {
    if entries.is_empty() || entries.len() > MAX_PLAYERS {
        return Err(refuse(&format!(
            "a set has 1 to {MAX_PLAYERS} players, not {}",
            entries.len()
        )));
    }
    let mut by_player = BTreeMap::new();
    for &PlayerFantavoto {
        player_id,
        fantavoto,
    } in entries
    {
        if !(-MAX_FANTAVOTO..=MAX_FANTAVOTO).contains(&fantavoto) {
            return Err(refuse(&format!(
                "the fantavoto of player {player_id} must be between -{MAX_FANTAVOTO} and \
                 {MAX_FANTAVOTO} hundredths"
            )));
        }
        if by_player.insert(player_id, fantavoto).is_some() {
            return Err(refuse(&format!("player {player_id} is in the set twice")));
        }
    }
    Ok(by_player)
}

/// Creates a publisher, which sends fantavoti under its own name and id. An account can have ten,
/// and none is ever removed.
#[utoipa::path(
    post,
    path = "/v1/publishers",
    operation_id = "create_publisher",
    tag = "publishers",
    request_body = NewPublisher,
    security(("bearer" = ["fantavoti:write"])),
    responses(
        (status = 201, description = "Created", body = PublisherView),
        (status = 400, description = "Invalid name", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `fantavoti:write`"),
        (status = 409, description = "The account has ten publishers already", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Result<Json<NewPublisher>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, SCOPE)?;
    let request = body(request)?;
    let name = bounded(&request.name, "name", MAX_NAME)?;
    match state
        .db
        .create_publisher(account_id, name)
        .await
        .map_err(|error| database(&error))?
    {
        CreatedPublisher::Created(publisher) => {
            Ok(private(StatusCode::CREATED, PublisherView::from(publisher)))
        }
        CreatedPublisher::Full => Err(problem(
            StatusCode::CONFLICT,
            &format!("an account has at most {MAX_PUBLISHERS} publishers"),
        )),
        CreatedPublisher::NoSuchAccount => Err(problem(
            StatusCode::UNAUTHORIZED,
            "the account no longer exists",
        )),
    }
}

/// The caller's publishers.
#[utoipa::path(
    get,
    path = "/v1/publishers",
    operation_id = "list_publishers",
    tag = "publishers",
    security(("bearer" = ["fantavoti:write"])),
    responses(
        (status = 200, description = "All of them, at most ten", body = PublishersView),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `fantavoti:write`")
    )
)]
pub async fn list(State(state): State<AppState>, headers: HeaderMap) -> Reply {
    let account_id = bearer_account(&state, &headers, SCOPE)?;
    let publishers = state
        .db
        .publishers(account_id)
        .await
        .map_err(|error| database(&error))?;
    Ok(private(
        StatusCode::OK,
        PublishersView {
            publishers: publishers.into_iter().map(PublisherView::from).collect(),
        },
    ))
}

/// Publishes a matchday's fantavoti for one formula, once the matchday is complete. They replace
/// the previous version whole, which stays readable. Sending the current version again, in any
/// player order, changes nothing and returns it, so a request is safe to retry.
#[utoipa::path(
    put,
    path = "/v1/publishers/{publisher_id}/seasons/{season_id}/matchdays/{matchday}/fantavoti",
    operation_id = "publish_fantavoti",
    tag = "publishers",
    params(
        ("publisher_id" = String, Path, format = "uuid"),
        ("season_id" = String, Path, format = "uuid"),
        ("matchday" = i16, Path, minimum = 1)
    ),
    request_body = NewFantavoti,
    security(("bearer" = ["fantavoti:write"])),
    responses(
        (status = 200, description = "The current version for the matchday and the formula", body = FantavotiSetView),
        (status = 400, description = "No players or too many, a player twice or in no squad of the season, a fantavoto out of bounds, a formula that does not compile, or a field that is not a fantavoto", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `fantavoti:write`"),
        (status = 404, description = "No such season or matchday, or the caller has no such publisher", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "The matchday has not started", body = Problem, content_type = "application/problem+json"),
        (status = 413, description = "The body is over 64 KiB")
    )
)]
pub async fn publish(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((publisher_id, season_id, matchday)): Path<(String, String, String)>,
    request: Result<Json<NewFantavoti>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, SCOPE)?;
    let publisher_id = id(&publisher_id)?;
    let season_id = id(&season_id)?;
    let matchday = matchday.parse().map_err(|_| not_found())?;
    let NewFantavoti { formula, fantavoti } = body(request)?;
    let by_player = by_player(&fantavoti)?;
    if formula.contains('\0') {
        return Err(refuse("the formula must not contain NUL characters"));
    }
    match state
        .db
        .publish_fantavoti(
            account_id,
            publisher_id,
            Fantavoti {
                season_id,
                matchday,
                formula,
                by_player,
            },
            |formula| Formula::compile(Hook::Fantavoto, formula).map(drop),
        )
        .await
        .map_err(|error| database(&error))?
    {
        PublishedFantavoti::Published(set) => {
            Ok(private(StatusCode::OK, FantavotiSetView::from(set)))
        }
        PublishedFantavoti::NoSuchPublisher | PublishedFantavoti::NoSuchMatchday => {
            Err(not_found())
        }
        PublishedFantavoti::NotStarted => Err(problem(
            StatusCode::CONFLICT,
            "the matchday has not started",
        )),
        PublishedFantavoti::NotInSeason(players) => Err(refuse(&format!(
            "in no squad of the season: {}",
            players
                .iter()
                .map(Uuid::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ))),
        PublishedFantavoti::Refused(error) => {
            Err(refuse(&format!("{}: {error}", Hook::Fantavoto.name())))
        }
    }
}

/// One version of the fantavoti a publisher of the caller sent. Versions never change, so this
/// carries a strong `ETag`.
#[utoipa::path(
    get,
    path = "/v1/publishers/{publisher_id}/fantavoti/{fantavoti_set_id}",
    operation_id = "read_fantavoti_set",
    tag = "publishers",
    params(
        ("publisher_id" = String, Path, format = "uuid"),
        ("fantavoti_set_id" = String, Path, format = "uuid")
    ),
    security(("bearer" = ["fantavoti:write"])),
    responses(
        (status = 200, description = "The version", body = FantavotiSetView),
        (status = 304, description = "The cached copy is current"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `fantavoti:write`"),
        (status = 404, description = "No such version, or the caller has no such publisher", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn read_set(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((publisher_id, fantavoti_set_id)): Path<(String, String)>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, SCOPE)?;
    let set = state
        .db
        .fantavoti_set(account_id, id(&publisher_id)?, id(&fantavoti_set_id)?)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)?;
    let body = Bytes::from(
        serde_json::to_vec(&FantavotiSetView::from(set)).map_err(|error| {
            tracing::error!(%error, "a fantavoti set does not serialize");
            problem(StatusCode::INTERNAL_SERVER_ERROR, "cannot show this set")
        })?,
    );
    let tag = etag(&body);
    Ok(cached(&headers, body, &tag, VERSION_CACHE_CONTROL))
}
