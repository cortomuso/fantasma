use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Json, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use fantasma_store::{
    LeagueMatchday, MatchdayState, Outdated, Requested, Run, ScoredLineup, ScoredMatchday,
    Standing, TeamScore,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::cups::advance;
use crate::leagues::{
    PAGE, PageQuery, READ, WRITE, body, database, id, next, not_found, page_after, private,
    problem, refused,
};
use crate::oidc::bearer_account;
use crate::rules::VERSION_CACHE_CONTROL;
use crate::scoring::score;
use crate::{AppState, Problem, tagged};

/// Something newer may replace what was read at any time, so every use asks whether it has.
pub(crate) const NEWEST_CACHE_CONTROL: HeaderValue = HeaderValue::from_static("private, no-cache");

type Reply = Result<Response, Response>;

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RunRequest {
    /// The final set being accepted, as the matchday's results name it.
    #[schema(value_type = String, format = "uuid")]
    fantavoti_set_id: Uuid,
}

/// What a league matchday was scored with. It never changes.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunView {
    /// Counts the times the matchday was scored; the newest counts.
    #[schema(minimum = 1)]
    version: i32,
    /// Absent when `imported`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    fantavoti_set_id: Option<Uuid>,
    /// Whether the run came with the league from another server, which kept the fantavoti. This
    /// server did not compute it.
    imported: bool,
    rules_version: i32,
    /// When the matchday started, as known when it was scored. The rosters, their roles and the
    /// lineups carried over are those of this moment.
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    deadline: OffsetDateTime,
    /// The member who asked for it; absent when the first final set scored the matchday.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    requested_by: Option<Uuid>,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    scored_at: OffsetDateTime,
}

impl From<Run> for RunView {
    fn from(run: Run) -> Self {
        Self {
            version: run.version,
            fantavoti_set_id: run.set_id,
            imported: run.set_id.is_none(),
            rules_version: run.rules_version,
            deadline: run.deadline,
            requested_by: run.requested_by,
            scored_at: run.scored_at,
        }
    }
}

/// Who counted in a starter's place.
#[derive(Debug, Serialize, ToSchema)]
pub struct PlaceView {
    #[schema(value_type = String, format = "uuid")]
    starter: Uuid,
    /// The starter, or who came on from the bench; absent when nobody counted.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    counted: Option<Uuid>,
    /// Theirs, in hundredths.
    #[serde(skip_serializing_if = "Option::is_none")]
    fantavoto: Option<i32>,
}

/// The lineup a team was scored with.
#[derive(Debug, Serialize, ToSchema)]
pub struct ScoredLineupView {
    /// The matchday it was submitted for: an earlier one when it was carried over.
    #[schema(minimum = 1)]
    matchday: i16,
    #[schema(minimum = 1)]
    version: i32,
    /// One for each starter.
    places: Vec<PlaceView>,
}

impl From<ScoredLineup> for ScoredLineupView {
    fn from(lineup: ScoredLineup) -> Self {
        Self {
            matchday: lineup.matchday,
            version: lineup.version,
            places: lineup
                .starters
                .into_iter()
                .zip(lineup.fielded.into_iter().zip(lineup.fantavoti))
                .map(|(starter, (counted, fantavoto))| PlaceView {
                    starter,
                    counted,
                    fantavoto,
                })
                .collect(),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CountedLineupView {
    /// None counted, so the team scored zero.
    None,
    /// The kick-off was put back since, and until it comes only the member who plays the team
    /// sees its lineup.
    Hidden,
    Visible(ScoredLineupView),
}

/// What a run gave a team.
#[derive(Debug, Serialize, ToSchema)]
pub struct TeamScoreView {
    #[schema(value_type = String, format = "uuid")]
    team_id: Uuid,
    /// In hundredths.
    total: i64,
    lineup: CountedLineupView,
}

/// A page of a run's scores.
#[derive(Debug, Serialize, ToSchema)]
pub struct ScoresView {
    /// One for each team the league season had, ordered by team id.
    scores: Vec<TeamScoreView>,
    /// Pass as `after` for the next page; absent on the last one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    next: Option<Uuid>,
}

impl ScoresView {
    /// The scores as `member_id` sees them.
    fn new(scores: Vec<TeamScore>, started: bool, member_id: Uuid) -> Self {
        Self {
            next: next(&scores, |score| score.team_id),
            scores: scores
                .into_iter()
                .map(|score| TeamScoreView {
                    team_id: score.team_id,
                    total: score.total,
                    lineup: match score.lineup {
                        None => CountedLineupView::None,
                        Some(lineup) if started || score.member_id == member_id => {
                            CountedLineupView::Visible(lineup.into())
                        }
                        Some(_) => CountedLineupView::Hidden,
                    },
                })
                .collect(),
        }
    }
}

/// A run and what it gave each team.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunResultsView {
    #[serde(flatten)]
    run: RunView,
    #[serde(flatten)]
    scores: ScoresView,
}

/// What has changed since a run.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutdatedView {
    /// The followed publisher has another final set for the matchday: a correction, or the set of
    /// a publisher followed since.
    Fantavoti,
    /// A lineup was entered for the matchday after the run.
    Lineups,
    /// Rules published before a kick-off that was put back apply to the matchday now.
    Rules,
}

impl From<Outdated> for OutdatedView {
    fn from(outdated: Outdated) -> Self {
        match outdated {
            Outdated::Fantavoti => Self::Fantavoti,
            Outdated::Lineups => Self::Lineups,
            Outdated::Rules => Self::Rules,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MatchdayStateView {
    /// The followed publisher has no final set for the matchday, or the league season follows
    /// nobody.
    NotScored,
    /// Its final set is about to score it.
    Queued,
    /// The rules cannot score it. Another final set, another publisher or a request for a run
    /// tries again.
    Failed { reason: String },
    /// The results of the newest run.
    Scored {
        run: RunView,
        /// Why the owner or an admin may want to score the matchday again; empty when nothing
        /// changed. Nothing here changes the results until they do.
        outdated: Vec<OutdatedView>,
        #[serde(flatten)]
        scores: ScoresView,
    },
}

/// Where a league season stands with a matchday.
#[derive(Debug, Serialize, ToSchema)]
pub struct MatchdayResultsView {
    #[serde(flatten)]
    state: MatchdayStateView,
    /// The final set to name when asking for a run; absent when there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    final_fantavoti_set_id: Option<Uuid>,
}

/// A team's total so far.
#[derive(Debug, Serialize, ToSchema)]
pub struct StandingView {
    #[schema(value_type = String, format = "uuid")]
    team_id: Uuid,
    /// In hundredths, over the matchdays below.
    total: i64,
    /// How many matchdays the team was scored for.
    #[schema(minimum = 0)]
    matchdays: i16,
}

impl From<Standing> for StandingView {
    fn from(standing: Standing) -> Self {
        Self {
            team_id: standing.team_id,
            total: standing.total,
            matchdays: standing.matchdays,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct StandingsView {
    /// Highest total first, and teams level on it by id.
    standings: Vec<StandingView>,
    /// Pass as `after` for the next page; absent on the last one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    next: Option<Uuid>,
}

/// Scores a matchday again, or for the first time after a failure, with the final set the request
/// names. Owner and admins. A league season's matchday is scored by itself once, when its
/// publisher sends the first final set; a correction, a late lineup or another publisher changes
/// nothing until this is called. Asking again with nothing changed returns the run there is, so a
/// request is safe to retry.
#[utoipa::path(
    post,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/matchdays/{matchday}/runs",
    operation_id = "request_scoring_run",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("matchday" = i16, Path, minimum = 1)
    ),
    request_body = RunRequest,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 200, description = "The newest run, which used the set", body = RunView),
        (status = 400, description = "The body names no set", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is a plain member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league season or matchday, or the caller is not in the league", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "The set is not the newest final one from the followed publisher for the formula in effect, the matchday has not started, or the rules cannot score it. An earlier run still counts", body = Problem, content_type = "application/problem+json"),
        (status = 429, description = "The account asked for too many evaluations of rules; retry after `Retry-After`", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn request(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, matchday)): Path<(String, String, String)>,
    request: Result<Json<RunRequest>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let league_id = id(&league_id)?;
    let league_season_id = id(&league_season_id)?;
    let matchday = matchday.parse().map_err(|_| not_found())?;
    let RunRequest { fantavoti_set_id } = body(request)?;
    state
        .limits
        .check_account(account_id)
        .map_err(IntoResponse::into_response)?;
    let refuse = |detail: &str| Err(problem(StatusCode::CONFLICT, detail));
    match state
        .db
        .request_run(
            account_id,
            league_id,
            league_season_id,
            matchday,
            fantavoti_set_id,
            score,
            advance,
        )
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?
    {
        Requested::Scored(run) => Ok(private(StatusCode::OK, RunView::from(run))),
        Requested::Failed(reason) => refuse(&format!("the rules cannot score it: {reason}")),
        Requested::AnotherSet(Some(set_id)) => {
            refuse(&format!("the final set to accept now is {set_id}"))
        }
        Requested::AnotherSet(None) => {
            refuse("the league season has no final set for the matchday to accept")
        }
        Requested::NotStarted => refuse("the matchday has not started"),
        Requested::NoSuchMatchday => Err(not_found()),
    }
}

/// One run of a matchday and the scores it gave. It never changes, so this carries a strong
/// `ETag`.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/matchdays/{matchday}/runs/{version}",
    operation_id = "read_scoring_run",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("matchday" = i16, Path, minimum = 1),
        ("version" = i32, Path, minimum = 1),
        PageQuery
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "Up to 50 scores", body = RunResultsView),
        (status = 304, description = "The cached copy is current"),
        (status = 400, description = "Invalid `after`", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such league season, matchday or run, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, matchday, version)): Path<(String, String, String, String)>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, READ)?;
    let after = page_after(query)?;
    let (league_season_id, member_id) =
        reader(&state, account_id, &league_id, &league_season_id).await?;
    let matchday = matchday.parse().map_err(|_| not_found())?;
    let version = version.parse().map_err(|_| not_found())?;
    let ScoredMatchday {
        run,
        started,
        scores,
    } = state
        .db
        .scoring_run(league_season_id, matchday, version, after, PAGE)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)?;
    let view = RunResultsView {
        run: run.into(),
        scores: ScoresView::new(scores, started, member_id),
    };
    // With the kick-off put back some lineups are hidden, for now.
    let cache_control = if started {
        VERSION_CACHE_CONTROL
    } else {
        NEWEST_CACHE_CONTROL
    };
    tagged(&headers, &view, cache_control)
}

/// The matchday's results, by the newest run, or why there are none. Revalidate them by `ETag`.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/matchdays/{matchday}/results",
    operation_id = "read_matchday_results",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("matchday" = i16, Path, minimum = 1),
        PageQuery
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "Where the matchday stands, with up to 50 scores", body = MatchdayResultsView),
        (status = 304, description = "The cached copy is current"),
        (status = 400, description = "Invalid `after`", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such league season or matchday, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn matchday(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, matchday)): Path<(String, String, String)>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, READ)?;
    let after = page_after(query)?;
    let (league_season_id, member_id) =
        reader(&state, account_id, &league_id, &league_season_id).await?;
    let matchday = matchday.parse().map_err(|_| not_found())?;
    let LeagueMatchday {
        started,
        final_set_id,
        state,
    } = state
        .db
        .league_matchday(league_season_id, matchday, after, PAGE)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)?;
    let view = MatchdayResultsView {
        state: match state {
            MatchdayState::NotScored => MatchdayStateView::NotScored,
            MatchdayState::Queued => MatchdayStateView::Queued,
            MatchdayState::Failed(reason) => MatchdayStateView::Failed { reason },
            MatchdayState::Scored {
                run,
                outdated,
                scores,
            } => MatchdayStateView::Scored {
                run: run.into(),
                outdated: outdated.into_iter().map(OutdatedView::from).collect(),
                scores: ScoresView::new(scores, started, member_id),
            },
        },
        final_fantavoti_set_id: final_set_id,
    };
    tagged(&headers, &view, NEWEST_CACHE_CONTROL)
}

/// Every team's total over the matchdays scored so far, by their newest runs. Revalidate it by
/// `ETag`.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/standings",
    operation_id = "read_standings",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        PageQuery
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "Up to 50 teams", body = StandingsView),
        (status = 304, description = "The cached copy is current"),
        (status = 400, description = "Invalid `after`", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such league season, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn standings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id)): Path<(String, String)>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, READ)?;
    let after = page_after(query)?;
    let (league_season_id, _) = reader(&state, account_id, &league_id, &league_season_id).await?;
    let standings = state
        .db
        .standings(league_season_id, after, PAGE)
        .await
        .map_err(|error| database(&error))?;
    let view = StandingsView {
        next: next(&standings, |standing| standing.team_id),
        standings: standings.into_iter().map(StandingView::from).collect(),
    };
    tagged(&headers, &view, NEWEST_CACHE_CONTROL)
}

/// The league season and the caller's membership of its league.
pub(crate) async fn reader(
    state: &AppState,
    account_id: Uuid,
    league_id: &str,
    league_season_id: &str,
) -> Result<(Uuid, Uuid), Response> {
    let league_season_id = id(league_season_id)?;
    let member_id = state
        .db
        .reader(account_id, id(league_id)?, league_season_id)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)?;
    Ok((league_season_id, member_id))
}
