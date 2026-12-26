use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Json, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use fantasma_domain::{
    Format, Match, Round, Side, Standing, TieBreaker, Unplayable, check_rounds, round_robin, table,
};
use fantasma_store::{
    ChangedRound, CompetitionMatch, CompetitionResults, CompetitionRound, CompetitionRounds,
    CreatedCompetition, Draw, LeagueCompetition, MAX_COMPETITIONS, NewCompetition, NewRound,
    Pairing, ScoredSide, Unavailable,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::leagues::{
    MAX_NAME, PAGE, PageQuery, READ, WRITE, body, bounded, database, id, next, not_found,
    page_after, private, problem, refused,
};
use crate::oidc::bearer_account;
use crate::results::{NEWEST_CACHE_CONTROL, reader};
use crate::{AppState, Problem, tagged};

const MIN_TEAMS: usize = 2;
/// So that a table is one page.
const MAX_TEAMS: usize = 50;

type Reply = Result<Response, Response>;

/// A competition played on the lineups of a league season.
#[derive(Debug, Serialize, ToSchema)]
pub struct LeagueCompetitionView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    name: String,
    #[schema(value_type = Format)]
    format: serde_json::Value,
    /// The teams that take part, in draw order.
    #[schema(value_type = Vec<String>)]
    team_ids: Vec<Uuid>,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
}

impl LeagueCompetitionView {
    fn new(competition: LeagueCompetition) -> Result<Self, Response> {
        Ok(Self {
            id: competition.id,
            name: competition.name,
            format: serde_json::from_str(&competition.format).map_err(|error| {
                tracing::error!(%error, "a stored format is not JSON");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            })?,
            team_ids: competition.team_ids,
            created_at: competition.created_at,
        })
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LeagueCompetitionsPage {
    competitions: Vec<LeagueCompetitionView>,
    /// Pass as `after` for the next page; absent on the last one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    next: Option<Uuid>,
}

/// Two teams that meet.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PairingBody {
    #[schema(value_type = String, format = "uuid")]
    home_team_id: Uuid,
    #[schema(value_type = String, format = "uuid")]
    away_team_id: Uuid,
}

/// The matches a competition plays on a matchday.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RoundBody {
    /// It must not have started.
    #[schema(minimum = 1)]
    matchday: i16,
    /// A team of the competition without a match rests.
    matches: Vec<PairingBody>,
}

impl From<RoundBody> for NewRound {
    fn from(round: RoundBody) -> Self {
        Self {
            matchday: round.matchday,
            matches: round
                .matches
                .into_iter()
                .map(|pairing| Pairing {
                    home_team_id: pairing.home_team_id,
                    away_team_id: pairing.away_team_id,
                })
                .collect(),
        }
    }
}

/// A competition to create, with either `matchdays` or `rounds`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewLeagueCompetition {
    /// 1 to 80 characters.
    name: String,
    format: Format,
    /// 2 to 50 teams of the league season, each once. All of them when absent.
    #[schema(value_type = Option<Vec<String>>, min_items = 2, max_items = 50)]
    team_ids: Option<Vec<Uuid>>,
    /// The matchday of each round of a calendar drawn at random, in which the teams all meet each
    /// other as evenly as the rounds allow, home and away.
    #[schema(min_items = 1)]
    matchdays: Option<Vec<i16>>,
    /// The league's own calendar.
    #[schema(min_items = 1)]
    rounds: Option<Vec<RoundBody>>,
}

/// What a match gave its teams. Totals are in hundredths.
#[derive(Debug, Serialize, ToSchema)]
pub struct MatchResultView {
    /// The matchday's newest scoring run.
    #[schema(minimum = 1)]
    run_version: i32,
    /// With what the rules add for playing at home.
    home_total: i64,
    away_total: i64,
    home_goals: i32,
    away_goals: i32,
    /// Table points.
    home_points: i16,
    away_points: i16,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MatchView {
    #[schema(value_type = String, format = "uuid")]
    home_team_id: Uuid,
    #[schema(value_type = String, format = "uuid")]
    away_team_id: Uuid,
    /// Absent until the matchday is scored.
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<MatchResultView>,
}

impl From<CompetitionMatch> for MatchView {
    fn from(CompetitionMatch { teams, result }: CompetitionMatch) -> Self {
        Self {
            home_team_id: teams.home_team_id,
            away_team_id: teams.away_team_id,
            result: result.map(|result| MatchResultView {
                run_version: result.run_version,
                home_total: result.home.total,
                away_total: result.away.total,
                home_goals: result.home.goals,
                away_goals: result.away.goals,
                home_points: result.home.points,
                away_points: result.away.points,
            }),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RoundView {
    #[schema(minimum = 1)]
    round: i16,
    #[schema(minimum = 1)]
    matchday: i16,
    /// The teams of the competition without a match, in draw order.
    #[schema(value_type = Vec<String>)]
    resting_team_ids: Vec<Uuid>,
    matches: Vec<MatchView>,
}

impl RoundView {
    fn new(round: CompetitionRound, team_ids: &[Uuid]) -> Self {
        let plays = |id: &Uuid| {
            round
                .matches
                .iter()
                .any(|game| [game.teams.home_team_id, game.teams.away_team_id].contains(id))
        };
        Self {
            round: round.round,
            matchday: round.matchday,
            resting_team_ids: team_ids.iter().copied().filter(|id| !plays(id)).collect(),
            matches: round.matches.into_iter().map(MatchView::from).collect(),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RoundsPage {
    rounds: Vec<RoundView>,
    /// Pass as `after` for the next page; absent on the last one.
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<i16>,
}

/// A team's place in the table, over the matches that have a result.
#[derive(Debug, Serialize, ToSchema)]
pub struct TableRowView {
    /// Teams level on everything share it.
    #[schema(minimum = 1)]
    rank: usize,
    #[schema(value_type = String, format = "uuid")]
    team_id: Uuid,
    played: u32,
    won: u32,
    drawn: u32,
    lost: u32,
    points: i64,
    goals_for: i64,
    goals_against: i64,
    /// What the team counted for in those matches, in hundredths.
    total: i64,
}

impl From<Standing<Uuid>> for TableRowView {
    fn from(standing: Standing<Uuid>) -> Self {
        Self {
            rank: standing.rank,
            team_id: standing.team,
            played: standing.played,
            won: standing.won,
            drawn: standing.drawn,
            lost: standing.lost,
            points: standing.points,
            goals_for: standing.goals_for,
            goals_against: standing.goals_against,
            total: standing.total,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TableView {
    /// What orders teams level on points, the first that tells them apart. The rules of the last
    /// round with a result say so.
    tie_breakers: [TieBreaker; 4],
    /// Every team of the competition, by rank and then in draw order.
    teams: Vec<TableRowView>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct RoundsQuery {
    /// The `next` value from the previous page.
    after: Option<i16>,
}

fn invalid(detail: &str) -> Response {
    problem(StatusCode::UNPROCESSABLE_ENTITY, detail)
}

fn unavailable(reason: Unavailable) -> Response {
    match reason {
        Unavailable::NoSuchMatchday(matchday) => {
            invalid(&format!("the season has no matchday {matchday}"))
        }
        Unavailable::Settled(matchday) => problem(
            StatusCode::CONFLICT,
            &format!("matchday {matchday} has started or been scored"),
        ),
    }
}

/// Why `teams` cannot play `rounds`.
fn unplayable(teams: &[Uuid], rounds: &[NewRound]) -> Result<(), String> {
    let rounds: Vec<_> = rounds
        .iter()
        .map(|round| Round {
            matchday: round.matchday,
            matches: round
                .matches
                .iter()
                .map(|pairing| Match {
                    home: pairing.home_team_id,
                    away: pairing.away_team_id,
                })
                .collect(),
        })
        .collect();
    check_rounds(teams, &rounds).map_err(|error| match error {
        Unplayable::RepeatedMatchday(matchday) => format!("two rounds are on matchday {matchday}"),
        Unplayable::NotTakingPart(team) => format!("team {team} does not take part"),
        Unplayable::AgainstItself(team) => format!("team {team} plays against itself"),
        Unplayable::PlaysTwice { team, matchday } => {
            format!("team {team} has two matches on matchday {matchday}")
        }
    })
}

/// Where the rounds of a new competition come from.
enum Calendar {
    /// The matchdays of a calendar to draw.
    Drawn(Vec<i16>),
    Given(Vec<NewRound>),
}

impl Calendar {
    fn new(
        matchdays: Option<Vec<i16>>,
        rounds: Option<Vec<RoundBody>>,
    ) -> Result<Self, &'static str> {
        match (matchdays, rounds) {
            (Some(matchdays), None) if !matchdays.is_empty() => Ok(Self::Drawn(matchdays)),
            (None, Some(rounds)) if !rounds.is_empty() => Ok(Self::Given(
                rounds.into_iter().map(NewRound::from).collect(),
            )),
            (Some(_), Some(_)) | (None, None) => Err("send either matchdays or rounds"),
            _ => Err("a competition has at least one round"),
        }
    }

    fn of(self, mut team_ids: Vec<Uuid>) -> Result<Draw, String> {
        if !(MIN_TEAMS..=MAX_TEAMS).contains(&team_ids.len()) {
            return Err(format!(
                "a competition has {MIN_TEAMS} to {MAX_TEAMS} teams, not {}",
                team_ids.len()
            ));
        }
        let rounds = match self {
            Self::Given(rounds) => rounds,
            Self::Drawn(matchdays) => {
                team_ids.sort_by_cached_key(|_| random());
                let calendar = round_robin(&team_ids, matchdays.len());
                matchdays
                    .into_iter()
                    .zip(calendar)
                    .map(|(matchday, matches)| NewRound {
                        matchday,
                        matches: matches
                            .into_iter()
                            .map(|Match { home, away }| Pairing {
                                home_team_id: home,
                                away_team_id: away,
                            })
                            .collect(),
                    })
                    .collect()
            }
        };
        unplayable(&team_ids, &rounds)?;
        Ok(Draw { team_ids, rounds })
    }
}

fn random() -> u64 {
    getrandom::u64().expect("OS random source")
}

/// Creates a competition for a league season and draws its calendar, or takes the league's own.
/// Owner and admins. It plays on the lineups the teams submit anyway: every scoring run of a
/// matchday also writes the results of its matches. A league season has up to 10 competitions. A
/// name in use is refused, so a retry does not create a second one.
#[utoipa::path(
    post,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/competitions",
    operation_id = "create_league_competition",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid")
    ),
    request_body = NewLeagueCompetition,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 201, description = "Created", body = LeagueCompetitionView),
        (status = 400, description = "Invalid name or body", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is a plain member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league season, or the caller is not in the league", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "The name is in use, a matchday has started or been scored, or the league season has 10 competitions", body = Problem, content_type = "application/problem+json"),
        (status = 422, description = "These teams cannot play these rounds: a team repeats, meets itself, plays twice in a round or does not take part, a matchday repeats or does not exist, or there are too few or too many teams", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id)): Path<(String, String)>,
    request: Result<Json<NewLeagueCompetition>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let league_id = id(&league_id)?;
    let league_season_id = id(&league_season_id)?;
    let request = body(request)?;
    let name = bounded(&request.name, "name", MAX_NAME)?;
    let calendar = Calendar::new(request.matchdays, request.rounds).map_err(invalid)?;
    if let Some(team_ids) = &request.team_ids {
        let mut sorted = team_ids.clone();
        sorted.sort_unstable();
        if let Some([team_id, _]) = sorted.array_windows().find(|[one, other]| one == other) {
            return Err(invalid(&format!("team {team_id} is listed twice")));
        }
    }
    let format = serde_json::to_string(&request.format).expect("formats serialize");
    let created = state
        .db
        .create_competition(
            account_id,
            league_id,
            league_season_id,
            NewCompetition {
                name,
                format: &format,
                team_ids: request.team_ids.as_deref(),
            },
            |team_ids| calendar.of(team_ids),
        )
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?;
    let refuse = |detail: &str| Err(problem(StatusCode::CONFLICT, detail));
    match created {
        CreatedCompetition::Created(competition) => Ok(private(
            StatusCode::CREATED,
            LeagueCompetitionView::new(competition)?,
        )),
        CreatedCompetition::NameInUse => {
            refuse("the league season has a competition with this name")
        }
        CreatedCompetition::TooMany => refuse(&format!(
            "the league season has {MAX_COMPETITIONS} competitions, the most it can have"
        )),
        CreatedCompetition::NoSuchTeam(team_id) => {
            Err(invalid(&format!("the league season has no team {team_id}")))
        }
        CreatedCompetition::Unplayable(detail) => Err(invalid(&detail)),
        CreatedCompetition::Unavailable(reason) => Err(unavailable(reason)),
    }
}

/// The league season's competitions, by id. Revalidate them by `ETag`.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/competitions",
    operation_id = "list_league_competitions",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        PageQuery
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "Up to 50 competitions", body = LeagueCompetitionsPage),
        (status = 304, description = "The cached copy is current"),
        (status = 400, description = "Invalid `after`", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such league season, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id)): Path<(String, String)>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, READ)?;
    let after = page_after(query)?;
    let (league_season_id, _) = reader(&state, account_id, &league_id, &league_season_id).await?;
    let competitions = state
        .db
        .competitions(league_season_id, after, PAGE)
        .await
        .map_err(|error| database(&error))?;
    let view = LeagueCompetitionsPage {
        next: next(&competitions, |competition| competition.id),
        competitions: competitions
            .into_iter()
            .map(LeagueCompetitionView::new)
            .collect::<Result<_, _>>()?,
    };
    tagged(&headers, &view, NEWEST_CACHE_CONTROL)
}

/// A competition and the teams that take part. Revalidate it by `ETag`.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/competitions/{competition_id}",
    operation_id = "read_league_competition",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("competition_id" = String, Path, format = "uuid")
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "The competition", body = LeagueCompetitionView),
        (status = 304, description = "The cached copy is current"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such competition, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, competition_id)): Path<(String, String, String)>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, READ)?;
    let (league_season_id, _) = reader(&state, account_id, &league_id, &league_season_id).await?;
    let competition = state
        .db
        .competition(league_season_id, id(&competition_id)?)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)?;
    tagged(
        &headers,
        &LeagueCompetitionView::new(competition)?,
        NEWEST_CACHE_CONTROL,
    )
}

/// Deletes a competition with its calendar and its results. The scoring runs, the team scores and
/// the standings stay. The owner and admins can until a match has a result, and then only the
/// owner.
#[utoipa::path(
    delete,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/competitions/{competition_id}",
    operation_id = "delete_league_competition",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("competition_id" = String, Path, format = "uuid")
    ),
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 204, description = "Deleted"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, the caller is a plain member, or a match has a result and the caller is not the owner", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such competition, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, competition_id)): Path<(String, String, String)>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    state
        .db
        .delete_competition(
            account_id,
            id(&league_id)?,
            id(&league_season_id)?,
            id(&competition_id)?,
        )
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The competition's calendar with the results so far, by round. Revalidate it by `ETag`.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/competitions/{competition_id}/rounds",
    operation_id = "list_league_competition_rounds",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("competition_id" = String, Path, format = "uuid"),
        RoundsQuery
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "Up to 50 rounds", body = RoundsPage),
        (status = 304, description = "The cached copy is current"),
        (status = 400, description = "Invalid `after`", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such competition, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn rounds(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, competition_id)): Path<(String, String, String)>,
    query: Result<Query<RoundsQuery>, QueryRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, READ)?;
    let after = query
        .map(|Query(query)| query.after)
        .map_err(|rejection| problem(StatusCode::BAD_REQUEST, &rejection.body_text()))?;
    let (league_season_id, _) = reader(&state, account_id, &league_id, &league_season_id).await?;
    let CompetitionRounds { team_ids, rounds } = state
        .db
        .competition_rounds(league_season_id, id(&competition_id)?, after, PAGE)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)?;
    let view = RoundsPage {
        next: next(&rounds, |round| round.round),
        rounds: rounds
            .into_iter()
            .map(|round| RoundView::new(round, &team_ids))
            .collect(),
    };
    tagged(&headers, &view, NEWEST_CACHE_CONTROL)
}

/// Gives a round another matchday and other matches. Owner and admins, while neither the
/// matchday it has nor the one it gets has started or been scored. Send it whole: it replaces the
/// round there is.
#[utoipa::path(
    put,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/competitions/{competition_id}/rounds/{round}",
    operation_id = "replace_league_competition_round",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("competition_id" = String, Path, format = "uuid"),
        ("round" = i16, Path, minimum = 1)
    ),
    request_body = RoundBody,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 200, description = "The round as it is now", body = RoundView),
        (status = 400, description = "Invalid body", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is a plain member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such round, or the caller is not in the league", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "One of the two matchdays has started or been scored", body = Problem, content_type = "application/problem+json"),
        (status = 422, description = "The teams cannot play it: one meets itself, plays twice or does not take part, or the matchday has another round or does not exist", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn replace_round(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, competition_id, round)): Path<(
        String,
        String,
        String,
        String,
    )>,
    request: Result<Json<RoundBody>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let league_id = id(&league_id)?;
    let league_season_id = id(&league_season_id)?;
    let competition_id = id(&competition_id)?;
    let round = round.parse().map_err(|_| not_found())?;
    let new = body(request)?.into();
    match state
        .db
        .change_round(
            account_id,
            league_id,
            league_season_id,
            competition_id,
            round,
            new,
            |team_ids, round| unplayable(team_ids, std::slice::from_ref(round)),
        )
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?
    {
        ChangedRound::Changed { team_ids, round } => {
            Ok(private(StatusCode::OK, RoundView::new(round, &team_ids)))
        }
        ChangedRound::Unplayable(detail) => Err(invalid(&detail)),
        ChangedRound::MatchdayInUse(matchday) => {
            Err(invalid(&format!("another round is on matchday {matchday}")))
        }
        ChangedRound::Unavailable(reason) => Err(unavailable(reason)),
    }
}

/// The competition's table: every team, over the matches that have a result. Revalidate it by
/// `ETag`.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/competitions/{competition_id}/table",
    operation_id = "read_league_competition_table",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("competition_id" = String, Path, format = "uuid")
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "The table", body = TableView),
        (status = 304, description = "The cached copy is current"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such competition, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn standings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, competition_id)): Path<(String, String, String)>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, READ)?;
    let (league_season_id, _) = reader(&state, account_id, &league_id, &league_season_id).await?;
    let CompetitionResults {
        team_ids,
        rounds,
        rules,
    } = state
        .db
        .competition_results(league_season_id, id(&competition_id)?)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)?;
    let tie_breakers = crate::teams::rules(&rules)?.tie_breakers();
    let side = |team, side: ScoredSide| Side {
        team,
        total: side.total,
        goals: side.goals.into(),
        points: side.points.into(),
    };
    let matches: Vec<_> = rounds
        .iter()
        .flat_map(|round| &round.matches)
        .filter_map(|game| {
            let result = game.result?;
            Some([
                side(game.teams.home_team_id, result.home),
                side(game.teams.away_team_id, result.away),
            ])
        })
        .collect();
    let view = TableView {
        tie_breakers,
        teams: table(&team_ids, &matches, tie_breakers)
            .into_iter()
            .map(TableRowView::from)
            .collect(),
    };
    tagged(&headers, &view, NEWEST_CACHE_CONTROL)
}
