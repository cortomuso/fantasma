use std::fmt::Write as _;

use axum::extract::rejection::{FormRejection, QueryRejection};
use axum::extract::{Form, Json, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use fantasma_auth::Token;
use fantasma_store::{
    Account, AccountData, FormulaOnePlacingRecord, Grant, MatchResultRecord, Passkey, Session,
    TeamScoreRecord,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::auth::{
    ACCOUNT_PAGE, NO_STORE, cleared_session_cookie, form_token, is_recent, same_origin, same_token,
    session, session_token, sign_in_form, unavailable,
};
use crate::grants::{GrantView, PAGE};
use crate::leagues::Role;
use crate::lineups::LineupView;
use crate::pages::{escape, page, page_with_passkeys};
use crate::passkeys::{PasskeyView, remove_token};
use crate::publishers::PublisherView;
use crate::results::RunView;
use crate::{AppState, Problem, scopes};

/// What a withdraw button acts on; its token is bound to this and the client.
const WITHDRAW: &str = "withdraw";

#[derive(Debug, Serialize, ToSchema)]
pub struct AccountView {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    email: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
}

impl From<Account> for AccountView {
    fn from(account: Account) -> Self {
        Self {
            id: account.id,
            email: account.email,
            created_at: account.created_at,
        }
    }
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AccountQuery {
    /// Pages only: the client id the previous page of connected apps ended at.
    #[param(value_type = Option<String>, format = "uuid")]
    after: Option<Uuid>,
}

/// Browsers ask for HTML first; API clients ask for JSON or anything.
fn wants_html(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/html"))
}

/// The signed-in account as JSON, or for browsers a page to manage it.
#[utoipa::path(
    get,
    path = "/account",
    operation_id = "read_account",
    tag = "auth",
    params(AccountQuery),
    responses(
        (status = 200, description = "The signed-in account; browsers asking for `text/html` get a page listing connected apps, or a sign-in form when signed out", content(
            (AccountView = "application/json"),
            (String = "text/html")
        )),
        (status = 400, description = "`after` is not a client id", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid session", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn account(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<AccountQuery>, QueryRejection>,
) -> Result<Response, Problem> {
    let Query(query) = query.map_err(|rejection| {
        Problem::new(StatusCode::BAD_REQUEST).with_detail(rejection.body_text())
    })?;
    let current = session(&state, &headers).await?;
    if !wants_html(&headers) {
        let session = current.ok_or_else(|| Problem::new(StatusCode::UNAUTHORIZED))?;
        return Ok((
            [(header::CACHE_CONTROL, NO_STORE)],
            Json(AccountView::from(session.account)),
        )
            .into_response());
    }
    let (Some(session), Some(token)) = (current, session_token(&headers)) else {
        return Ok(page_with_passkeys(
            StatusCode::OK,
            "Sign in to Fantasma",
            &sign_in_form("Sign in to Fantasma", ACCOUNT_PAGE),
        ));
    };
    let passkeys = state
        .db
        .passkeys(session.account.id)
        .await
        .map_err(|error| unavailable(&error))?;
    let grants = state
        .db
        .grants(session.account.id, query.after, PAGE)
        .await
        .map_err(|error| unavailable(&error))?;
    Ok(account_page(&session, &token, &passkeys, &grants))
}

fn account_page(
    session: &Session,
    token: &Token,
    passkeys: &[Passkey],
    grants: &[Grant],
) -> Response {
    let mut body = format!(
        "<h1>Your Fantasma account</h1>\n\
         <p>Signed in as {}.</p>\n\
         <form method=\"post\" action=\"/auth/logout\">\n\
         <button type=\"submit\">Sign out</button>\n</form>\n\
         <form method=\"post\" action=\"/auth/logout/all\">\n\
         <button type=\"submit\">Sign out on every device</button>\n</form>\n\
         <h2>Passkeys</h2>\n\
         <p>Sign in with your fingerprint, face or screen lock instead of an emailed link.</p>\n",
        escape(&session.account.email)
    );
    if passkeys.is_empty() {
        body.push_str("<p>You have no passkeys yet.</p>\n");
    } else {
        body.push_str("<ul>\n");
        for passkey in passkeys {
            let used = passkey.last_used_at.map_or_else(
                || "never used".to_owned(),
                |at| format!("last used {}", at.date()),
            );
            let _ = write!(
                body,
                "<li>\n<h3>{name}</h3>\n<p>Added {added}, {used}.</p>\n\
                 <form method=\"post\" action=\"/account/passkeys/remove\">\n\
                 <input type=\"hidden\" name=\"id\" value=\"{id}\">\n\
                 <input type=\"hidden\" name=\"token\" value=\"{token}\">\n\
                 <button type=\"submit\">Remove</button>\n</form>\n</li>\n",
                name = escape(&passkey.name),
                added = passkey.created_at.date(),
                id = passkey.id,
                token = remove_token(token, passkey.id),
            );
        }
        body.push_str("</ul>\n");
    }
    if is_recent(session) {
        body.push_str(
            "<div data-passkey hidden>\n\
             <form id=\"passkey-add\">\n\
             <label>Name <input name=\"name\" maxlength=\"100\" required value=\"Passkey\"></label>\n\
             <button type=\"submit\">Add a passkey</button>\n</form>\n\
             <p id=\"passkey-status\" role=\"status\"></p>\n</div>\n",
        );
    } else {
        body.push_str(
            "<p>To add a passkey, sign out and sign in again: \
             it needs a sign-in from the last 10 minutes.</p>\n",
        );
    }
    body.push_str("<h2>Connected apps</h2>\n");
    if grants.is_empty() {
        body.push_str("<p>No application can use your account.</p>\n");
    } else {
        body.push_str("<ul>\n");
        for grant in grants {
            let allowed: Vec<&str> = grant
                .scopes
                .iter()
                .filter_map(|name| scopes::find(name))
                .map(|scope| scope.description)
                .collect();
            let client_id = grant.client_id.to_string();
            let _ = write!(
                body,
                "<li>\n<h3>{name}</h3>\n<p>Allowed since {since}: {allowed}.</p>\n\
                 <form method=\"post\" action=\"/account/apps/withdraw\">\n\
                 <input type=\"hidden\" name=\"client_id\" value=\"{client_id}\">\n\
                 <input type=\"hidden\" name=\"token\" value=\"{token}\">\n\
                 <button type=\"submit\">Withdraw access</button>\n</form>\n</li>\n",
                name = escape(&grant.client_name),
                since = grant.created_at.date(),
                allowed = escape(&allowed.join(", ")),
                token = form_token(token, WITHDRAW, &client_id),
            );
        }
        body.push_str("</ul>\n");
    }
    if grants.len() == usize::try_from(PAGE).unwrap_or(usize::MAX)
        && let Some(last) = grants.last()
    {
        let _ = writeln!(
            body,
            "<p><a href=\"/account?after={}\">More apps</a></p>",
            last.client_id
        );
    }
    let _ = write!(
        body,
        "<h2>Your data</h2>\n\
         <p><a href=\"/account/export\" download>Download everything Fantasma keeps about you</a></p>\n\
         <form method=\"post\" action=\"/account/delete\">\n\
         <input type=\"hidden\" name=\"token\" value=\"{}\">\n\
         <label><input type=\"checkbox\" name=\"confirm\" value=\"yes\" required> \
         Delete my account, passkeys and connected apps for good</label>\n\
         <button type=\"submit\">Delete my account</button>\n</form>\n",
        form_token(token, DELETE, &session.account.id.to_string())
    );
    page_with_passkeys(StatusCode::OK, "Your Fantasma account", &body)
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct WithdrawForm {
    /// The application to cut off.
    #[schema(format = "uuid")]
    client_id: String,
    /// The anti-forgery token the account page carried.
    token: String,
}

/// The account page's withdraw button: what `DELETE /account/grants/{client_id}` does, for a form.
#[utoipa::path(
    post,
    path = "/account/apps/withdraw",
    operation_id = "withdraw_grant_form",
    tag = "auth",
    request_body(content = WithdrawForm, content_type = "application/x-www-form-urlencoded"),
    responses(
        (status = 303, description = "Access withdrawn, or there was none; back to /account"),
        (status = 403, description = "Posted from another site or without this browser's session", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn withdraw(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<WithdrawForm>, FormRejection>,
) -> Result<Response, Problem> {
    let forbidden = || {
        Problem::new(StatusCode::FORBIDDEN)
            .with_detail("withdrawals must come from this browser's account page")
    };
    if !same_origin(&state, &headers) {
        return Err(forbidden());
    }
    let Ok(Form(form)) = form else {
        return Err(forbidden());
    };
    let token = session_token(&headers).ok_or_else(forbidden)?;
    if !same_token(&form_token(&token, WITHDRAW, &form.client_id), &form.token) {
        return Err(forbidden());
    }
    let session = session(&state, &headers).await?.ok_or_else(forbidden)?;
    if let Ok(client_id) = Uuid::parse_str(&form.client_id) {
        state
            .db
            .revoke_grant(session.account.id, client_id)
            .await
            .map_err(|error| unavailable(&error))?;
    }
    Ok((
        [(header::CACHE_CONTROL, NO_STORE)],
        Redirect::to(ACCOUNT_PAGE),
    )
        .into_response())
}

/// What the delete button acts on; its token is bound to this and the account.
const DELETE: &str = "delete account";

#[derive(Debug, Serialize, ToSchema)]
pub struct SessionExport {
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    expires_at: OffsetDateTime,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RefreshExport {
    #[schema(value_type = String, format = "uuid")]
    client_id: Uuid,
    client_name: String,
    /// Space-separated scopes the application can renew its access with.
    scope: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    expires_at: OffsetDateTime,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MembershipExport {
    #[schema(value_type = String, format = "uuid")]
    league_id: Uuid,
    league_name: String,
    #[schema(value_type = String, format = "uuid")]
    member_id: Uuid,
    /// What the other members see.
    display_name: String,
    role: Role,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    joined_at: OffsetDateTime,
    /// Absent while the account is still a member.
    #[serde(
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = DateTime)]
    left_at: Option<OffsetDateTime>,
    /// When the account brought the league from another server, if it did.
    #[serde(
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = DateTime)]
    imported_at: Option<OffsetDateTime>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TeamExport {
    #[schema(value_type = String, format = "uuid")]
    team_id: Uuid,
    #[schema(value_type = String, format = "uuid")]
    league_id: Uuid,
    #[schema(value_type = String, format = "uuid")]
    league_season_id: Uuid,
    name: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LineupExport {
    #[schema(value_type = String, format = "uuid")]
    team_id: Uuid,
    #[schema(value_type = String, format = "uuid")]
    league_id: Uuid,
    #[schema(value_type = String, format = "uuid")]
    league_season_id: Uuid,
    #[serde(flatten)]
    lineup: LineupView,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ScoringRunExport {
    #[schema(value_type = String, format = "uuid")]
    league_id: Uuid,
    #[schema(value_type = String, format = "uuid")]
    league_season_id: Uuid,
    matchday: i16,
    #[serde(flatten)]
    run: RunView,
}

/// A team's score without who counted, which the lineup and the fantavoti tell.
#[derive(Debug, Serialize, ToSchema)]
pub struct TeamScoreExport {
    #[schema(value_type = String, format = "uuid")]
    team_id: Uuid,
    matchday: i16,
    run_version: i32,
    /// Absent when the run was imported with the league.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = "uuid")]
    fantavoti_set_id: Option<Uuid>,
    /// The matchday the lineup that counted was submitted for; absent when none counted.
    #[serde(skip_serializing_if = "Option::is_none")]
    lineup_matchday: Option<i16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lineup_version: Option<i32>,
    /// In hundredths.
    total: i64,
    /// What the team counted for in a match at home, in hundredths; absent when no competition had
    /// a round on the matchday.
    #[serde(skip_serializing_if = "Option::is_none")]
    home_total: Option<i64>,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    scored_at: OffsetDateTime,
}

/// What a scoring run gave a team in one of its matches.
#[derive(Debug, Serialize, ToSchema)]
pub struct MatchResultExport {
    #[schema(value_type = String, format = "uuid")]
    team_id: Uuid,
    #[schema(value_type = String, format = "uuid")]
    competition_id: Uuid,
    competition_name: String,
    round: i16,
    matchday: i16,
    run_version: i32,
    /// Whether the team was at home.
    at_home: bool,
    goals_for: i32,
    goals_against: i32,
    /// Table points.
    points: i16,
}

/// Where a scoring run placed a team in a Formula 1.
#[derive(Debug, Serialize, ToSchema)]
pub struct FormulaOnePlacingExport {
    #[schema(value_type = String, format = "uuid")]
    team_id: Uuid,
    #[schema(value_type = String, format = "uuid")]
    competition_id: Uuid,
    competition_name: String,
    round: i16,
    matchday: i16,
    run_version: i32,
    /// Level teams share it.
    rank: i64,
    points: i32,
    /// In hundredths.
    total: i64,
}

/// A set without its fantavoti: `GET /v1/publishers/{publisher_id}/fantavoti/{id}` has them.
#[derive(Debug, Serialize, ToSchema)]
pub struct FantavotiSetExport {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    #[schema(value_type = String, format = "uuid")]
    publisher_id: Uuid,
    #[schema(value_type = String, format = "uuid")]
    season_id: Uuid,
    matchday: i16,
    formula: String,
    version: i32,
    r#final: bool,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    published_at: OffsetDateTime,
}

/// Everything Fantasma keeps about the account. Secrets are never stored, so none appear.
#[derive(Debug, Serialize, ToSchema)]
pub struct AccountExport {
    /// Always `fantasma.account-export`.
    format: &'static str,
    /// Bumped when a field changes meaning or goes away; new fields do not bump it.
    version: u32,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    exported_at: OffsetDateTime,
    account: AccountView,
    /// Browsers signed in now.
    sessions: Vec<SessionExport>,
    passkeys: Vec<PasskeyView>,
    /// What each application is allowed to do.
    grants: Vec<GrantView>,
    /// Applications that can keep acting without the user present.
    refresh_tokens: Vec<RefreshExport>,
    /// Every league the account has been in, past memberships too, oldest first.
    memberships: Vec<MembershipExport>,
    /// Every team the account has played, oldest first.
    teams: Vec<TeamExport>,
    /// Every lineup the account submitted, for its own teams or, running a league, for other
    /// members', oldest first.
    lineups: Vec<LineupExport>,
    /// Every scoring run the account asked for, oldest first.
    scoring_runs: Vec<ScoringRunExport>,
    /// What every scoring run gave the account's teams, oldest first. The newest run of a matchday
    /// counts.
    team_scores: Vec<TeamScoreExport>,
    /// What every scoring run gave the account's teams in the matches of their competitions, by
    /// competition, round and run. The newest run of a matchday counts.
    match_results: Vec<MatchResultExport>,
    /// Where every scoring run placed the account's teams in their Formula 1 competitions, in the
    /// same order.
    formula_one_placings: Vec<FormulaOnePlacingExport>,
    /// The publishers the account sends fantavoti as, oldest first.
    publishers: Vec<PublisherView>,
    /// Every version of the fantavoti those publishers sent, oldest first.
    fantavoti_sets: Vec<FantavotiSetExport>,
}

impl From<TeamScoreRecord> for TeamScoreExport {
    fn from(record: TeamScoreRecord) -> Self {
        Self {
            team_id: record.team_id,
            matchday: record.matchday,
            run_version: record.run_version,
            fantavoti_set_id: record.fantavoti_set_id,
            lineup_matchday: record.lineup.map(|(matchday, _)| matchday),
            lineup_version: record.lineup.map(|(_, version)| version),
            total: record.total,
            home_total: record.home_total,
            scored_at: record.scored_at,
        }
    }
}

impl From<MatchResultRecord> for MatchResultExport {
    fn from(record: MatchResultRecord) -> Self {
        Self {
            team_id: record.team_id,
            competition_id: record.competition_id,
            competition_name: record.competition_name,
            round: record.round,
            matchday: record.matchday,
            run_version: record.run_version,
            at_home: record.at_home,
            goals_for: record.goals_for,
            goals_against: record.goals_against,
            points: record.points,
        }
    }
}

impl From<FormulaOnePlacingRecord> for FormulaOnePlacingExport {
    fn from(record: FormulaOnePlacingRecord) -> Self {
        Self {
            team_id: record.team_id,
            competition_id: record.competition_id,
            competition_name: record.competition_name,
            round: record.round,
            matchday: record.matchday,
            run_version: record.run_version,
            rank: record.rank,
            points: record.points,
            total: record.total,
        }
    }
}

impl From<AccountData> for AccountExport {
    fn from(data: AccountData) -> Self {
        Self {
            format: "fantasma.account-export",
            version: 1,
            exported_at: OffsetDateTime::now_utc(),
            account: data.account.into(),
            sessions: data
                .sessions
                .into_iter()
                .map(|session| SessionExport {
                    created_at: session.created_at,
                    expires_at: session.expires_at,
                })
                .collect(),
            passkeys: data.passkeys.into_iter().map(PasskeyView::from).collect(),
            grants: data.grants.into_iter().map(GrantView::from).collect(),
            refresh_tokens: data
                .refresh_tokens
                .into_iter()
                .map(|refresh| RefreshExport {
                    client_id: refresh.client_id,
                    client_name: refresh.client_name,
                    scope: refresh.scope,
                    created_at: refresh.created_at,
                    expires_at: refresh.expires_at,
                })
                .collect(),
            memberships: data
                .memberships
                .into_iter()
                .map(|membership| MembershipExport {
                    league_id: membership.league_id,
                    league_name: membership.league_name,
                    member_id: membership.member_id,
                    display_name: membership.display_name,
                    role: membership.role.into(),
                    joined_at: membership.joined_at,
                    left_at: membership.left_at,
                    imported_at: membership.imported_at,
                })
                .collect(),
            teams: data
                .teams
                .into_iter()
                .map(|team| TeamExport {
                    team_id: team.team_id,
                    league_id: team.league_id,
                    league_season_id: team.league_season_id,
                    name: team.name,
                    created_at: team.created_at,
                })
                .collect(),
            lineups: data
                .lineups
                .into_iter()
                .map(|record| LineupExport {
                    team_id: record.team_id,
                    league_id: record.league_id,
                    league_season_id: record.league_season_id,
                    lineup: record.lineup.into(),
                })
                .collect(),
            scoring_runs: data
                .scoring_runs
                .into_iter()
                .map(|record| ScoringRunExport {
                    league_id: record.league_id,
                    league_season_id: record.league_season_id,
                    matchday: record.matchday,
                    run: record.run.into(),
                })
                .collect(),
            team_scores: data.team_scores.into_iter().map(Into::into).collect(),
            match_results: data.match_results.into_iter().map(Into::into).collect(),
            formula_one_placings: data
                .formula_one_placings
                .into_iter()
                .map(Into::into)
                .collect(),
            publishers: data
                .publishers
                .into_iter()
                .map(PublisherView::from)
                .collect(),
            fantavoti_sets: data
                .fantavoti_sets
                .into_iter()
                .map(|set| FantavotiSetExport {
                    id: set.id,
                    publisher_id: set.publisher_id,
                    season_id: set.season_id,
                    matchday: set.matchday,
                    formula: set.formula,
                    version: set.version,
                    r#final: set.r#final,
                    published_at: set.published_at,
                })
                .collect(),
        }
    }
}

/// Everything about the signed-in account, as a file to keep.
#[utoipa::path(
    get,
    path = "/account/export",
    operation_id = "export_account",
    tag = "auth",
    responses(
        (status = 200, description = "The account's data, as an attachment", body = AccountExport, headers(("content-disposition" = String, description = "attachment; filename=\"fantasma-account.json\""))),
        (status = 401, description = "No valid session", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn export(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    let unauthorized = || Problem::new(StatusCode::UNAUTHORIZED);
    let session = session(&state, &headers).await?.ok_or_else(unauthorized)?;
    let data = state
        .db
        .account_data(session.account.id)
        .await
        .map_err(|error| unavailable(&error))?
        .ok_or_else(unauthorized)?;
    Ok((
        [
            (header::CACHE_CONTROL, NO_STORE),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"fantasma-account.json\""),
            ),
        ],
        Json(AccountExport::from(data)),
    )
        .into_response())
}

/// Deletes the signed-in account and everything Fantasma keeps about it. Applications lose
/// access at once: their refresh tokens go, and access tokens stop working at `/oauth/userinfo`.
/// Leagues keep the account's past as "Deleted user", and its teams put their players back in the
/// pool with no refund; a league it owned passes to its longest-standing admin, else member, or is
/// deleted when nobody is left. What its publishers sent stays too, from a "Deleted publisher".
#[utoipa::path(
    delete,
    path = "/account",
    operation_id = "delete_account",
    tag = "auth",
    responses(
        (status = 204, description = "Deleted; the session cookie is cleared", headers(("set-cookie" = String, description = "The cleared session"))),
        (status = 401, description = "No valid session", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "Sent from another site, or the sign-in is more than 10 minutes old", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn delete(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    if !same_origin(&state, &headers) {
        return Err(Problem::new(StatusCode::FORBIDDEN).with_detail("cross-origin deletion"));
    }
    let (Some(session), Some(token)) = (session(&state, &headers).await?, session_token(&headers))
    else {
        return Err(Problem::new(StatusCode::UNAUTHORIZED));
    };
    if !is_recent(&session) {
        return Err(Problem::new(StatusCode::FORBIDDEN)
            .with_detail("sign in again; deleting needs a sign-in from the last 10 minutes"));
    }
    state
        .db
        .delete_account(session.account.id, &token.hash())
        .await
        .map_err(|error| unavailable(&error))?;
    Ok((
        StatusCode::NO_CONTENT,
        [(header::SET_COOKIE, cleared_session_cookie())],
    )
        .into_response())
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct DeleteForm {
    /// Must be `yes`: the box saying the user understands nothing can be recovered.
    #[serde(default)]
    confirm: String,
    /// The anti-forgery token the account page carried.
    token: String,
}

/// The account page's delete button: what `DELETE /account` does, for a form.
#[utoipa::path(
    post,
    path = "/account/delete",
    operation_id = "delete_account_form",
    tag = "auth",
    request_body(content = DeleteForm, content_type = "application/x-www-form-urlencoded"),
    responses(
        (status = 200, description = "A page saying the account is deleted, or asking to sign in again first, or to tick the box", content_type = "text/html"),
        (status = 403, description = "Posted from another site or without this browser's session", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn delete_form(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<DeleteForm>, FormRejection>,
) -> Result<Response, Problem> {
    let forbidden = || {
        Problem::new(StatusCode::FORBIDDEN)
            .with_detail("deletions must come from this browser's account page")
    };
    if !same_origin(&state, &headers) {
        return Err(forbidden());
    }
    let Ok(Form(form)) = form else {
        return Err(forbidden());
    };
    let token = session_token(&headers).ok_or_else(forbidden)?;
    let session = session(&state, &headers).await?.ok_or_else(forbidden)?;
    let account_id = session.account.id.to_string();
    if !same_token(&form_token(&token, DELETE, &account_id), &form.token) {
        return Err(forbidden());
    }
    if form.confirm != "yes" {
        return Ok(page(
            StatusCode::OK,
            "Your account is still here",
            "<p>Nothing was deleted: tick the box to confirm first.</p>\n\
             <p><a href=\"/account\">Back to your account</a></p>",
        ));
    }
    if !is_recent(&session) {
        let body = format!(
            "<p>For your safety, deleting your account needs a sign-in from the last 10 minutes. \
             Sign in again, then delete it from your account page.</p>\n{}",
            sign_in_form("Sign in again", ACCOUNT_PAGE)
        );
        return Ok(page_with_passkeys(StatusCode::OK, "Sign in again", &body));
    }
    state
        .db
        .delete_account(session.account.id, &token.hash())
        .await
        .map_err(|error| unavailable(&error))?;
    let mut response = page(
        StatusCode::OK,
        "Account deleted",
        "<h1>Your account is deleted</h1>\n\
         <p>Fantasma no longer keeps anything about it, and connected apps have lost access.</p>",
    );
    response
        .headers_mut()
        .insert(header::SET_COOKIE, cleared_session_cookie());
    Ok(response)
}
