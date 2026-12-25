use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Json, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use fantasma_domain::{Entry, Held, MIN_PRICE, Refused, Role, RoleCounts, Rules, admit};
use fantasma_store::{
    Bought, CreatedTeam, Position as StoredPosition, Purchase, Released, RosterEntry, Team,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::leagues::{
    PAGE, PageQuery, READ, WRITE, body, bounded, database, id, next, not_found, page_after,
    private, problem, refused,
};
use crate::oidc::bearer_account;
use crate::registry::Position;
use crate::rules::league_season;
use crate::{AppState, Problem};

const MAX_NAME: usize = 40;

type Reply = Result<Response, Response>;

#[derive(Debug, Serialize, ToSchema)]
pub struct TeamView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    /// The member who plays it.
    #[schema(value_type = String, format = "uuid")]
    member_id: Uuid,
    name: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
}

impl From<Team> for TeamView {
    fn from(team: Team) -> Self {
        Self {
            id: team.id,
            member_id: team.member_id,
            name: team.name,
            created_at: team.created_at,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TeamsPage {
    teams: Vec<TeamView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    next: Option<Uuid>,
}

/// A player a team holds.
#[derive(Debug, Serialize, ToSchema)]
pub struct RosterEntryView {
    #[schema(value_type = String, format = "uuid")]
    player_id: Uuid,
    /// The player's registry role for the season when they joined.
    role: Position,
    #[schema(minimum = 1)]
    price: i32,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    acquired_at: OffsetDateTime,
}

impl From<RosterEntry> for RosterEntryView {
    fn from(entry: RosterEntry) -> Self {
        Self {
            player_id: entry.player_id,
            role: entry.role.into(),
            price: entry.price,
            acquired_at: entry.acquired_at,
        }
    }
}

/// A team with the players it holds, measured against the league season's newest rules.
#[derive(Debug, Serialize, ToSchema)]
pub struct TeamRosterView {
    #[serde(flatten)]
    team: TeamView,
    /// In the order they joined.
    roster: Vec<RosterEntryView>,
    /// The rules version the figures below follow: the league season's newest.
    rules_version: i32,
    /// Credits left: the budget less the price of every player the team has had, plus the refunds
    /// of those it released. Negative when a newer version's budget is below that.
    credits: i64,
    /// Players held of each role.
    roles: RoleCounts,
    /// Whether the roster is full with every role within its quota.
    complete: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct NewTeam {
    /// 1 to 40 characters.
    name: String,
    /// The member who plays it, the caller when absent. Only the owner and admins name someone
    /// else.
    #[schema(value_type = Option<String>, format = "uuid")]
    member_id: Option<Uuid>,
}

/// A player won at the auction.
#[derive(Debug, Deserialize, ToSchema)]
pub struct NewPurchase {
    #[schema(value_type = String, format = "uuid")]
    player_id: Uuid,
    /// Credits paid.
    #[schema(minimum = 1)]
    price: i32,
}

fn role(position: StoredPosition) -> Role {
    match position {
        StoredPosition::Goalkeeper => Role::Goalkeeper,
        StoredPosition::Defender => Role::Defender,
        StoredPosition::Midfielder => Role::Midfielder,
        StoredPosition::Forward => Role::Forward,
    }
}

/// Where the team stands, from every entry it has had.
fn held(entries: &[RosterEntry]) -> Held {
    entries
        .iter()
        .map(|entry| Entry {
            role: role(entry.role),
            price: entry.price.unsigned_abs(),
            refund: entry.refund.map(i32::unsigned_abs),
        })
        .collect()
}

fn unreadable_rules() -> Response {
    problem(
        StatusCode::INTERNAL_SERVER_ERROR,
        "the league season's rules are unreadable",
    )
}

fn rules(document: &str) -> Result<Rules, Response> {
    serde_json::from_str(document).map_err(|error| {
        tracing::error!(%error, "stored rules do not parse");
        unreadable_rules()
    })
}

/// A purchase the roster rules turn down, as a response naming the rule.
fn rejected(refused: Refused, role: Role) -> Response {
    match refused {
        Refused::BelowMinimum => problem(
            StatusCode::BAD_REQUEST,
            &format!("a player costs at least {MIN_PRICE} credit"),
        ),
        Refused::RosterFull => problem(StatusCode::CONFLICT, "the roster is full"),
        Refused::RoleFull => problem(
            StatusCode::CONFLICT,
            &format!(
                "the roster holds as many {}s as the rules allow",
                role.name()
            ),
        ),
        Refused::Unaffordable => problem(
            StatusCode::CONFLICT,
            &format!(
                "the team cannot pay that and keep {MIN_PRICE} credit for each place still empty"
            ),
        ),
    }
}

/// Creates a team for the league season. Members create their own; the owner and admins create
/// one for any member. Each member has at most one team per league season.
#[utoipa::path(
    post,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/teams",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid")
    ),
    request_body = NewTeam,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 201, description = "Created", body = TeamView),
        (status = 400, description = "Invalid name", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or a plain member named someone else", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league, league season or member, or the caller is not in the league", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "The member already has a team for the league season", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id)): Path<(String, String)>,
    request: Result<Json<NewTeam>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let league_id = id(&league_id)?;
    let league_season_id = id(&league_season_id)?;
    let request = body(request)?;
    let name = bounded(&request.name, "name", MAX_NAME)?;
    match state
        .db
        .create_team(
            account_id,
            league_id,
            league_season_id,
            request.member_id,
            name,
        )
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?
    {
        CreatedTeam::Created(team) => Ok(private(StatusCode::CREATED, TeamView::from(team))),
        CreatedTeam::AlreadyHasTeam => Err(problem(
            StatusCode::CONFLICT,
            "the member already has a team for this league season",
        )),
    }
}

/// The league season's teams, ordered by id.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/teams",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        PageQuery
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "A page of teams", body = TeamsPage),
        (status = 400, description = "`after` is not a team id", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such league or league season, or the caller is not in it", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id)): Path<(String, String)>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Reply {
    let after = page_after(query)?;
    let account_id = bearer_account(&state, &headers, READ)?;
    let season = league_season(&state, account_id, &league_id, &league_season_id).await?;
    let teams = state
        .db
        .teams(season.id, after, PAGE)
        .await
        .map_err(|error| database(&error))?;
    let next = next(&teams, |team| team.id);
    Ok(private(
        StatusCode::OK,
        TeamsPage {
            teams: teams.into_iter().map(TeamView::from).collect(),
            next,
        },
    ))
}

/// A team with its roster, its credits left, its players of each role and whether the roster is
/// complete, all under the league season's newest rules.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/teams/{team_id}",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("team_id" = String, Path, format = "uuid")
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "The team", body = TeamRosterView),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such team, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, team_id)): Path<(String, String, String)>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, READ)?;
    let season = league_season(&state, account_id, &league_id, &league_season_id).await?;
    let team = state
        .db
        .team(season.id, id(&team_id)?)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)?;
    let entries = state
        .db
        .roster_entries(team.id)
        .await
        .map_err(|error| database(&error))?;
    let version = state
        .db
        .newest_rules(season.id)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(unreadable_rules)?;
    let rules = rules(&version.document)?;
    let held = held(&entries);
    Ok(private(
        StatusCode::OK,
        TeamRosterView {
            team: team.into(),
            roster: entries
                .into_iter()
                .filter(|entry| entry.refund.is_none())
                .map(RosterEntryView::from)
                .collect(),
            rules_version: version.version,
            credits: held.credits(&rules.roster),
            roles: held.roles,
            complete: held.complete(&rules.roster),
        },
    ))
}

/// Records a player won at the auction on the team. Owner and admins. The player must be in the
/// registry season's squads and held by no team of the league season, and the team must afford
/// them within its roster's size and role quotas, under the league season's newest rules.
#[utoipa::path(
    post,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/teams/{team_id}/players",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("team_id" = String, Path, format = "uuid")
    ),
    request_body = NewPurchase,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 201, description = "Bought", body = RosterEntryView),
        (status = 400, description = "The price is below the minimum or not an integer, or the player is not in the season's squads", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is a plain member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league, league season or team, or the caller is not in the league", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "The roster or the player's role is full, the team cannot afford the price, or a team holds the player", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn buy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, team_id)): Path<(String, String, String)>,
    request: Result<Json<NewPurchase>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let league_id = id(&league_id)?;
    let league_season_id = id(&league_season_id)?;
    let team_id = id(&team_id)?;
    let NewPurchase { player_id, price } = body(request)?;
    match state
        .db
        .buy_player(
            account_id,
            league_id,
            league_season_id,
            team_id,
            Purchase { player_id, price },
            |document, position, entries| {
                let rules = rules(document)?;
                let role = role(position);
                u32::try_from(price)
                    .map_err(|_| Refused::BelowMinimum)
                    .and_then(|price| admit(&rules.roster, &held(entries), role, price))
                    .map_err(|refused| rejected(refused, role))
            },
        )
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?
    {
        Bought::Bought(entry) => Ok(private(StatusCode::CREATED, RosterEntryView::from(entry))),
        Bought::Refused(response) => Err(response),
        Bought::NotInSquads => Err(problem(
            StatusCode::BAD_REQUEST,
            "the player is not in the season's squads",
        )),
        Bought::Taken => Err(problem(
            StatusCode::CONFLICT,
            "a team of the league season already holds the player",
        )),
    }
}

/// Releases a player from the team back to the pool. Owner and admins. The team gets back the
/// share of the price that the league season's newest rules set.
#[utoipa::path(
    delete,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/teams/{team_id}/players/{player_id}",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("team_id" = String, Path, format = "uuid"),
        ("player_id" = String, Path, format = "uuid")
    ),
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 204, description = "Released"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is a plain member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league, league season or team, the team does not hold the player, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn release(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, team_id, player_id)): Path<(String, String, String, String)>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    match state
        .db
        .release_player(
            account_id,
            id(&league_id)?,
            id(&league_season_id)?,
            id(&team_id)?,
            id(&player_id)?,
            |document, price| {
                let refund = rules(document)?.refund(price.unsigned_abs());
                Ok(i32::try_from(refund).unwrap_or(price))
            },
        )
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?
    {
        Released::Released(_) => Ok(StatusCode::NO_CONTENT.into_response()),
        Released::Refused(response) => Err(response),
        Released::NotHeld => Err(problem(
            StatusCode::NOT_FOUND,
            "the team does not hold the player",
        )),
    }
}
