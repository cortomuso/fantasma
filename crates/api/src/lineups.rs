use std::collections::HashMap;
use std::collections::hash_map::Entry;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Json, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use fantasma_domain::rules::LINEUP;
use fantasma_domain::{Lineup, LineupVisibility, MissingLineup, Role, Unfielded, check_lineup};
use fantasma_store::{JudgedLineup, LineupVersion, MatchdayLineup, Selection, Submitted};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::leagues::{
    PAGE, PageQuery, READ, WRITE, body, database, id, membership, next, not_found, page_after,
    private, problem, refused,
};
use crate::oidc::bearer_account;
use crate::rules::{VersionsQuery, season_of, version_after};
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

/// What a team has for a matchday.
#[derive(Debug, Serialize, ToSchema)]
pub struct TeamLineupView {
    #[schema(value_type = String, format = "uuid")]
    team_id: Uuid,
    #[serde(flatten)]
    lineup: MatchdayLineupView,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LineupsPage {
    /// One for each team, ordered by team id.
    lineups: Vec<TeamLineupView>,
    /// Pass as `after` for the next page; absent on the last one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    next: Option<Uuid>,
}

/// One version of a team's lineup, as far as the caller may see it.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LineupVersionView {
    /// Only the member who plays the team sees it yet.
    Hidden,
    Visible(LineupView),
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LineupVersionsPage {
    /// Oldest first.
    versions: Vec<LineupVersionView>,
    /// Pass as `after` for the next page; absent on the last one.
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<i32>,
}

/// A member reading lineups of one league season.
pub(crate) struct Viewer {
    member_id: Uuid,
    /// The rules read so far, by version.
    rules: HashMap<i32, Lineup>,
}

impl Viewer {
    pub(crate) fn new(member_id: Uuid) -> Self {
        Self {
            member_id,
            rules: HashMap::new(),
        }
    }

    fn rules(&mut self, version: i32, document: &str) -> Result<&Lineup, Response> {
        Ok(match self.rules.entry(version) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => new.insert(rules(document)?.lineup),
        })
    }

    /// Whether this member sees a lineup of the team `played_by` plays, checked under version
    /// `rules_version` of the rules, for a matchday that has `started` or not.
    pub(crate) fn sees(
        &mut self,
        played_by: Uuid,
        rules_version: i32,
        document: &str,
        started: bool,
    ) -> Result<bool, Response> {
        Ok(self.member_id == played_by
            || started
            || self.rules(rules_version, document)?.visibility() == LineupVisibility::OnSubmission)
    }

    /// The lineup of the team `played_by` plays, unless it is still hidden from this member.
    fn show(
        &mut self,
        played_by: Uuid,
        judged: JudgedLineup,
    ) -> Result<Option<LineupView>, Response> {
        let JudgedLineup {
            lineup,
            rules,
            started,
        } = judged;
        let visible = self.sees(played_by, lineup.rules_version, &rules, started)?;
        Ok(visible.then(|| lineup.into()))
    }

    /// `found`, asked for `matchday`.
    fn matchday_lineup(
        &mut self,
        found: MatchdayLineup,
        matchday: i16,
    ) -> Result<MatchdayLineupView, Response> {
        let Some(judged) = found.lineup else {
            return Ok(MatchdayLineupView::None);
        };
        if judged.lineup.matchday != matchday
            && self.rules(found.rules_version, &found.rules)?.missing() == MissingLineup::None
        {
            return Ok(MatchdayLineupView::None);
        }
        Ok(self
            .show(found.member_id, judged)?
            .map_or(MatchdayLineupView::Hidden, MatchdayLineupView::Visible))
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
    operation_id = "submit_lineup",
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
    operation_id = "read_lineup",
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
        Viewer::new(league.member_id).matchday_lineup(found, matchday)?,
    ))
}

/// Every team's lineup for a matchday, ordered by team id, each as the team's own read returns it.
/// A lineup submitted moments ago may not be listed yet. The team's own read has it at once.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/matchdays/{matchday}/lineups",
    operation_id = "list_matchday_lineups",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("matchday" = i16, Path, minimum = 1),
        PageQuery
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "A page of lineups", body = LineupsPage),
        (status = 400, description = "`after` is not a team id", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such league, league season or matchday, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn for_matchday(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, matchday)): Path<(String, String, String)>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Reply {
    let after = page_after(query)?;
    let account_id = bearer_account(&state, &headers, READ)?;
    let league = membership(&state, account_id, &league_id).await?;
    let season = season_of(&state, &league, &league_season_id).await?;
    let matchday = matchday.parse().map_err(|_| not_found())?;
    let teams = state
        .db
        .matchday_lineups(season.id, matchday, after, PAGE)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)?;
    let next = next(&teams, |team| team.team_id);
    let mut viewer = Viewer::new(league.member_id);
    let lineups = teams
        .into_iter()
        .map(|team| {
            Ok(TeamLineupView {
                team_id: team.team_id,
                lineup: viewer.matchday_lineup(team, matchday)?,
            })
        })
        .collect::<Result<_, Response>>()?;
    Ok(private(StatusCode::OK, LineupsPage { lineups, next }))
}

/// Every version of the lineup the team submitted for a matchday, oldest first. A version still
/// hidden from the caller says nothing else. A lineup carried over from an earlier matchday is
/// among that one's versions.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/teams/{team_id}/lineups/{matchday}/versions",
    operation_id = "list_lineup_versions",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("team_id" = String, Path, format = "uuid"),
        ("matchday" = i16, Path, minimum = 1),
        VersionsQuery
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "A page of versions, empty when the team submitted none", body = LineupVersionsPage),
        (status = 400, description = "`after` is not a version", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such league, league season, team or matchday, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn versions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, team_id, matchday)): Path<(String, String, String, String)>,
    query: Result<Query<VersionsQuery>, QueryRejection>,
) -> Reply {
    let after = version_after(query)?;
    let account_id = bearer_account(&state, &headers, READ)?;
    let league = membership(&state, account_id, &league_id).await?;
    let season = season_of(&state, &league, &league_season_id).await?;
    let matchday = matchday.parse().map_err(|_| not_found())?;
    let found = state
        .db
        .lineup_versions(season.id, id(&team_id)?, matchday, after, PAGE)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)?;
    let next = next(&found.versions, |judged| judged.lineup.version);
    let mut viewer = Viewer::new(league.member_id);
    let versions = found
        .versions
        .into_iter()
        .map(|judged| {
            Ok(viewer
                .show(found.member_id, judged)?
                .map_or(LineupVersionView::Hidden, LineupVersionView::Visible))
        })
        .collect::<Result<_, Response>>()?;
    Ok(private(
        StatusCode::OK,
        LineupVersionsPage { versions, next },
    ))
}
