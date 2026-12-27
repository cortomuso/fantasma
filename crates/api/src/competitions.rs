use std::fmt::Display;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Json, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use fantasma_domain::{
    Cup, DecidedBy, Format, Groups, Match, Round, Stage, Standing, TieBreaker, Unplayable,
    check_rounds, cup, formula_one, round_robin, table,
};
use fantasma_store::{
    ChangedRound, Changing, CompetitionMatch, CompetitionResults, CompetitionRound,
    CompetitionRounds, CreatedCompetition, Draw, LeagueCompetition, MAX_COMPETITIONS,
    NewCompetition, NewRound, Pairing, RoundChange, Unavailable,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::cups::{group_tables, sides, winner};
use crate::leagues::{
    MAX_NAME, PAGE, PageQuery, READ, WRITE, body, bounded, database, id, next, not_found,
    page_after, private, problem, refused,
};
use crate::oidc::bearer_account;
use crate::results::{NEWEST_CACHE_CONTROL, reader};
use crate::{AppState, Problem, tagged};

pub(crate) const MIN_TEAMS: usize = 2;
/// So that a table is one page.
pub(crate) const MAX_TEAMS: usize = 50;

pub(crate) const NO_ROUNDS: &str = "a competition has at least one round";
pub(crate) const NOT_POINTS: &str =
    "a Formula 1 has 1 to 50 points, from 0 to 1000, never increasing";

type Reply = Result<Response, Response>;

/// A competition played on the lineups of a league season.
#[derive(Debug, Serialize, ToSchema)]
pub struct LeagueCompetitionView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    name: String,
    #[schema(value_type = Format)]
    format: serde_json::Value,
    /// The teams that take part, in draw order. A cup's best seed comes first.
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
            format: stored(&competition.format)?,
            team_ids: competition.team_ids,
            created_at: competition.created_at,
        })
    }
}

/// A stored format read back.
pub(crate) fn stored<T: DeserializeOwned>(format: &str) -> Result<T, Response> {
    serde_json::from_str(format).map_err(|error| {
        tracing::error!(%error, "a stored format does not parse");
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    })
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
            matches: round.matches.into_iter().map(Pairing::from).collect(),
        }
    }
}

impl From<PairingBody> for Pairing {
    fn from(pairing: PairingBody) -> Self {
        Self {
            home_team_id: pairing.home_team_id,
            away_team_id: Some(pairing.away_team_id),
        }
    }
}

/// What to give a round.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RoundChangeBody {
    /// It must not have started. The matchdays of a cup stay in order.
    #[schema(minimum = 1)]
    matchday: i16,
    /// Required for a championship, whose teams without a match rest. The other formats take none.
    matches: Option<Vec<PairingBody>>,
}

/// A competition to create. A championship takes either `matchdays` or `rounds`, the other formats
/// `matchdays`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewLeagueCompetition {
    /// 1 to 80 characters.
    name: String,
    format: Format,
    /// 2 to 50 teams of the league season, each once. All of them when absent. A cup needs them, in
    /// seed order, unless it asks for a `draw`.
    #[schema(value_type = Option<Vec<String>>, min_items = 2, max_items = 50)]
    team_ids: Option<Vec<Uuid>>,
    /// Draws the seeds of a cup at random. The other formats have none.
    #[serde(default)]
    draw: bool,
    /// The matchday of each round. For a championship the calendar is drawn at random, and the
    /// teams all meet each other as evenly as the rounds allow, home and away. For a cup they
    /// increase, one for each round of the largest group and then one for each leg of each
    /// knockout stage; a wrong number is refused with the right one.
    #[schema(min_items = 1)]
    matchdays: Option<Vec<i16>>,
    /// A championship's own calendar.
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
    /// Table points. Absent in a knockout, which has no table.
    #[serde(skip_serializing_if = "Option::is_none")]
    home_points: Option<i16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    away_points: Option<i16>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MatchView {
    /// The number of the tie in its knockout stage, the same in both legs. The winners of 1 and 2
    /// meet in 1 of the next stage, those of 3 and 4 in 2. Absent outside a knockout.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(minimum = 1)]
    slot: Option<i16>,
    #[schema(value_type = String, format = "uuid")]
    home_team_id: Uuid,
    /// Absent when the home team has a bye and goes through without a result.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    away_team_id: Option<Uuid>,
    /// Absent until the matchday is scored.
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<MatchResultView>,
    /// Who won the knockout tie. In its last leg, once every leg has a result.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    winner_team_id: Option<Uuid>,
    /// Comes with `winner_team_id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    decided_by: Option<DecidedBy>,
}

impl From<&CompetitionMatch> for MatchView {
    fn from(&CompetitionMatch { teams, result, .. }: &CompetitionMatch) -> Self {
        Self {
            slot: None,
            home_team_id: teams.home_team_id,
            away_team_id: teams.away_team_id,
            winner_team_id: None,
            decided_by: None,
            result: result.map(|result| MatchResultView {
                run_version: result.run_version,
                home_total: result.home.total,
                away_total: result.away.total,
                home_goals: result.home.goals,
                away_goals: result.away.goals,
                home_points: Some(result.home.points),
                away_points: Some(result.away.points),
            }),
        }
    }
}

impl MatchView {
    /// A match of a knockout. `legs` are the rounds of its tie when it is in the last.
    fn knockout(game: &CompetitionMatch, legs: Option<&[CompetitionRound]>) -> Self {
        let mut view = Self::from(game);
        view.slot = Some(game.slot);
        if let Some(result) = &mut view.result {
            result.home_points = None;
            result.away_points = None;
        }
        if let Some((team_id, Some(decided_by))) = legs.and_then(|legs| winner(legs, game.slot)) {
            view.winner_team_id = Some(team_id);
            view.decided_by = Some(decided_by);
        }
        view
    }
}

/// The part of a cup a round belongs to.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StageView {
    Group,
    Knockout {
        /// The places of the stage, those left empty by byes included: 2 is the final.
        #[schema(minimum = 2)]
        teams: usize,
        #[schema(minimum = 1, maximum = 2)]
        leg: usize,
    },
}

/// Where a matchday placed a team in a Formula 1.
#[derive(Debug, Serialize, ToSchema)]
pub struct PlacingView {
    /// Level teams share it.
    #[schema(minimum = 1)]
    rank: usize,
    #[schema(value_type = String, format = "uuid")]
    team_id: Uuid,
    points: u16,
    /// In hundredths. 0 without a lineup.
    total: i64,
}

/// Where the newest run of the round's matchday places `teams`. Empty before the first.
fn placed(
    points: &[u16],
    teams: &[Uuid],
    round: &CompetitionRound,
) -> Vec<formula_one::Placing<Uuid>> {
    let totals: Vec<_> = teams
        .iter()
        .filter_map(|team| Some((*team, round.run.as_ref()?.totals.get(team)?.total)))
        .collect();
    formula_one::placings(points, &totals)
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RoundView {
    #[schema(minimum = 1)]
    round: i16,
    #[schema(minimum = 1)]
    matchday: i16,
    /// Only for a cup.
    #[serde(skip_serializing_if = "Option::is_none")]
    stage: Option<StageView>,
    /// The teams of the competition without a match, in draw order. Only for a championship and
    /// the groups of a cup.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Vec<String>>)]
    resting_team_ids: Option<Vec<Uuid>>,
    /// Empty in a knockout stage until the one before says who plays it, and in a Formula 1.
    matches: Vec<MatchView>,
    /// Only for a Formula 1, by rank and then in draw order. Empty until the matchday is scored.
    #[serde(skip_serializing_if = "Option::is_none")]
    placings: Option<Vec<PlacingView>>,
}

/// The cup that `teams` teams play, when the format is one.
fn layout(format: &Format, teams: usize) -> Result<Option<Cup>, Response> {
    let &Format::Cup { legs, groups } = format else {
        return Ok(None);
    };
    Cup::new(legs, groups, teams).map(Some).map_err(|error| {
        tracing::error!(%error, "a stored cup cannot be played");
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    })
}

/// Shows rounds that follow each other. The last leg of a tie says who won when the first is
/// there too.
fn round_views(
    format: &Format,
    team_ids: &[Uuid],
    rounds: &[CompetitionRound],
) -> Result<Vec<RoundView>, Response> {
    let stages = layout(format, team_ids.len())?.map(|cup| cup.stages());
    Ok(rounds
        .iter()
        .enumerate()
        .map(|(nth, round)| {
            let number = usize::try_from(round.round).unwrap_or_default();
            let stage = stages
                .iter()
                .flatten()
                .find(|(_, rounds)| (rounds.start + 1..=rounds.end).contains(&number));
            let mut view = RoundView {
                round: round.round,
                matchday: round.matchday,
                stage: None,
                resting_team_ids: None,
                matches: Vec::new(),
                placings: None,
            };
            match (format, stage) {
                (Format::FormulaOne { points }, _) => {
                    let placings = placed(points, team_ids, round);
                    view.placings = Some(placings.into_iter().map(PlacingView::from).collect());
                }
                (_, Some((Stage::Knockout { teams }, legs))) => {
                    let leg = number - legs.start;
                    view.stage = Some(StageView::Knockout { teams: *teams, leg });
                    let tie = (number == legs.end)
                        .then(|| rounds.get((nth + 1).checked_sub(leg)?..=nth))
                        .flatten();
                    let matches = round.matches.iter();
                    view.matches = matches.map(|game| MatchView::knockout(game, tie)).collect();
                }
                (_, stage) => {
                    view.stage = stage.map(|_| StageView::Group);
                    view.matches = round.matches.iter().map(MatchView::from).collect();
                    let plays = |id: &Uuid| {
                        round.matches.iter().any(|CompetitionMatch { teams, .. }| {
                            teams.home_team_id == *id || teams.away_team_id == Some(*id)
                        })
                    };
                    let resting = team_ids.iter().copied().filter(|id| !plays(id));
                    view.resting_team_ids = Some(resting.collect());
                }
            }
            view
        })
        .collect())
}

impl From<formula_one::Placing<Uuid>> for PlacingView {
    fn from(placing: formula_one::Placing<Uuid>) -> Self {
        Self {
            rank: placing.rank,
            team_id: placing.team,
            points: placing.points,
            total: placing.total,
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

/// The tables of a cup's groups. The first teams of each go through to the knockout.
#[derive(Debug, Serialize, ToSchema)]
pub struct GroupTablesView {
    /// As in the table of a championship. The rules of the last group round with a result say so.
    tie_breakers: [TieBreaker; 4],
    groups: Vec<GroupTableView>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct GroupTableView {
    /// Every team of the group, by rank and then in seed order.
    teams: Vec<TableRowView>,
}

/// A team's place in a Formula 1, over the matchdays that were scored.
#[derive(Debug, Serialize, ToSchema)]
pub struct FormulaOneRowView {
    /// Teams level on points and total share it.
    #[schema(minimum = 1)]
    rank: usize,
    #[schema(value_type = String, format = "uuid")]
    team_id: Uuid,
    points: i64,
    /// In hundredths.
    total: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct FormulaOneTableView {
    /// Every team of the competition, by rank and then in draw order.
    teams: Vec<FormulaOneRowView>,
}

/// The table of a competition, as its format has it.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompetitionTableView {
    Championship(TableView),
    Cup(GroupTablesView),
    FormulaOne(FormulaOneTableView),
}

/// How many of a competition's rounds count for its table. `None` when it has none.
fn counted_rounds(competition: &LeagueCompetition) -> Option<i64> {
    match serde_json::from_str(&competition.format) {
        Ok(Format::Cup { legs, groups }) => {
            groups?;
            let cup = Cup::new(legs, groups, competition.team_ids.len()).ok()?;
            let stages = cup.stages();
            i64::try_from(stages.first()?.1.end).ok()
        }
        _ => Some(i64::MAX),
    }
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

/// Why `teams` cannot play the round or rounds.
fn unplayable<'a>(
    teams: &[Uuid],
    rounds: impl IntoIterator<Item = (i16, &'a [Pairing])>,
) -> Result<(), String> {
    let rounds: Vec<_> = rounds
        .into_iter()
        .map(|(matchday, matches)| Round {
            matchday,
            matches: matches
                .iter()
                .filter_map(|pairing| {
                    Some(Match {
                        home: pairing.home_team_id,
                        away: pairing.away_team_id?,
                    })
                })
                .collect(),
        })
        .collect();
    check_rounds(teams, &rounds).map_err(why_unplayable)
}

pub(crate) fn why_unplayable<T: Display>(reason: Unplayable<T>) -> String {
    match reason {
        Unplayable::RepeatedMatchday(matchday) => format!("two rounds are on matchday {matchday}"),
        Unplayable::NotTakingPart(team) => format!("team {team} does not take part"),
        Unplayable::AgainstItself(team) => format!("team {team} plays against itself"),
        Unplayable::PlaysTwice { team, matchday } => {
            format!("team {team} has two matches on matchday {matchday}")
        }
    }
}

/// A cup plays its rounds in order.
pub(crate) fn increasing(matchdays: &[i16]) -> Result<(), String> {
    match matchdays.array_windows().find(|[one, next]| one >= next) {
        Some([one, next]) => Err(format!(
            "a cup's matchdays increase, and {next} comes after {one}"
        )),
        None => Ok(()),
    }
}

/// Where the rounds of a new competition come from.
enum Calendar {
    /// The matchdays of a calendar to draw.
    Drawn(Vec<i16>),
    Given(Vec<NewRound>),
    Cup {
        legs: u8,
        groups: Option<Groups>,
        draw: bool,
        matchdays: Vec<i16>,
    },
    /// The matchdays, which have no matches.
    FormulaOne(Vec<i16>),
}

impl Calendar {
    fn new(request: NewLeagueCompetition) -> Result<Self, &'static str> {
        let NewLeagueCompetition {
            format,
            team_ids,
            draw,
            matchdays,
            rounds,
            ..
        } = request;
        if draw && !matches!(format, Format::Cup { .. }) {
            return Err("only a cup has seeds to draw");
        }
        let calendar = match (format, matchdays, rounds) {
            (Format::Championship {}, Some(matchdays), None) => Self::Drawn(matchdays),
            (Format::Championship {}, None, Some(rounds)) => {
                Self::Given(rounds.into_iter().map(NewRound::from).collect())
            }
            (Format::Championship {}, ..) => return Err("send either matchdays or rounds"),
            (_, None, _) | (_, _, Some(_)) => {
                return Err("only a championship takes rounds: send matchdays");
            }
            (Format::Cup { .. }, ..) if !draw && team_ids.is_none() => {
                return Err("send team_ids in seed order, or ask for a draw");
            }
            (Format::Cup { legs, groups }, Some(matchdays), None) => Self::Cup {
                legs,
                groups,
                draw,
                matchdays,
            },
            (Format::FormulaOne { points }, Some(matchdays), None) => {
                if !formula_one::are_points(&points) {
                    return Err(NOT_POINTS);
                }
                Self::FormulaOne(matchdays)
            }
        };
        let is_empty = match &calendar {
            Self::Given(rounds) => rounds.is_empty(),
            Self::Drawn(matchdays) | Self::FormulaOne(matchdays) | Self::Cup { matchdays, .. } => {
                matchdays.is_empty()
            }
        };
        if is_empty {
            return Err(NO_ROUNDS);
        }
        Ok(calendar)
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
                shuffle(&mut team_ids);
                let calendar = round_robin(&team_ids, matchdays.len());
                on(matchdays, calendar.into_iter().map(paired))
            }
            Self::Cup {
                legs,
                groups,
                draw,
                matchdays,
            } => {
                if draw {
                    shuffle(&mut team_ids);
                }
                let cup =
                    Cup::new(legs, groups, team_ids.len()).map_err(|error| error.to_string())?;
                let rounds = cup.rounds();
                if matchdays.len() != rounds {
                    return Err(format!(
                        "this cup has {rounds} rounds, so it takes {rounds} matchdays, not {}",
                        matchdays.len()
                    ));
                }
                increasing(&matchdays)?;
                if groups.is_some() {
                    on(
                        matchdays,
                        cup.group_rounds(&team_ids).into_iter().map(paired),
                    )
                } else {
                    let legs = cup.legs(&cup::first_ties(&team_ids));
                    let pairing = |(home_team_id, away_team_id)| Pairing {
                        home_team_id,
                        away_team_id,
                    };
                    let legs = legs.into_iter();
                    on(
                        matchdays,
                        legs.map(|leg| leg.into_iter().map(pairing).collect()),
                    )
                }
            }
            Self::FormulaOne(matchdays) => on(matchdays, []),
        };
        unplayable(
            &team_ids,
            rounds
                .iter()
                .map(|round| (round.matchday, &round.matches[..])),
        )?;
        Ok(Draw { team_ids, rounds })
    }
}

/// Gives each matchday its matches, and none once they run out.
fn on(matchdays: Vec<i16>, matches: impl IntoIterator<Item = Vec<Pairing>>) -> Vec<NewRound> {
    let matches = matches.into_iter().chain(std::iter::repeat_with(Vec::new));
    matchdays
        .into_iter()
        .zip(matches)
        .map(|(matchday, matches)| NewRound { matchday, matches })
        .collect()
}

fn paired(matches: Vec<Match<Uuid>>) -> Vec<Pairing> {
    matches
        .into_iter()
        .map(|Match { home, away }| Pairing {
            home_team_id: home,
            away_team_id: Some(away),
        })
        .collect()
}

fn shuffle(team_ids: &mut [Uuid]) {
    team_ids.sort_by_cached_key(|_| random());
}

fn random() -> u64 {
    getrandom::u64().expect("OS random source")
}

/// Creates a competition for a league season and draws its calendar, or takes the league's own.
/// Owner and admins. It plays on the lineups the teams submit anyway: every scoring run of a
/// matchday also writes the results of its matches, and moves the winners of a cup forward. A
/// league season has up to 10 competitions. A name in use is refused, so a retry does not create a
/// second one.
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
        (status = 422, description = "These teams cannot play these rounds: a team repeats, meets itself, plays twice in a round or does not take part, a matchday repeats, does not exist or is out of order in a cup, a cup has another number of rounds, or there are too few or too many teams", body = Problem, content_type = "application/problem+json")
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
    if let Some(team_ids) = &request.team_ids {
        let mut sorted = team_ids.clone();
        sorted.sort_unstable();
        if let Some([team_id, _]) = sorted.array_windows().find(|[one, other]| one == other) {
            return Err(invalid(&format!("team {team_id} is listed twice")));
        }
    }
    let format = serde_json::to_string(&request.format).expect("formats serialize");
    let name = name.to_owned();
    let team_ids = request.team_ids.clone();
    let calendar = Calendar::new(request).map_err(invalid)?;
    let created = state
        .db
        .create_competition(
            account_id,
            league_id,
            league_season_id,
            NewCompetition {
                name: &name,
                format: &format,
                team_ids: team_ids.as_deref(),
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
    // From one round earlier, so that the last leg of a tie finds the first.
    let earlier = after.map(|after| after.saturating_sub(1));
    let limit = PAGE + i64::from(after.is_some());
    let CompetitionRounds {
        format,
        team_ids,
        rounds,
    } = state
        .db
        .competition_rounds(league_season_id, id(&competition_id)?, earlier, limit)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)?;
    let mut rounds = round_views(&stored(&format)?, &team_ids, &rounds)?;
    rounds.retain(|round| after.is_none_or(|after| round.round > after));
    rounds.truncate(usize::try_from(PAGE).unwrap_or(usize::MAX));
    let view = RoundsPage {
        next: next(&rounds, |round| round.round),
        rounds,
    };
    tagged(&headers, &view, NEWEST_CACHE_CONTROL)
}

/// Gives a round another matchday, and in a championship other matches. Owner and admins, while
/// neither the matchday it has nor the one it gets has started or been scored. Send it whole: it
/// replaces the round there is.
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
    request_body = RoundChangeBody,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 200, description = "The round as it is now", body = RoundView),
        (status = 400, description = "Invalid body", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is a plain member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such round, or the caller is not in the league", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "One of the two matchdays has started or been scored", body = Problem, content_type = "application/problem+json"),
        (status = 422, description = "The teams cannot play it: one meets itself, plays twice or does not take part, or the matchday has another round, does not exist or is out of order in a cup, whose matches cannot be changed", body = Problem, content_type = "application/problem+json")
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
    request: Result<Json<RoundChangeBody>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let league_id = id(&league_id)?;
    let league_season_id = id(&league_season_id)?;
    let competition_id = id(&competition_id)?;
    let round = round.parse().map_err(|_| not_found())?;
    let RoundChangeBody { matchday, matches } = body(request)?;
    let matches = matches.map(|matches| matches.into_iter().map(Pairing::from).collect());
    let new = RoundChange { matchday, matches };
    match state
        .db
        .change_round(
            account_id,
            league_id,
            league_season_id,
            competition_id,
            round,
            new,
            allowed,
        )
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?
    {
        ChangedRound::Changed {
            format,
            team_ids,
            round,
        } => {
            let mut views = round_views(&stored(&format)?, &team_ids, &[round])?;
            Ok(private(StatusCode::OK, views.pop()))
        }
        ChangedRound::Unplayable(response) => Err(response),
        ChangedRound::MatchdayInUse(matchday) => {
            Err(invalid(&format!("another round is on matchday {matchday}")))
        }
        ChangedRound::Unavailable(reason) => Err(unavailable(reason)),
    }
}

/// Whether the competition can have the round.
fn allowed(competition: &Changing, new: &RoundChange) -> Result<(), Response> {
    let unplayable = match (stored(&competition.format)?, &new.matches) {
        (Format::Championship {}, Some(matches)) => {
            unplayable(&competition.team_ids, [(new.matchday, &matches[..])])
        }
        (Format::Championship {}, None) => Err("send the matches of the round".to_owned()),
        (_, Some(_)) => Err("only a championship's matches can be changed".to_owned()),
        (Format::Cup { .. }, None) => increasing(&competition.matchdays),
        (Format::FormulaOne { .. }, None) => Ok(()),
    };
    unplayable.map_err(|detail| invalid(&detail))
}

/// The competition's table: every team, over the matches that have a result, or over the matchdays
/// of a Formula 1 that were scored. A cup has one for each group. Revalidate it by `ETag`.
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
        (status = 200, description = "The table", body = CompetitionTableView),
        (status = 304, description = "The cached copy is current"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such competition, a cup without groups, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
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
        format,
        team_ids,
        rounds,
        rules,
    } = state
        .db
        .competition_results(league_season_id, id(&competition_id)?, counted_rounds)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)?;
    let tie_breakers = crate::teams::rules(&rules)?.tie_breakers();
    let rows = |table: Vec<Standing<Uuid>>| table.into_iter().map(TableRowView::from).collect();
    let format: Format = stored(&format)?;
    let view = match (&format, layout(&format, team_ids.len())?) {
        (Format::FormulaOne { points }, _) => {
            let matchdays: Vec<_> = rounds
                .iter()
                .map(|round| placed(points, &team_ids, round))
                .collect();
            CompetitionTableView::FormulaOne(FormulaOneTableView {
                teams: formula_one::table(&team_ids, &matchdays)
                    .into_iter()
                    .map(|row| FormulaOneRowView {
                        rank: row.rank,
                        team_id: row.team,
                        points: row.points,
                        total: row.total,
                    })
                    .collect(),
            })
        }
        (_, Some(cup)) => CompetitionTableView::Cup(GroupTablesView {
            tie_breakers,
            groups: group_tables(&cup, &team_ids, &rounds, tie_breakers)
                .into_iter()
                .map(|table| GroupTableView { teams: rows(table) })
                .collect(),
        }),
        (_, None) => {
            let matches = rounds.iter().flat_map(|round| &round.matches);
            let matches: Vec<_> = matches.filter_map(sides).collect();
            CompetitionTableView::Championship(TableView {
                tie_breakers,
                teams: rows(table(&team_ids, &matches, tie_breakers)),
            })
        }
    };
    tagged(&headers, &view, NEWEST_CACHE_CONTROL)
}
