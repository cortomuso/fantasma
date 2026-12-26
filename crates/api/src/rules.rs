use axum::body::Bytes;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Json, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use std::sync::LazyLock;

use fantasma_domain::{Rules, TEMPLATES as TEMPLATES_LIST};
use fantasma_store::{LeagueSeason, MyLeague, Published, Refusal, RulesVersion};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::leagues::{
    PAGE, READ, WRITE, body, database, id, membership, next, not_found, private, problem, refused,
};
use crate::oidc::bearer_account;
use crate::{AppState, Problem, cached, etag, tagged};

/// Templates change only with the binary.
const TEMPLATES_CACHE_CONTROL: HeaderValue = HeaderValue::from_static("public, max-age=300");

/// A rules document ready to store.
pub struct Document {
    pub schema_version: i16,
    pub document: String,
}

/// The rules a league season starts with.
pub static DEFAULT: LazyLock<Document> = LazyLock::new(|| {
    let rules = fantasma_domain::default_rules();
    Document {
        schema_version: i16::try_from(rules.schema_version).unwrap_or(i16::MAX),
        document: serde_json::to_string(&rules).expect("rules serialize"),
    }
});

static TEMPLATES: LazyLock<(Bytes, HeaderValue)> = LazyLock::new(|| {
    let templates: Vec<TemplateView> = TEMPLATES_LIST
        .iter()
        .map(|template| TemplateView {
            name: template.name,
            rules: (template.rules)(),
        })
        .collect();
    let body =
        Bytes::from(serde_json::to_vec(&TemplatesView { templates }).expect("templates serialize"));
    let etag = etag(&body);
    (body, etag)
});

/// A rules document a league can start from.
#[derive(Debug, Serialize, ToSchema)]
pub struct TemplateView {
    #[schema(example = "classic")]
    name: &'static str,
    rules: Rules,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TemplatesView {
    /// The default, which new league seasons start with, comes first.
    templates: Vec<TemplateView>,
}
/// A version never changes, but not everyone may read it, so no shared cache may keep it.
pub(crate) const VERSION_CACHE_CONTROL: HeaderValue =
    HeaderValue::from_static("private, max-age=86400");

/// One version of a league season's rules.
#[derive(Debug, Serialize, ToSchema)]
pub struct RulesView {
    version: i32,
    /// The first matchday these rules apply to; they apply until a later version takes over.
    effective_from_matchday: i16,
    /// The member who published them.
    #[schema(value_type = String, format = "uuid")]
    created_by: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
    #[schema(value_type = Rules)]
    rules: serde_json::Value,
}

impl RulesView {
    fn new(version: &RulesVersion) -> Result<Self, Response> {
        let rules = serde_json::from_str(&version.document).map_err(|error| {
            tracing::error!(%error, "stored rules are not JSON");
            problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "stored rules are unreadable",
            )
        })?;
        Ok(Self {
            version: version.version,
            effective_from_matchday: version.effective_from_matchday,
            created_by: version.created_by,
            created_at: version.created_at,
            rules,
        })
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RulesPage {
    versions: Vec<RulesView>,
    /// Pass as `after` for the next page; absent on the last one.
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<i32>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct VersionsQuery {
    /// The `next` value from the previous page.
    after: Option<i32>,
}

pub(crate) fn version_after(
    query: Result<Query<VersionsQuery>, QueryRejection>,
) -> Result<Option<i32>, Response> {
    query
        .map(|Query(query)| query.after)
        .map_err(|rejection| problem(StatusCode::BAD_REQUEST, &rejection.body_text()))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    /// The first matchday the rules apply to; it must not have started.
    #[schema(minimum = 1)]
    effective_from_matchday: u16,
    rules: Rules,
}

/// The league season, when the caller is a member of its league.
pub(crate) async fn league_season(
    state: &AppState,
    account_id: Uuid,
    league_id: &str,
    league_season_id: &str,
) -> Result<LeagueSeason, Response> {
    let league = membership(state, account_id, league_id).await?;
    season_of(state, &league, league_season_id).await
}

/// The league's season with this id.
pub(crate) async fn season_of(
    state: &AppState,
    league: &MyLeague,
    league_season_id: &str,
) -> Result<LeagueSeason, Response> {
    state
        .db
        .league_season(league.id, id(league_season_id)?)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)
}

fn views(versions: &[RulesVersion]) -> Result<Vec<RulesView>, Response> {
    versions.iter().map(RulesView::new).collect()
}

/// Publishes a new version of the league season's rules. Owner and admins. The document is
/// checked whole: its shape, its numbers and its formulas.
#[utoipa::path(
    post,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/rules",
    operation_id = "publish_rules",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid")
    ),
    request_body = Publication,
    security(("bearer" = ["leagues:write"])),
    responses(
        (status = 201, description = "Published", body = RulesView),
        (status = 400, description = "The rules or the matchday are invalid", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:write`, or the caller is a plain member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league or league season, or the caller is not in it", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "The matchday has started", body = Problem, content_type = "application/problem+json"),
        (status = 429, description = "The account asked for too many evaluations of rules; retry after `Retry-After`", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn publish(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id)): Path<(String, String)>,
    request: Result<Json<Publication>, JsonRejection>,
) -> Result<Response, Response> {
    let account_id = bearer_account(&state, &headers, WRITE)?;
    let league_season_id = id(&league_season_id)?;
    let request = body(request)?;
    let matchday = i16::try_from(request.effective_from_matchday)
        .ok()
        .filter(|matchday| *matchday > 0)
        .ok_or_else(|| problem(StatusCode::BAD_REQUEST, "no such matchday in the season"))?;
    // Only those who may publish rules get a turn at the check. Publishing asks again, under a lock.
    let league = membership(&state, account_id, &league_id).await?;
    if !league.role.runs_the_league() {
        return Err(refused(Refusal::NotAllowed, ""));
    }
    let checked = state
        .limits
        .check_in_turn(account_id, || request.rules.check())
        .await?
        .map_err(|invalid| problem(StatusCode::BAD_REQUEST, &invalid.to_string()))?;
    let document = serde_json::to_string(&checked.rules).map_err(|error| {
        tracing::error!(%error, "rules do not serialize");
        problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "cannot store these rules",
        )
    })?;
    let schema_version = i16::try_from(checked.rules.schema_version).unwrap_or(i16::MAX);
    match state
        .db
        .publish_rules(
            account_id,
            league.id,
            league_season_id,
            matchday,
            schema_version,
            &document,
        )
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal: Refusal| refused(refusal, ""))?
    {
        Published::Published(version) => {
            Ok(private(StatusCode::CREATED, RulesView::new(&version)?))
        }
        Published::NoSuchMatchday => Err(problem(
            StatusCode::BAD_REQUEST,
            "no such matchday in the season",
        )),
        Published::Started => Err(problem(
            StatusCode::CONFLICT,
            "the matchday has started; its rules are settled",
        )),
    }
}

/// The league season's rules versions, oldest first.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/rules",
    operation_id = "list_rules_versions",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        VersionsQuery
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "A page of versions", body = RulesPage),
        (status = 400, description = "`after` is not a version", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such league or league season, or the caller is not in it", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn versions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id)): Path<(String, String)>,
    query: Result<Query<VersionsQuery>, QueryRejection>,
) -> Result<Response, Response> {
    let after = version_after(query)?;
    let account_id = bearer_account(&state, &headers, READ)?;
    let season = league_season(&state, account_id, &league_id, &league_season_id).await?;
    let versions = state
        .db
        .rules_versions(season.id, after, PAGE)
        .await
        .map_err(|error| database(&error))?;
    Ok(private(
        StatusCode::OK,
        RulesPage {
            versions: views(&versions)?,
            next: next(&versions, |version| version.version),
        },
    ))
}

/// One version of the rules. Versions never change, so this carries a strong `ETag`.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/rules/{version}",
    operation_id = "read_rules_version",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("version" = i32, Path, minimum = 1)
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "The version", body = RulesView),
        (status = 304, description = "The cached copy is current"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such version, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn version(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, version)): Path<(String, String, String)>,
) -> Result<Response, Response> {
    let account_id = bearer_account(&state, &headers, READ)?;
    let season = league_season(&state, account_id, &league_id, &league_season_id).await?;
    let version = version.parse().map_err(|_| not_found())?;
    let version = state
        .db
        .rules_version(season.id, version)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)?;
    tagged(&headers, &RulesView::new(&version)?, VERSION_CACHE_CONTROL)
}

/// The rules a matchday is played under: the newest version that applies from it or earlier.
/// Clients read the fantavoto formula here. It can change until the matchday starts.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/seasons/{league_season_id}/rules/matchdays/{matchday}",
    operation_id = "read_matchday_rules",
    tag = "leagues",
    params(
        ("league_id" = String, Path, format = "uuid"),
        ("league_season_id" = String, Path, format = "uuid"),
        ("matchday" = i16, Path, minimum = 1)
    ),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "The version in effect", body = RulesView),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No rules apply to the matchday yet, or the caller is not in the league", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn for_matchday(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((league_id, league_season_id, matchday)): Path<(String, String, String)>,
) -> Result<Response, Response> {
    let account_id = bearer_account(&state, &headers, READ)?;
    let season = league_season(&state, account_id, &league_id, &league_season_id).await?;
    let matchday = matchday.parse().map_err(|_| not_found())?;
    let version = state
        .db
        .rules_for_matchday(season.id, matchday)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(not_found)?;
    Ok(private(StatusCode::OK, RulesView::new(&version)?))
}

/// The rules templates leagues can start from. Public: they hold no league data.
#[utoipa::path(
    get,
    path = "/v1/rules/templates",
    operation_id = "list_rules_templates",
    tag = "leagues",
    responses(
        (status = 200, description = "Every template, the default first", body = TemplatesView),
        (status = 304, description = "The cached copy is current")
    )
)]
pub async fn templates(headers: HeaderMap) -> Response {
    let (body, etag) = &*TEMPLATES;
    cached(&headers, body.clone(), etag, TEMPLATES_CACHE_CONTROL)
}
