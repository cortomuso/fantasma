use std::time::Duration;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Json, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use fantasma_auth::Token;
use fantasma_store::{
    AddedSeason, Invite, Joined, LeagueMember, LeagueSeason, MyLeague, Refusal, Role as StoredRole,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::auth::{NO_STORE, unavailable};
use crate::oidc::bearer_account;
use crate::results::NEWEST_CACHE_CONTROL;
use crate::{AppState, Problem, tagged};

pub(crate) const PAGE: i64 = 50;
pub(crate) const READ: &str = "leagues:read";
pub(crate) const WRITE: &str = "leagues:write";
pub(crate) const MAX_NAME: usize = 80;
pub(crate) const MAX_DISPLAY_NAME: usize = 40;
const DEFAULT_INVITE_HOURS: u16 = 24 * 7;
const MAX_INVITE_HOURS: u16 = 24 * 30;

type Reply = Result<Response, Response>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Owner,
    Admin,
    Member,
}

impl From<StoredRole> for Role {
    fn from(role: StoredRole) -> Self {
        match role {
            StoredRole::Owner => Self::Owner,
            StoredRole::Admin => Self::Admin,
            StoredRole::Member => Self::Member,
        }
    }
}

/// A league as the caller sees it, with their own place in it.
#[derive(Debug, Serialize, ToSchema)]
pub struct LeagueView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    name: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
    /// The caller's membership.
    #[schema(value_type = String, format = "uuid")]
    member_id: Uuid,
    role: Role,
    /// Goes up by one with every change in the league, 0 before the first. A client that has read
    /// the changes up to this number has nothing new to read.
    last_change: i64,
    /// When the league came in as a file from another server; absent for one that started here.
    #[serde(
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = DateTime)]
    imported_at: Option<OffsetDateTime>,
}

impl From<MyLeague> for LeagueView {
    fn from(league: MyLeague) -> Self {
        Self {
            id: league.id,
            name: league.name,
            created_at: league.created_at,
            member_id: league.member_id,
            role: league.role.into(),
            last_change: league.last_change,
            imported_at: league.imported_at,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MemberView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    display_name: String,
    role: Role,
    /// False for a member who came with an imported league and whose seat nobody has taken yet.
    /// `POST /v1/leagues/{league_id}/members/{member_id}/invites` gives a code for it.
    has_account: bool,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    joined_at: OffsetDateTime,
}

impl From<LeagueMember> for MemberView {
    fn from(member: LeagueMember) -> Self {
        Self {
            id: member.id,
            display_name: member.display_name,
            role: member.role.into(),
            has_account: member.account_id.is_some(),
            joined_at: member.joined_at,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct InviteView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    /// The member whose seat it gives; absent for an invite that adds a new member.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    member_id: Option<Uuid>,
    /// The member who created it.
    #[schema(value_type = String, format = "uuid")]
    created_by: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    expires_at: OffsetDateTime,
    /// Absent when any number of accounts may join with it.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_uses: Option<i32>,
    uses: i32,
}

impl From<Invite> for InviteView {
    fn from(invite: Invite) -> Self {
        Self {
            id: invite.id,
            member_id: invite.member_id,
            created_by: invite.created_by,
            created_at: invite.created_at,
            expires_at: invite.expires_at,
            max_uses: invite.max_uses,
            uses: invite.uses,
        }
    }
}

/// A new invite. Its `code` appears only here: share it, Fantasma keeps only its hash.
#[derive(Debug, Serialize, ToSchema)]
pub struct CreatedInvite {
    code: String,
    #[serde(flatten)]
    invite: InviteView,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LeagueSeasonView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    /// The registry season, as served at `/v1/seasons`.
    #[schema(value_type = String, format = "uuid")]
    season_id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
}

impl From<LeagueSeason> for LeagueSeasonView {
    fn from(season: LeagueSeason) -> Self {
        Self {
            id: season.id,
            season_id: season.season_id,
            created_at: season.created_at,
        }
    }
}

/// One page of a collection; pass `next` as `after` for the following one, absent on the last.
#[derive(Debug, Serialize, ToSchema)]
pub struct LeaguesPage {
    leagues: Vec<LeagueView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    next: Option<Uuid>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MembersPage {
    members: Vec<MemberView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    next: Option<Uuid>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct InvitesPage {
    invites: Vec<InviteView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    next: Option<Uuid>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SeasonsPage {
    seasons: Vec<LeagueSeasonView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    next: Option<Uuid>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PageQuery {
    /// The `next` value from the previous page.
    #[param(value_type = Option<String>, format = "uuid")]
    after: Option<Uuid>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct NewLeague {
    /// 1 to 80 characters.
    name: String,
    /// What the other members see the creator as; 1 to 40 characters.
    display_name: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct LeagueChange {
    name: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct RoleChange {
    /// `admin` or `member`; ownership moves through `POST /v1/leagues/{league_id}/owner`.
    role: Role,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct NewOwner {
    #[schema(value_type = String, format = "uuid")]
    member_id: Uuid,
}

#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct NewInvite {
    /// 1 to 720; 168 (a week) when absent.
    #[schema(minimum = 1, maximum = 720)]
    expires_in_hours: Option<u16>,
    /// Absent for no limit.
    #[schema(minimum = 1)]
    max_uses: Option<i32>,
}

#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct NewSeatInvite {
    /// 1 to 720; 168 (a week) when absent.
    #[schema(minimum = 1, maximum = 720)]
    expires_in_hours: Option<u16>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct Acceptance {
    code: String,
    /// What the league calls a new member, 1 to 40 characters. A code for the seat of a member
    /// leaves them the name they have.
    display_name: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct NewLeagueSeason {
    #[schema(value_type = String, format = "uuid")]
    season_id: Uuid,
}

pub(crate) fn problem(status: StatusCode, detail: &str) -> Response {
    Problem::new(status).with_detail(detail).into_response()
}

pub(crate) fn not_found() -> Response {
    Problem::new(StatusCode::NOT_FOUND).into_response()
}

pub(crate) fn database(error: &fantasma_store::Error) -> Response {
    unavailable(error).into_response()
}

pub(crate) fn private(status: StatusCode, body: impl Serialize) -> Response {
    (status, [(header::CACHE_CONTROL, NO_STORE)], Json(body)).into_response()
}

pub(crate) fn body<T>(request: Result<Json<T>, JsonRejection>) -> Result<T, Response> {
    request
        .map(|Json(body)| body)
        .map_err(|rejection| problem(StatusCode::BAD_REQUEST, &rejection.body_text()))
}

pub(crate) fn page_after(
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Option<Uuid>, Response> {
    query
        .map(|Query(query)| query.after)
        .map_err(|rejection| problem(StatusCode::BAD_REQUEST, &rejection.body_text()))
}

/// The key after which the next page starts, when this page is full.
pub(crate) fn next<T, K>(items: &[T], key: impl Fn(&T) -> K) -> Option<K> {
    (items.len() == usize::try_from(PAGE).unwrap_or(usize::MAX))
        .then(|| items.last().map(key))
        .flatten()
}

/// `text` trimmed, when it has 1 to `max` characters and none is NUL, which Postgres text cannot
/// hold.
pub(crate) fn bounded<'a>(text: &'a str, field: &str, max: usize) -> Result<&'a str, Response> {
    trimmed(text, max)
        .map_err(|error| problem(StatusCode::BAD_REQUEST, &format!("{field} {error}")))
}

/// As `bounded`, with what is wrong as the end of a sentence about the text.
pub(crate) fn trimmed(text: &str, max: usize) -> Result<&str, String> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > max {
        return Err(format!("must have 1 to {max} characters"));
    }
    if text.contains('\0') {
        return Err("must not contain NUL characters".to_owned());
    }
    Ok(text)
}

/// An id from the path; one that does not parse names nothing.
pub(crate) fn id(raw: &str) -> Result<Uuid, Response> {
    Uuid::parse_str(raw).map_err(|_| not_found())
}

/// The caller's membership of the league. Outsiders get 404, so league ids reveal nothing.
pub(crate) async fn membership(
    state: &AppState,
    account_id: Uuid,
    league_id: &str,
) -> Result<MyLeague, Response> {
    state
        .db
        .my_league(account_id, id(league_id)?)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)
}

/// A refused write as a response. Outsiders get 404 like a missing target, so league ids reveal
/// nothing; `owner` explains a write that would change the owner.
pub(crate) fn refused(refusal: Refusal, owner: &str) -> Response {
    match refusal {
        Refusal::NotMember | Refusal::NotFound => not_found(),
        Refusal::NotAllowed => problem(
            StatusCode::FORBIDDEN,
            "the caller's role in the league does not allow this",
        ),
        Refusal::Owner => problem(StatusCode::CONFLICT, owner),
        Refusal::Seated => problem(
            StatusCode::CONFLICT,
            "this member has an account, so their seat is taken",
        ),
        Refusal::Frozen(team_id) => problem(
            StatusCode::CONFLICT,
            &format!("the member who plays team {team_id} has left the league"),
        ),
    }
}

/// Creates a league; the caller becomes its owner.
#[utoipa::path(
    post,
    path = "/v1/leagues",
    operation_id = "create_league",
    tag = "leagues",
    request_body = NewLeague,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 201, description = "Created", body = LeagueView),
        (status = 400, description = "Invalid name", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`")
    )
)]
pub async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Result<Json<NewLeague>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let request = body(request)?;
    let name = bounded(&request.name, "name", MAX_NAME)?;
    let display_name = bounded(&request.display_name, "display_name", MAX_DISPLAY_NAME)?;
    let league = state
        .db
        .create_league(account_id, name, display_name)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(|| problem(StatusCode::UNAUTHORIZED, "the account no longer exists"))?;
    Ok(private(StatusCode::CREATED, LeagueView::from(league)))
}

/// The caller's leagues, ordered by id.
///
/// Each has the number of its newest change, so this one request says which leagues changed:
/// revalidate it by `ETag`, then read `/v1/leagues/{league_id}/changes` where `last_change` is
/// above the number you have read to.
#[utoipa::path(
    get,
    path = "/v1/leagues",
    operation_id = "list_leagues",
    tag = "leagues",
    params(PageQuery),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "A page of leagues", body = LeaguesPage),
        (status = 304, description = "The cached copy is current"),
        (status = 400, description = "`after` is not a league id", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`")
    )
)]
pub async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Reply {
    let after = page_after(query)?;
    let account_id = bearer_account(&state, &headers, READ)?;
    let leagues = state
        .db
        .my_leagues(account_id, after, PAGE)
        .await
        .map_err(|error| database(&error))?;
    let next = next(&leagues, |league| league.id);
    let page = LeaguesPage {
        leagues: leagues.into_iter().map(LeagueView::from).collect(),
        next,
    };
    tagged(&headers, &page, NEWEST_CACHE_CONTROL)
}

/// A league the caller is in, with their role and their member id.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}",
    operation_id = "read_league",
    tag = "leagues",
    params(("league_id" = String, Path, format = "uuid")),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "The league", body = LeagueView),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such league, or the caller is not in it", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(league_id): Path<String>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, READ)?;
    let league = membership(&state, account_id, &league_id).await?;
    Ok(private(StatusCode::OK, LeagueView::from(league)))
}

/// Renames the league. Owner and admins.
#[utoipa::path(
    patch,
    path = "/v1/leagues/{league_id}",
    operation_id = "update_league",
    tag = "leagues",
    params(("league_id" = String, Path, format = "uuid")),
    request_body = LeagueChange,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 200, description = "Renamed", body = LeagueView),
        (status = 400, description = "Invalid name", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is a plain member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league, or the caller is not in it", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(league_id): Path<String>,
    request: Result<Json<LeagueChange>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let league_id = id(&league_id)?;
    let request = body(request)?;
    let name = bounded(&request.name, "name", MAX_NAME)?;
    let league = state
        .db
        .rename_league(account_id, league_id, name)
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?;
    Ok(private(StatusCode::OK, LeagueView::from(league)))
}

/// Deletes the league with everything in it. Owner only.
#[utoipa::path(
    delete,
    path = "/v1/leagues/{league_id}",
    operation_id = "delete_league",
    tag = "leagues",
    params(("league_id" = String, Path, format = "uuid")),
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 204, description = "Deleted"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is not the owner", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league, or the caller is not in it", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(league_id): Path<String>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    state
        .db
        .delete_league(account_id, id(&league_id)?)
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The league's current members, ordered by id.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/members",
    operation_id = "list_members",
    tag = "leagues",
    params(("league_id" = String, Path, format = "uuid"), PageQuery),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "A page of members", body = MembersPage),
        (status = 400, description = "`after` is not a member id", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such league, or the caller is not in it", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn members(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(league_id): Path<String>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Reply {
    let after = page_after(query)?;
    let account_id = bearer_account(&state, &headers, READ)?;
    let league = membership(&state, account_id, &league_id).await?;
    let members = state
        .db
        .members(league.id, after, PAGE)
        .await
        .map_err(|error| database(&error))?;
    let next = next(&members, |member| member.id);
    Ok(private(
        StatusCode::OK,
        MembersPage {
            members: members.into_iter().map(MemberView::from).collect(),
            next,
        },
    ))
}

/// Makes a member an admin or a plain member. Owner only.
#[utoipa::path(
    patch,
    path = "/v1/leagues/{league_id}/members/{member_id}",
    operation_id = "change_member_role",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("member_id" = String, Path, format = "uuid")
    ),
    request_body = RoleChange,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 200, description = "The member with their new role", body = MemberView),
        (status = 400, description = "The role is `owner`", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is not the owner", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league or member", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "The member is the owner", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn change_role(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, member_id)): Path<(String, String)>,
    request: Result<Json<RoleChange>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let league_id = id(&league_id)?;
    let member_id = id(&member_id)?;
    let role = match body(request)?.role {
        Role::Owner => {
            return Err(problem(
                StatusCode::BAD_REQUEST,
                "ownership moves through POST /v1/leagues/{league_id}/owner",
            ));
        }
        Role::Admin => StoredRole::Admin,
        Role::Member => StoredRole::Member,
    };
    let member = state
        .db
        .set_role(account_id, league_id, member_id, role)
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| {
            refused(
                refusal,
                "the owner's role changes only by handing the league over",
            )
        })?;
    Ok(private(StatusCode::OK, MemberView::from(member)))
}

/// Ends a membership. Members may leave, except the owner, who hands the league over first.
/// Admins remove plain members; the owner removes anyone. The member's teams put their players
/// back in the pool with no refund.
#[utoipa::path(
    delete,
    path = "/v1/leagues/{league_id}/members/{member_id}",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("member_id" = String, Path, format = "uuid")
    ),
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 204, description = "The member left the league"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller may not remove this member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league or member", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "The owner tried to leave", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn remove_member(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, member_id)): Path<(String, String)>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    state
        .db
        .remove_member(account_id, id(&league_id)?, id(&member_id)?)
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| {
            refused(
                refusal,
                "the owner must hand the league over before leaving",
            )
        })?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Hands the league to another member, who becomes owner; the caller stays on as admin.
#[utoipa::path(
    post,
    path = "/v1/leagues/{league_id}/owner",
    operation_id = "transfer_league",
    tag = "leagues",
    params(("league_id" = String, Path, format = "uuid")),
    request_body = NewOwner,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 204, description = "Handed over"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is not the owner", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league, or no such other member", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn transfer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(league_id): Path<String>,
    request: Result<Json<NewOwner>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let league_id = id(&league_id)?;
    let request = body(request)?;
    state
        .db
        .transfer_ownership(account_id, league_id, request.member_id)
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// How long an invite lasts, a week unless the caller says.
fn lifetime(hours: Option<u16>) -> Result<Duration, Response> {
    let hours = hours.unwrap_or(DEFAULT_INVITE_HOURS);
    if !(1..=MAX_INVITE_HOURS).contains(&hours) {
        return Err(problem(
            StatusCode::BAD_REQUEST,
            &format!("expires_in_hours must be between 1 and {MAX_INVITE_HOURS}"),
        ));
    }
    Ok(Duration::from_hours(u64::from(hours)))
}

/// The new invite with its code, which nobody can read again.
fn created(code: &Token, invite: Invite) -> Response {
    private(
        StatusCode::CREATED,
        CreatedInvite {
            code: code.encode(),
            invite: invite.into(),
        },
    )
}

/// Creates an invite code. Owner and admins.
#[utoipa::path(
    post,
    path = "/v1/leagues/{league_id}/invites",
    tag = "leagues",
    params(("league_id" = String, Path, format = "uuid")),
    request_body = NewInvite,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 201, description = "Created; the code appears only here", body = CreatedInvite),
        (status = 400, description = "Invalid lifetime or uses", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is a plain member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league, or the caller is not in it", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn create_invite(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(league_id): Path<String>,
    request: Result<Json<NewInvite>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let league_id = id(&league_id)?;
    let request = body(request)?;
    let ttl = lifetime(request.expires_in_hours)?;
    if request.max_uses.is_some_and(|uses| uses < 1) {
        return Err(problem(
            StatusCode::BAD_REQUEST,
            "max_uses must be at least 1",
        ));
    }
    let code = Token::generate();
    let invite = state
        .db
        .create_invite(account_id, league_id, &code.hash(), ttl, request.max_uses)
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?;
    Ok(created(&code, invite))
}

/// Creates a code for the seat of a member without an account, as everyone but the importer is
/// after an import. Owner and admins.
///
/// Send it to the person whose seat it is. They accept it at `/v1/invites/accept` like any other
/// and become this member, with the name, role, teams and results the member has. It works once,
/// and no code gives a seat that is taken or whose member left.
#[utoipa::path(
    post,
    path = "/v1/leagues/{league_id}/members/{member_id}/invites",
    operation_id = "create_seat_invite",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("member_id" = String, Path, format = "uuid")
    ),
    request_body = NewSeatInvite,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 201, description = "Created; the code appears only here", body = CreatedInvite),
        (status = 400, description = "Invalid lifetime", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is a plain member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league or current member, or the caller is not in the league", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "The member has an account", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn create_seat_invite(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, member_id)): Path<(String, String)>,
    request: Result<Json<NewSeatInvite>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let league_id = id(&league_id)?;
    let member_id = id(&member_id)?;
    let ttl = lifetime(body(request)?.expires_in_hours)?;
    let code = Token::generate();
    let invite = state
        .db
        .create_seat_invite(account_id, league_id, member_id, &code.hash(), ttl)
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?;
    Ok(created(&code, invite))
}

/// The league's invites that still admit someone. Owner and admins.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/invites",
    operation_id = "list_invites",
    tag = "leagues",
    params(("league_id" = String, Path, format = "uuid"), PageQuery),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "A page of invites, without their codes", body = InvitesPage),
        (status = 400, description = "`after` is not an invite id", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`, or the caller is a plain member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league, or the caller is not in it", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn invites(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(league_id): Path<String>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Reply {
    let after = page_after(query)?;
    let account_id = bearer_account(&state, &headers, READ)?;
    let league = membership(&state, account_id, &league_id).await?;
    if !league.role.runs_the_league() {
        return Err(refused(Refusal::NotAllowed, ""));
    }
    let invites = state
        .db
        .invites(league.id, after, PAGE)
        .await
        .map_err(|error| database(&error))?;
    let next = next(&invites, |invite| invite.id);
    Ok(private(
        StatusCode::OK,
        InvitesPage {
            invites: invites.into_iter().map(InviteView::from).collect(),
            next,
        },
    ))
}

/// Revokes an invite. Owner and admins.
#[utoipa::path(
    delete,
    path = "/v1/leagues/{league_id}/invites/{invite_id}",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("invite_id" = String, Path, format = "uuid")
    ),
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 204, description = "Revoked"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is a plain member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league or invite", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn revoke_invite(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, invite_id)): Path<(String, String)>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    state
        .db
        .revoke_invite(account_id, id(&league_id)?, id(&invite_id)?)
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Joins the league an invite code belongs to, as a new member or, with a code for a seat, as the
/// member whose seat it is.
#[utoipa::path(
    post,
    path = "/v1/invites/accept",
    operation_id = "accept_invite",
    tag = "leagues",
    request_body = Acceptance,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 201, description = "Joined", body = LeagueView),
        (status = 400, description = "Invalid display name", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`"),
        (status = 404, description = "The code is unknown, expired, revoked or used up, or its seat is taken or gone", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "The caller is already a member; the code is not used up", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn accept(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Result<Json<Acceptance>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let request = body(request)?;
    let display_name = bounded(&request.display_name, "display_name", MAX_DISPLAY_NAME)?;
    let invalid = || {
        problem(
            StatusCode::NOT_FOUND,
            "this invite is unknown, expired, revoked or used up, or its seat is no longer free",
        )
    };
    let code = Token::parse(&request.code).ok_or_else(invalid)?;
    match state
        .db
        .accept_invite(&code.hash(), account_id, display_name)
        .await
        .map_err(|error| database(&error))?
    {
        Joined::Joined(league) => Ok(private(StatusCode::CREATED, LeagueView::from(league))),
        Joined::AlreadyMember => Err(problem(
            StatusCode::CONFLICT,
            "already a member of this league",
        )),
        Joined::Invalid => Err(invalid()),
    }
}

/// Enters the league in a registry season. Owner and admins. The season starts with the default
/// template, Classic, as version 1 of its rules, from the first matchday.
#[utoipa::path(
    post,
    path = "/v1/leagues/{league_id}/seasons",
    operation_id = "add_league_season",
    tag = "leagues",
    params(("league_id" = String, Path, format = "uuid")),
    request_body = NewLeagueSeason,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 201, description = "Added", body = LeagueSeasonView),
        (status = 400, description = "No such registry season", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is a plain member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league, or the caller is not in it", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "The league already plays this season", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn add_season(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(league_id): Path<String>,
    request: Result<Json<NewLeagueSeason>, JsonRejection>,
) -> Reply {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let league_id = id(&league_id)?;
    let request = body(request)?;
    match state
        .db
        .add_season(
            account_id,
            league_id,
            request.season_id,
            crate::rules::DEFAULT.schema_version,
            &crate::rules::DEFAULT.document,
        )
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?
    {
        AddedSeason::Added(season) => {
            Ok(private(StatusCode::CREATED, LeagueSeasonView::from(season)))
        }
        AddedSeason::AlreadyAdded => Err(problem(
            StatusCode::CONFLICT,
            "the league already plays this season",
        )),
        AddedSeason::NoSuchSeason => {
            Err(problem(StatusCode::BAD_REQUEST, "no such registry season"))
        }
    }
}

/// The registry seasons the league plays, ordered by id.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons",
    operation_id = "list_league_seasons",
    tag = "leagues",
    params(("league_id" = String, Path, format = "uuid"), PageQuery),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "A page of league seasons", body = SeasonsPage),
        (status = 400, description = "`after` is not a league season id", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such league, or the caller is not in it", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn seasons(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(league_id): Path<String>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Reply {
    let after = page_after(query)?;
    let account_id = bearer_account(&state, &headers, READ)?;
    let league = membership(&state, account_id, &league_id).await?;
    let seasons = state
        .db
        .league_seasons(league.id, after, PAGE)
        .await
        .map_err(|error| database(&error))?;
    let next = next(&seasons, |season| season.id);
    Ok(private(
        StatusCode::OK,
        SeasonsPage {
            seasons: seasons.into_iter().map(LeagueSeasonView::from).collect(),
            next,
        },
    ))
}
