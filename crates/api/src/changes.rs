use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use fantasma_store::{Change, LeagueChanges, NumberedChange, StoredChange};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::leagues::{PAGE, READ, database, membership, private, problem};
use crate::oidc::bearer_account;
use crate::{AppState, Problem};

type Reply = Result<Response, Response>;

/// A page of what changed in a league, oldest first.
#[derive(Debug, Serialize, ToSchema)]
pub struct ChangesPage {
    changes: Vec<ChangeView>,
    /// The number of the league's newest change. The page ends before it when there are more to
    /// ask for.
    last_change: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ChangeView {
    /// Goes up by one with every change in the league.
    seq: i64,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    at: OffsetDateTime,
    #[serde(flatten)]
    #[schema(value_type = ChangeType)]
    change: SentChange,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum SentChange {
    Known(ChangeType),
    /// One a newer server recorded, sent as it is stored.
    Unknown {
        #[serde(rename = "type")]
        kind: String,
        #[serde(flatten)]
        subject: Map<String, Value>,
    },
}

/// What changed, and the ids, matchdays and versions that say where to read it. New types may
/// come: ignore one you do not know.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "type")]
pub enum ChangeType {
    /// The matchday has a new run, and so the standings changed. So did the results and the table
    /// of every competition with a round on the matchday, and a cup stage it completed has its next
    /// one's matches.
    #[serde(rename = "matchday.scored")]
    MatchdayScored {
        #[schema(value_type = String, format = "uuid")]
        league_season_id: Uuid,
        matchday: i16,
        /// The run's.
        version: i32,
    },
    /// The rules could not score the matchday. Its results say why.
    #[serde(rename = "matchday.failed")]
    MatchdayFailed {
        #[schema(value_type = String, format = "uuid")]
        league_season_id: Uuid,
        matchday: i16,
    },
    /// A team has a new lineup, which may still be hidden from the caller.
    #[serde(rename = "lineup.submitted")]
    LineupSubmitted {
        #[schema(value_type = String, format = "uuid")]
        league_season_id: Uuid,
        #[schema(value_type = String, format = "uuid")]
        team_id: Uuid,
        matchday: i16,
        /// The lineup's.
        version: i32,
    },
    #[serde(rename = "rules.published")]
    RulesPublished {
        #[schema(value_type = String, format = "uuid")]
        league_season_id: Uuid,
        /// The rules'.
        version: i32,
    },
    /// The league season follows another publisher, or nobody.
    #[serde(rename = "publisher.changed")]
    PublisherChanged {
        #[schema(value_type = String, format = "uuid")]
        league_season_id: Uuid,
    },
    #[serde(rename = "season.added")]
    SeasonAdded {
        #[schema(value_type = String, format = "uuid")]
        league_season_id: Uuid,
    },
    #[serde(rename = "competition.created")]
    CompetitionCreated {
        #[schema(value_type = String, format = "uuid")]
        league_season_id: Uuid,
        #[schema(value_type = String, format = "uuid")]
        competition_id: Uuid,
    },
    /// One of the competition's rounds has another matchday or other matches.
    #[serde(rename = "competition.changed")]
    CompetitionChanged {
        #[schema(value_type = String, format = "uuid")]
        league_season_id: Uuid,
        #[schema(value_type = String, format = "uuid")]
        competition_id: Uuid,
    },
    #[serde(rename = "competition.deleted")]
    CompetitionDeleted {
        #[schema(value_type = String, format = "uuid")]
        league_season_id: Uuid,
        #[schema(value_type = String, format = "uuid")]
        competition_id: Uuid,
    },
    #[serde(rename = "league.renamed")]
    LeagueRenamed {},
    #[serde(rename = "team.created")]
    TeamCreated {
        #[schema(value_type = String, format = "uuid")]
        league_season_id: Uuid,
        #[schema(value_type = Vec<String>)]
        team_ids: Vec<Uuid>,
    },
    /// The teams bought, released or traded players.
    #[serde(rename = "roster.changed")]
    RosterChanged {
        #[schema(value_type = String, format = "uuid")]
        league_season_id: Uuid,
        #[schema(value_type = Vec<String>)]
        team_ids: Vec<Uuid>,
    },
    #[serde(rename = "member.joined")]
    MemberJoined {
        #[schema(value_type = Vec<String>)]
        member_ids: Vec<Uuid>,
    },
    /// The members have another role, or someone took the seat of one who had no account.
    #[serde(rename = "member.changed")]
    MemberChanged {
        #[schema(value_type = Vec<String>)]
        member_ids: Vec<Uuid>,
    },
    /// The members are gone, and every player their teams held is back in the pool.
    #[serde(rename = "member.left")]
    MemberLeft {
        #[schema(value_type = Vec<String>)]
        member_ids: Vec<Uuid>,
    },
}

impl From<NumberedChange> for ChangeView {
    fn from(NumberedChange { seq, at, change }: NumberedChange) -> Self {
        Self {
            seq,
            at,
            change: match change {
                StoredChange::Known(change) => SentChange::Known(change.into()),
                StoredChange::Unknown { kind, subject } => SentChange::Unknown { kind, subject },
            },
        }
    }
}

impl From<Change> for ChangeType {
    fn from(change: Change) -> Self {
        match change {
            Change::MatchdayScored {
                league_season_id,
                matchday,
                version,
            } => Self::MatchdayScored {
                league_season_id,
                matchday,
                version,
            },
            Change::MatchdayFailed {
                league_season_id,
                matchday,
            } => Self::MatchdayFailed {
                league_season_id,
                matchday,
            },
            Change::LineupSubmitted {
                league_season_id,
                team_id,
                matchday,
                version,
            } => Self::LineupSubmitted {
                league_season_id,
                team_id,
                matchday,
                version,
            },
            Change::RulesPublished {
                league_season_id,
                version,
            } => Self::RulesPublished {
                league_season_id,
                version,
            },
            Change::PublisherChanged { league_season_id } => {
                Self::PublisherChanged { league_season_id }
            }
            Change::SeasonAdded { league_season_id } => Self::SeasonAdded { league_season_id },
            Change::CompetitionCreated {
                league_season_id,
                competition_id,
            } => Self::CompetitionCreated {
                league_season_id,
                competition_id,
            },
            Change::CompetitionChanged {
                league_season_id,
                competition_id,
            } => Self::CompetitionChanged {
                league_season_id,
                competition_id,
            },
            Change::CompetitionDeleted {
                league_season_id,
                competition_id,
            } => Self::CompetitionDeleted {
                league_season_id,
                competition_id,
            },
            Change::LeagueRenamed {} => Self::LeagueRenamed {},
            Change::TeamCreated {
                league_season_id,
                team_ids,
            } => Self::TeamCreated {
                league_season_id,
                team_ids,
            },
            Change::RosterChanged {
                league_season_id,
                team_ids,
            } => Self::RosterChanged {
                league_season_id,
                team_ids,
            },
            Change::MemberJoined { member_ids } => Self::MemberJoined { member_ids },
            Change::MemberChanged { member_ids } => Self::MemberChanged { member_ids },
            Change::MemberLeft { member_ids } => Self::MemberLeft { member_ids },
        }
    }
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ChangesQuery {
    /// The `seq` of the last change the client has read. Without it the answer has no changes,
    /// only the `last_change` to start from.
    #[param(minimum = 0)]
    after: Option<i64>,
}

/// What changed in the league since the client last looked, in pages of up to 50. A league keeps
/// its last 500 changes; a client that missed more gets 410.
///
/// To start, and again after a 410, ask without `after`, keep the `last_change` it answers, then
/// load what you show of the league. From then on ask with the number you kept as `after`, read
/// again what the changes name, and keep the last `seq` you got. To know when to ask, compare that
/// number with the league's `last_change` in `GET /v1/leagues`, which one request answers for
/// every league. That list may know of a change moments before this does: when no change comes yet,
/// keep your number and ask again.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/changes",
    operation_id = "list_league_changes",
    tag = "leagues",
    params(("league_id" = String, Path, format = "uuid"), ChangesQuery),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "A page of changes, empty when there are none after `after`", body = ChangesPage),
        (status = 400, description = "`after` is not a change's number", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`"),
        (status = 404, description = "No such league, or the caller is not in it", body = Problem, content_type = "application/problem+json"),
        (status = 410, description = "Some of the changes after `after` are no longer kept; start again", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(league_id): Path<String>,
    query: Result<Query<ChangesQuery>, QueryRejection>,
) -> Reply {
    let after = query
        .map(|Query(query)| query.after)
        .map_err(|rejection| problem(StatusCode::BAD_REQUEST, &rejection.body_text()))?;
    if after.is_some_and(i64::is_negative) {
        return Err(problem(
            StatusCode::BAD_REQUEST,
            "`after` must be at least 0",
        ));
    }
    let account_id = bearer_account(&state, &headers, READ)?;
    let league = membership(&state, account_id, &league_id).await?;
    match state
        .db
        .league_changes(league.id, after, PAGE)
        .await
        .map_err(|error| database(&error))?
    {
        LeagueChanges::Page {
            changes,
            last_change,
        } => Ok(private(
            StatusCode::OK,
            ChangesPage {
                changes: changes.into_iter().map(ChangeView::from).collect(),
                last_change,
            },
        )),
        LeagueChanges::Gone => Err(problem(
            StatusCode::GONE,
            "some of these changes are no longer kept: ask without `after` for where to start, \
             then load the league again",
        )),
    }
}
