use axum::extract::rejection::JsonRejection;
use axum::extract::{Json, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use fantasma_store::{Followed, FollowedPublisher, LeagueFantavoti};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::leagues::{
    READ, WRITE, body, database, id, membership, not_found, private, problem, refused,
};
use crate::oidc::bearer_account;
use crate::publishers::{FantavotiSetView, set_response};
use crate::rules::league_season;
use crate::{AppState, Problem};

/// A correction or a switch may replace the set at any time, so every use asks whether it has.
const FANTAVOTI_CACHE_CONTROL: HeaderValue = HeaderValue::from_static("private, no-cache");

type Reply = Result<Response, Response>;

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FollowRequest {
    /// The id the publisher gave the league.
    #[schema(value_type = String, format = "uuid")]
    publisher_id: Uuid,
}

/// Whose fantavoti a league season plays with.
#[derive(Debug, Serialize, ToSchema)]
pub struct FollowedPublisherView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    name: String,
    /// The publisher deleted its account and will publish nothing more. What it published still
    /// counts, and the league needs another publisher for what is missing.
    deleted: bool,
}

impl From<FollowedPublisher> for FollowedPublisherView {
    fn from(publisher: FollowedPublisher) -> Self {
        Self {
            id: publisher.id,
            name: publisher.name,
            deleted: publisher.deleted,
        }
    }
}

/// Makes the league season play with a publisher's fantavoti, in place of any other's. Owner and
/// admins. The publisher is not asked, and it sees the league's fantavoto formula but not which
/// league it is from.
#[utoipa::path(
    put,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/publisher",
    operation_id = "follow_publisher",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid")
    ),
    request_body = FollowRequest,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 200, description = "The publisher the league season follows now", body = FollowedPublisherView),
        (status = 400, description = "No such publisher", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is a plain member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league season, or the caller is not in the league", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "The publisher deleted its account", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn follow(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id)): Path<(String, String)>,
    request: Result<Json<FollowRequest>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let league_id = id(&league_id)?;
    let league_season_id = id(&league_season_id)?;
    let FollowRequest { publisher_id } = body(request)?;
    match state
        .db
        .follow_publisher(account_id, league_id, league_season_id, publisher_id)
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?
    {
        Followed::Following(publisher) => Ok(private(
            StatusCode::OK,
            FollowedPublisherView::from(publisher),
        )),
        Followed::NoSuchPublisher => Err(problem(StatusCode::BAD_REQUEST, "no such publisher")),
        Followed::PublisherDeleted => Err(problem(
            StatusCode::CONFLICT,
            "the publisher deleted its account and will publish nothing more",
        )),
    }
}

/// Makes the league season follow no publisher. Owner and admins.
#[utoipa::path(
    delete,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/publisher",
    operation_id = "unfollow_publisher",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid")
    ),
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 204, description = "The league season follows nobody, as it may have before"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is a plain member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league season, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn unfollow(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id)): Path<(String, String)>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    state
        .db
        .unfollow_publisher(account_id, id(&league_id)?, id(&league_season_id)?)
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The publisher the league season follows.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/publisher",
    operation_id = "read_followed_publisher",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid")
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "The publisher", body = FollowedPublisherView),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "The league season follows nobody, there is no such league season, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id)): Path<(String, String)>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, READ)?;
    let season = league_season(&state, account_id, &league_id, &league_season_id).await?;
    let publisher = state
        .db
        .followed_publisher(season.id)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(follows_nobody)?;
    Ok(private(
        StatusCode::OK,
        FollowedPublisherView::from(publisher),
    ))
}

/// The fantavoti the league plays the matchday with: the newest version its publisher sent for the
/// fantavoto formula in effect. A correction, another publisher or, before the matchday starts,
/// another formula changes the answer, so revalidate it by `ETag`.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/matchdays/{matchday}/fantavoti",
    operation_id = "read_league_fantavoti",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("matchday" = i16, Path, minimum = 1)
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "The version in use", body = FantavotiSetView),
        (status = 304, description = "The cached copy is current"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "The league season follows nobody, its publisher has sent nothing for the formula, there is no such league season or matchday, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn fantavoti(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, matchday)): Path<(String, String, String)>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, READ)?;
    let league = membership(&state, account_id, &league_id).await?;
    let league_season_id = id(&league_season_id)?;
    let matchday = matchday.parse().map_err(|_| not_found())?;
    match state
        .db
        .league_fantavoti(league.id, league_season_id, matchday)
        .await
        .map_err(|error| database(&error))?
    {
        LeagueFantavoti::Set(set) => set_response(&headers, set, FANTAVOTI_CACHE_CONTROL),
        LeagueFantavoti::NoSuchMatchday => Err(not_found()),
        LeagueFantavoti::NoPublisher => Err(follows_nobody()),
        LeagueFantavoti::NoSet {
            publisher_deleted: false,
        } => Err(problem(
            StatusCode::NOT_FOUND,
            "the publisher has sent nothing for the matchday and the league's formula yet",
        )),
        LeagueFantavoti::NoSet {
            publisher_deleted: true,
        } => Err(problem(
            StatusCode::NOT_FOUND,
            "the publisher deleted its account without sending anything for the matchday and the \
             league's formula",
        )),
    }
}

fn follows_nobody() -> Response {
    problem(
        StatusCode::NOT_FOUND,
        "the league season follows no publisher",
    )
}
