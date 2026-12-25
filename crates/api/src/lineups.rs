use axum::extract::rejection::JsonRejection;
use axum::extract::{Json, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use fantasma_domain::rules::LINEUP;
use fantasma_domain::{Lineup, LineupVisibility, MissingLineup, Role, Unfielded, check_lineup};
use fantasma_store::{LineupVersion, MatchdayLineup, Selection, Submitted};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::leagues::{
    READ, WRITE, body, database, id, membership, not_found, private, problem, refused,
};
use crate::oidc::bearer_account;
use crate::rules::season_of;
use crate::teams::{role, rules};
use crate::{AppState, Problem};

type Reply = Result<Response, Response>;

/// The players a team sends out for a matchday. No player appears twice.
#[derive(Debug, Deserialize, ToSchema)]
pub struct NewLineup {
    /// In any order; their roles make the formation.
    #[schema(value_type = Vec<String>, min_items = 11, max_items = 11)]
    starters: Vec<Uuid>,
    /// In the order they come on, at most as many as the rules allow.
    #[schema(value_type = Vec<String>)]
    bench: Vec<Uuid>,
}

/// A submitted lineup.
#[derive(Debug, Serialize, ToSchema)]
pub struct LineupView {
    /// The matchday it was submitted for.
    #[schema(minimum = 1)]
    matchday: i16,
    /// Counts the lineups the team submitted for that matchday.
    #[schema(minimum = 1)]
    version: i32,
    #[schema(value_type = Vec<String>)]
    starters: Vec<Uuid>,
    /// In the order they come on.
    #[schema(value_type = Vec<String>)]
    bench: Vec<Uuid>,
    /// The rules version it was checked under, which also sets who sees it before its matchday
    /// starts.
    rules_version: i32,
    /// Whether it was submitted once its matchday had started.
    late: bool,
    /// The member who submitted it: the one who plays the team, the owner or an admin.
    #[schema(value_type = String, format = "uuid")]
    submitted_by: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    submitted_at: OffsetDateTime,
}

impl From<LineupVersion> for LineupView {
    fn from(lineup: LineupVersion) -> Self {
        Self {
            matchday: lineup.matchday,
            version: lineup.version,
            starters: lineup.starters,
            bench: lineup.bench,
            rules_version: lineup.rules_version,
            late: lineup.late,
            submitted_by: lineup.submitted_by,
            submitted_at: lineup.submitted_at,
        }
    }
}

/// The lineup that counts for a team on a matchday, as far as the caller may see it.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MatchdayLineupView {
    /// There is none, and without one the team scores zero.
    None,
    /// There is one, and only the member who plays the team sees it yet.
    Hidden,
    /// Its `matchday` is an earlier one when the rules carry the team's last lineup over.
    Visible(LineupView),
}

impl MatchdayLineupView {
    /// `found`, asked for `matchday`, as the member `viewer` sees it.
    fn new(found: MatchdayLineup, matchday: i16, viewer: Uuid) -> Result<Self, Response> {
        let Some(in_play) = found.lineup else {
            return Ok(Self::None);
        };
        if in_play.lineup.matchday != matchday
            && rules(&found.rules)?.lineup.missing() == MissingLineup::None
        {
            return Ok(Self::None);
        }
        let visible = viewer == found.member_id
            || in_play.started
            || rules(&in_play.rules)?.lineup.visibility() == LineupVisibility::OnSubmission;
        Ok(if visible {
            Self::Visible(in_play.lineup.into())
        } else {
            Self::Hidden
        })
    }
}

/// A lineup the rules turn down, as a response saying what is wrong with it.
fn unfielded(unfielded: Unfielded<Uuid>, rules: &Lineup) -> Response {
    problem(
        StatusCode::BAD_REQUEST,
        &match unfielded {
            Unfielded::Starters(count) => format!("a lineup has {LINEUP} starters, not {count}"),
            Unfielded::BenchTooLong(count) => format!(
                "the rules allow {} players on the bench, not {count}",
                rules.bench
            ),
            Unfielded::Duplicate(player_id) => {
                format!("player {player_id} is in the lineup twice")
            }
            Unfielded::NotHeld(player_id) => {
                format!("the team does not hold player {player_id} for this matchday")
            }
            Unfielded::Goalkeepers(count) => {
                format!("a lineup starts exactly one goalkeeper, not {count}")
            }
            Unfielded::NotAllowed(formation) => {
                format!("the rules do not allow the formation {formation}")
            }
        },
    )
}

/// Submits the team's lineup for a matchday. The member who plays the team may until the
/// matchday's first kick-off; the owner and admins may for any team, and after it the lineup is
/// recorded as late. It is checked under the rules the matchday is played under, against the
/// players the team held at the first kick-off, or holds now before it. Sending the current
/// lineup again changes nothing and returns it.
#[utoipa::path(
    put,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/teams/{team_id}/lineups/{matchday}",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("team_id" = String, Path, format = "uuid"),
        ("matchday" = i16, Path, minimum = 1)
    ),
    request_body = NewLineup,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 200, description = "The team's lineup for the matchday", body = LineupView),
        (status = 400, description = "Not eleven starters, too long a bench, a player twice or not on the team, not exactly one goalkeeper, or a formation the rules do not allow", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or a plain member named another member's team", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league, league season, team or matchday, or the caller is not in the league", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "The matchday has started and the caller is a plain member, or the team's member has left the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn submit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, team_id, matchday)): Path<(String, String, String, String)>,
    request: Result<Json<NewLineup>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let league_id = id(&league_id)?;
    let league_season_id = id(&league_season_id)?;
    let team_id = id(&team_id)?;
    let matchday = matchday.parse().map_err(|_| not_found())?;
    let NewLineup { starters, bench } = body(request)?;
    match state
        .db
        .submit_lineup(
            account_id,
            league_id,
            league_season_id,
            team_id,
            Selection {
                matchday,
                starters: starters.clone(),
                bench: bench.clone(),
            },
            |document, held| {
                let rules = rules(document)?.lineup;
                let held: Vec<(Uuid, Role)> = held
                    .iter()
                    .map(|&(player_id, position)| (player_id, role(position)))
                    .collect();
                check_lineup(&rules, &held, &starters, &bench)
                    .map(|_| ())
                    .map_err(|refused| unfielded(refused, &rules))
            },
        )
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?
    {
        Submitted::Submitted(lineup) => Ok(private(StatusCode::OK, LineupView::from(lineup))),
        Submitted::Refused(response) => Err(response),
        Submitted::NoSuchMatchday => Err(not_found()),
        Submitted::Started => Err(problem(
            StatusCode::CONFLICT,
            "the matchday has started: only the owner and admins still enter lineups",
        )),
    }
}

/// The lineup that counts for the team on a matchday: the last one submitted for it, or else,
/// when the rules carry it over, the one the latest earlier matchday had at this one's first
/// kick-off. Before the first kick-off the rules may hide it from everyone but the member who
/// plays the team, the owner and admins included.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/teams/{team_id}/lineups/{matchday}",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("team_id" = String, Path, format = "uuid"),
        ("matchday" = i16, Path, minimum = 1)
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "The lineup, or that there is none or the caller may not see it yet", body = MatchdayLineupView),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such league, league season, team or matchday, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, team_id, matchday)): Path<(String, String, String, String)>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, READ)?;
    let league = membership(&state, account_id, &league_id).await?;
    let season = season_of(&state, &league, &league_season_id).await?;
    let matchday = matchday.parse().map_err(|_| not_found())?;
    let found = state
        .db
        .matchday_lineup(season.id, id(&team_id)?, matchday)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)?;
    Ok(private(
        StatusCode::OK,
        MatchdayLineupView::new(found, matchday, league.member_id)?,
    ))
}
