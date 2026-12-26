use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::PgConnection;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{Db, Error};

/// How many of its newest changes a league keeps.
const KEPT: i64 = 500;

/// Something that changed in a league, by the ids, matchday numbers and versions that say where
/// to read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "subject")]
pub enum Change {
    #[serde(rename = "matchday.scored")]
    MatchdayScored {
        league_season_id: Uuid,
        matchday: i16,
        version: i32,
    },
    #[serde(rename = "matchday.failed")]
    MatchdayFailed {
        league_season_id: Uuid,
        matchday: i16,
    },
    #[serde(rename = "lineup.submitted")]
    LineupSubmitted {
        league_season_id: Uuid,
        team_id: Uuid,
        matchday: i16,
        version: i32,
    },
    #[serde(rename = "rules.published")]
    RulesPublished {
        league_season_id: Uuid,
        version: i32,
    },
    #[serde(rename = "publisher.changed")]
    PublisherChanged { league_season_id: Uuid },
    #[serde(rename = "season.added")]
    SeasonAdded { league_season_id: Uuid },
    #[serde(rename = "competition.created")]
    CompetitionCreated {
        league_season_id: Uuid,
        competition_id: Uuid,
    },
    /// One of its rounds has another matchday or other matches.
    #[serde(rename = "competition.changed")]
    CompetitionChanged {
        league_season_id: Uuid,
        competition_id: Uuid,
    },
    #[serde(rename = "competition.deleted")]
    CompetitionDeleted {
        league_season_id: Uuid,
        competition_id: Uuid,
    },
    #[serde(rename = "league.renamed")]
    LeagueRenamed {},
    #[serde(rename = "team.created")]
    TeamCreated {
        league_season_id: Uuid,
        team_ids: Vec<Uuid>,
    },
    #[serde(rename = "roster.changed")]
    RosterChanged {
        league_season_id: Uuid,
        team_ids: Vec<Uuid>,
    },
    #[serde(rename = "member.joined")]
    MemberJoined { member_ids: Vec<Uuid> },
    #[serde(rename = "member.changed")]
    MemberChanged { member_ids: Vec<Uuid> },
    /// The players of their teams went back to the pool too.
    #[serde(rename = "member.left")]
    MemberLeft { member_ids: Vec<Uuid> },
}

/// A change as the league keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum StoredChange {
    Known(Change),
    /// One this build cannot read, which a newer build recorded.
    Unknown {
        kind: String,
        subject: Map<String, Value>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumberedChange {
    /// 1 for the league's first change, then one more for each.
    pub seq: i64,
    pub at: OffsetDateTime,
    pub change: StoredChange,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeagueChanges {
    Page {
        changes: Vec<NumberedChange>,
        /// The league's newest change, on this page or not; 0 before the first.
        last_change: i64,
    },
    /// Some of the changes asked for are no longer kept.
    Gone,
}

/// Records `change` as the league's next one and forgets the one it pushes out. Locks the league
/// until the transaction ends, so it comes last.
pub(crate) async fn record(
    conn: &mut PgConnection,
    league_id: Uuid,
    change: &Change,
) -> Result<(), Error> {
    let change =
        serde_json::to_string(change).map_err(|error| sqlx::Error::Encode(error.into()))?;
    sqlx::query!(
        "WITH league AS (
             UPDATE leagues SET last_change = last_change + 1 WHERE id = $1
             RETURNING id, last_change
         ), forgotten AS (
             DELETE FROM league_changes USING league
             WHERE league_changes.league_id = $1 AND league_changes.seq <= league.last_change - $3
         )
         INSERT INTO league_changes (league_id, seq, kind, subject)
         SELECT league.id, league.last_change, change ->> 'kind', change -> 'subject'
         FROM league CROSS JOIN (SELECT $2::text::jsonb AS change) AS given",
        league_id,
        change,
        KEPT,
    )
    .execute(conn)
    .await?;
    Ok(())
}

impl Db {
    /// The first `limit` changes in the league after number `after`, oldest first, or none when it
    /// is `None`. Reads the replica, as the slowest of what the changes point to does, so whatever
    /// a change names can be read once the change can. A league not there yet has no changes.
    pub async fn league_changes(
        &self,
        league_id: Uuid,
        after: Option<i64>,
        limit: i64,
    ) -> Result<LeagueChanges, Error> {
        let rows = sqlx::query!(
            r#"SELECT leagues.last_change, page.seq AS "seq?", page.happened_at AS "at?",
                      jsonb_build_object('kind', page.kind, 'subject', page.subject)::text
                          AS "change!"
               FROM leagues LEFT JOIN LATERAL (
                   SELECT seq, happened_at, kind, subject FROM league_changes
                   WHERE league_id = leagues.id AND seq > $2
                   ORDER BY seq
                   LIMIT $3
               ) AS page ON true
               WHERE leagues.id = $1
               ORDER BY page.seq"#,
            league_id,
            after.unwrap_or(i64::MAX),
            limit,
        )
        .fetch_all(self.read())
        .await?;
        let last_change = rows.first().map_or(0, |row| row.last_change);
        let changes = rows
            .into_iter()
            .filter_map(|row| Some((row.seq?, row.at?, row.change)))
            .map(|(seq, at, change)| {
                let change = serde_json::from_str(&change)
                    .map_err(|error| sqlx::Error::Decode(error.into()))?;
                Ok(NumberedChange { seq, at, change })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        if let (Some(after), Some(first)) = (after, changes.first())
            && first.seq - 1 > after
        {
            return Ok(LeagueChanges::Gone);
        }
        Ok(LeagueChanges::Page {
            changes,
            last_change,
        })
    }
}
