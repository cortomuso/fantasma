use std::collections::BTreeMap;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Json, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fantasma_domain::formula::{Formula, Hook};
use fantasma_store::{
    CreatedPublisher, Fantavoti, FantavotiSet, MAX_PUBLISHERS, NeededFormula, NeededFormulas,
    PublishedFantavoti, Publisher,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::leagues::{PAGE, body, bounded, database, id, next, not_found, private, problem};
use crate::oidc::bearer_account;
use crate::rules::VERSION_CACHE_CONTROL;
use crate::{AppState, Problem, tagged};

const SCOPE: &str = "fantavoti:write";
const MAX_NAME: usize = 80;
/// A matchday fields some 320 players. This many still fit in a request body with the longest
/// formula.
const MAX_PLAYERS: usize = 800;
/// Hundredths, either way. Far past any score a formula means to give.
const MAX_FANTAVOTO: i32 = 10_000;

type Reply = Result<Response, Response>;

/// No publisher has used the formula, and it has yet to be checked.
#[derive(Debug, Clone, Copy)]
struct Unchecked;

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
    /// Whether the publisher expects to add nothing. The first final set scores the matchday for
    /// the leagues it serves, and later ones are corrections. A set that is not final is only read.
    r#final: bool,
    /// In any order, each player once. A player left out of a final set did not play.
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
    /// Whether the publisher expects to add nothing. A player left out of a final set did not play.
    r#final: bool,
    /// Ordered by player id.
    fantavoti: Vec<PlayerFantavoto>,
}

impl From<FantavotiSet> for FantavotiSetView {
    fn from(set: FantavotiSet) -> Self {
        let Fantavoti {
            season_id,
            matchday,
            formula,
            r#final,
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
            r#final,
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

/// Which matchday to list the formulas of.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct FormulasQuery {
    #[param(value_type = String, format = "uuid")]
    season_id: Uuid,
    #[param(minimum = 1)]
    matchday: i16,
    /// The `next` value from the previous page.
    after: Option<String>,
}

/// A fantavoto formula and how many leagues need it.
#[derive(Debug, Serialize, ToSchema)]
pub struct NeededFormulaView {
    /// Exactly as the league rules have it, so exactly as a set must name it.
    formula: String,
    #[schema(minimum = 1)]
    leagues: i64,
}

impl From<NeededFormula> for NeededFormulaView {
    fn from(needed: NeededFormula) -> Self {
        Self {
            formula: needed.formula,
            leagues: needed.leagues,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct NeededFormulasPage {
    /// Each formula once over all pages, in an order that does not follow the counts.
    formulas: Vec<NeededFormulaView>,
    /// Pass as `after` for the next page; absent on the last one.
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<String>,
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

/// Publishes a matchday's fantavoti for one formula, from its first kick-off on. They replace the
/// previous version whole, which stays readable. Sending the current version again, in any player
/// order, changes nothing and returns it, so a request is safe to retry. The same fantavoti sent
/// again as final are a new version.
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
        (status = 413, description = "The body is over 64 KiB"),
        (status = 429, description = "The account asked for too many evaluations of rules; retry after `Retry-After`", body = Problem, content_type = "application/problem+json")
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
    let NewFantavoti {
        formula,
        r#final,
        fantavoti,
    } = body(request)?;
    let by_player = by_player(&fantavoti)?;
    if formula.contains('\0') {
        return Err(refuse("the formula must not contain NUL characters"));
    }
    let fantavoti = Fantavoti {
        season_id,
        matchday,
        formula,
        r#final,
        by_player,
    };
    let mut checked = Err(Unchecked);
    loop {
        match state
            .db
            .publish_fantavoti(account_id, publisher_id, fantavoti.clone(), |_| checked)
            .await
            .map_err(|error| database(&error))?
        {
            PublishedFantavoti::Published(set) => {
                return Ok(private(StatusCode::OK, FantavotiSetView::from(set)));
            }
            PublishedFantavoti::NoSuchPublisher | PublishedFantavoti::NoSuchMatchday => {
                return Err(not_found());
            }
            PublishedFantavoti::NotStarted => {
                return Err(problem(
                    StatusCode::CONFLICT,
                    "the matchday has not started",
                ));
            }
            PublishedFantavoti::NotInSeason(players) => {
                return Err(refuse(&format!(
                    "in no squad of the season: {}",
                    players
                        .iter()
                        .map(Uuid::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
            // Waiting for a turn here holds neither a database connection nor the publisher.
            PublishedFantavoti::Refused(Unchecked) => {
                let formula = fantavoti.formula.clone();
                state
                    .limits
                    .check_in_turn(account_id, move || {
                        Formula::compile(Hook::Fantavoto, &formula).map(drop)
                    })
                    .await?
                    .map_err(|error| refuse(&format!("{}: {error}", Hook::Fantavoto.name())))?;
                checked = Ok(());
            }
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
    set_response(&headers, set, VERSION_CACHE_CONTROL)
}

pub(crate) fn set_response(
    headers: &HeaderMap,
    set: FantavotiSet,
    cache_control: HeaderValue,
) -> Reply {
    tagged(headers, &FantavotiSetView::from(set), cache_control)
}

/// The fantavoto formulas that the leagues following the publisher play a matchday with, and how
/// many leagues play with each. A set serves the leagues whose formula it names. Until the matchday
/// starts a league can still change its formula.
#[utoipa::path(
    get,
    path = "/v1/publishers/{publisher_id}/formulas",
    operation_id = "list_needed_formulas",
    tag = "publishers",
    params(("publisher_id" = String, Path, format = "uuid"), FormulasQuery),
    security(("bearer" = ["fantavoti:write"])),
    responses(
        (status = 200, description = "A page of formulas", body = NeededFormulasPage),
        (status = 400, description = "No such season or matchday, or `after` is not a `next` value", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `fantavoti:write`"),
        (status = 404, description = "The caller has no such publisher", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn formulas(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(publisher_id): Path<String>,
    query: Result<Query<FormulasQuery>, QueryRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, SCOPE)?;
    let publisher_id = id(&publisher_id)?;
    let Query(FormulasQuery {
        season_id,
        matchday,
        after,
    }) = query.map_err(|rejection| refuse(&rejection.body_text()))?;
    let after = after
        .map(|after| URL_SAFE_NO_PAD.decode(after))
        .transpose()
        .map_err(|_| refuse("`after` is not a `next` value"))?;
    match state
        .db
        .needed_formulas(
            account_id,
            publisher_id,
            season_id,
            matchday,
            after.as_deref(),
            PAGE,
        )
        .await
        .map_err(|error| database(&error))?
    {
        NeededFormulas::Page(formulas) => {
            let next = next(&formulas, |needed| URL_SAFE_NO_PAD.encode(&needed.hash));
            let formulas = formulas.into_iter().map(NeededFormulaView::from).collect();
            Ok(private(
                StatusCode::OK,
                NeededFormulasPage { formulas, next },
            ))
        }
        NeededFormulas::NoSuchPublisher => Err(not_found()),
        NeededFormulas::NoSuchMatchday => Err(refuse("there is no such season or matchday")),
    }
}
