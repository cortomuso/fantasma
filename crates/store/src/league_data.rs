use sqlx::PgConnection;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::leagues::my_league;
use crate::{
    Db, Error, LeagueCompetition, Licence, LineupVersion, MyLeague, Position, Refusal, Role, Run,
    Source,
};

/// A whole league as its rows, read from one snapshot. Each list is in the order its parents
/// are in and then its own, so grouping it by parent keeps the order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeagueData {
    /// As the member who asked sees it.
    pub league: MyLeague,
    /// Past ones too, in the order they joined.
    pub members: Vec<LeagueMemberRecord>,
    /// Oldest first, as teams and competitions are.
    pub seasons: Vec<LeagueSeasonRecord>,
    pub rules: Vec<RulesRecord>,
    pub teams: Vec<SeasonTeam>,
    /// Released players too, in the order they were bought.
    pub roster: Vec<RosterRecord>,
    pub lineups: Vec<SeasonLineup>,
    pub runs: Vec<SeasonRun>,
    pub scores: Vec<TeamRunScore>,
    pub competitions: Vec<SeasonCompetition>,
    pub rounds: Vec<RoundRecord>,
    pub matches: Vec<MatchRecord>,
    pub results: Vec<ResultRecord>,
    /// Everyone the rosters name, by source and source id.
    pub players: Vec<PlayerRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeagueMemberRecord {
    pub id: Uuid,
    pub display_name: String,
    pub role: Role,
    pub joined_at: OffsetDateTime,
    pub left_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeagueSeasonRecord {
    pub id: Uuid,
    pub created_at: OffsetDateTime,
    pub name: String,
    pub source: Source,
    pub source_id: String,
    pub licence: Licence,
    /// The matchdays whose first kick-off has passed.
    pub started: Vec<i16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RulesRecord {
    pub league_season_id: Uuid,
    pub version: i32,
    pub effective_from_matchday: i16,
    /// JSON text of a `fantasma_domain::Rules`.
    pub document: String,
    pub created_by: Uuid,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeasonTeam {
    pub id: Uuid,
    pub league_season_id: Uuid,
    pub member_id: Uuid,
    pub name: String,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterRecord {
    pub team_id: Uuid,
    pub player_id: Uuid,
    pub role: Position,
    pub price: i32,
    pub acquired_at: OffsetDateTime,
    /// When the team let the player go and what it got back.
    pub released: Option<(OffsetDateTime, i32)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeasonLineup {
    pub team_id: Uuid,
    pub lineup: LineupVersion,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeasonRun {
    pub league_season_id: Uuid,
    pub matchday: i16,
    pub run: Run,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamRunScore {
    pub league_season_id: Uuid,
    pub matchday: i16,
    pub run_version: i32,
    pub team_id: Uuid,
    pub total: i64,
    pub home_total: Option<i64>,
    /// The matchday and version of the lineup that counted.
    pub lineup: Option<(i16, i32)>,
    /// Who counted in each starter's place and for how many hundredths.
    pub places: Vec<Option<(Uuid, i32)>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeasonCompetition {
    pub league_season_id: Uuid,
    pub competition: LeagueCompetition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundRecord {
    pub competition_id: Uuid,
    pub round: i16,
    pub matchday: i16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchRecord {
    pub competition_id: Uuid,
    pub round: i16,
    pub slot: i16,
    pub home_team_id: Uuid,
    /// `None` when the home team has a bye.
    pub away_team_id: Option<Uuid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResultRecord {
    pub competition_id: Uuid,
    pub round: i16,
    pub slot: i16,
    pub run_version: i32,
    pub home_goals: i32,
    pub away_goals: i32,
    pub home_points: i16,
    pub away_points: i16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerRecord {
    pub id: Uuid,
    pub name: String,
    pub source: Source,
    pub source_id: String,
    pub licence: Licence,
}

impl Db {
    /// All of a league, for its owner or an admin. Reads the primary in one repeatable-read
    /// transaction, so the parts agree with each other and a late replica shows no lineup whose
    /// matchday was put back.
    pub async fn league_data(
        &self,
        account_id: Uuid,
        league_id: Uuid,
    ) -> Result<Result<LeagueData, Refusal>, Error> {
        let mut tx = self.write().begin().await?;
        sqlx::query!("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        let Some(league) = my_league(&mut *tx, account_id, league_id).await? else {
            return Ok(Err(Refusal::NotMember));
        };
        if !league.role.runs_the_league() {
            return Ok(Err(Refusal::NotAllowed));
        }
        let members = members(&mut tx, league_id).await?;
        let seasons = seasons(&mut tx, league_id).await?;
        let league_season_ids: Vec<Uuid> = seasons.iter().map(|season| season.id).collect();
        let rules = rules(&mut tx, &league_season_ids).await?;
        let teams = sqlx::query_as!(
            SeasonTeam,
            "SELECT id, league_season_id, member_id, name, created_at
             FROM teams WHERE league_season_id = ANY($1)
             ORDER BY league_season_id, created_at, id",
            &league_season_ids,
        )
        .fetch_all(&mut *tx)
        .await?;
        let team_ids: Vec<Uuid> = teams.iter().map(|team| team.id).collect();
        let roster = roster(&mut tx, &team_ids).await?;
        let lineups = lineups(&mut tx, &team_ids).await?;
        let runs = runs(&mut tx, &league_season_ids).await?;
        let scores = scores(&mut tx, &league_season_ids).await?;
        let competitions = competitions(&mut tx, &league_season_ids).await?;
        let competition_ids: Vec<Uuid> = competitions
            .iter()
            .map(|season| season.competition.id)
            .collect();
        let rounds = sqlx::query_as!(
            RoundRecord,
            "SELECT competition_id, round, matchday FROM league_competition_rounds
             WHERE competition_id = ANY($1) ORDER BY competition_id, round",
            &competition_ids,
        )
        .fetch_all(&mut *tx)
        .await?;
        let matches = sqlx::query_as!(
            MatchRecord,
            "SELECT competition_id, round, slot, home_team_id, away_team_id
             FROM league_competition_matches
             WHERE competition_id = ANY($1) ORDER BY competition_id, round, slot",
            &competition_ids,
        )
        .fetch_all(&mut *tx)
        .await?;
        let results = sqlx::query_as!(
            ResultRecord,
            "SELECT competition_id, round, slot, run_version, home_goals, away_goals, home_points,
                    away_points
             FROM league_competition_results
             WHERE competition_id = ANY($1) ORDER BY competition_id, round, slot, run_version",
            &competition_ids,
        )
        .fetch_all(&mut *tx)
        .await?;
        let players = players(&mut tx, &team_ids).await?;
        tx.commit().await?;
        Ok(Ok(LeagueData {
            league,
            members,
            seasons,
            rules,
            teams,
            roster,
            lineups,
            runs,
            scores,
            competitions,
            rounds,
            matches,
            results,
            players,
        }))
    }
}

async fn roster(conn: &mut PgConnection, team_ids: &[Uuid]) -> Result<Vec<RosterRecord>, Error> {
    Ok(sqlx::query!(
        r#"SELECT team_id, player_id, role AS "role: Position", price, acquired_at, released_at,
                  refund
           FROM roster_entries WHERE team_id = ANY($1) ORDER BY team_id, acquired_at, id"#,
        team_ids,
    )
    .fetch_all(conn)
    .await?
    .into_iter()
    .map(|row| RosterRecord {
        team_id: row.team_id,
        player_id: row.player_id,
        role: row.role,
        price: row.price,
        acquired_at: row.acquired_at,
        released: row.released_at.zip(row.refund),
    })
    .collect())
}

async fn lineups(conn: &mut PgConnection, team_ids: &[Uuid]) -> Result<Vec<SeasonLineup>, Error> {
    Ok(sqlx::query!(
        "SELECT * FROM lineups WHERE team_id = ANY($1) ORDER BY team_id, matchday, version",
        team_ids,
    )
    .fetch_all(conn)
    .await?
    .into_iter()
    .map(|row| SeasonLineup {
        team_id: row.team_id,
        lineup: LineupVersion {
            matchday: row.matchday,
            version: row.version,
            starters: row.starters,
            bench: row.bench,
            rules_version: row.rules_version,
            late: row.late,
            submitted_by: row.submitted_by,
            submitted_at: row.submitted_at,
        },
    })
    .collect())
}

async fn runs(
    conn: &mut PgConnection,
    league_season_ids: &[Uuid],
) -> Result<Vec<SeasonRun>, Error> {
    Ok(sqlx::query!(
        "SELECT * FROM scoring_runs WHERE league_season_id = ANY($1)
         ORDER BY league_season_id, matchday, version",
        league_season_ids,
    )
    .fetch_all(conn)
    .await?
    .into_iter()
    .map(|row| SeasonRun {
        league_season_id: row.league_season_id,
        matchday: row.matchday,
        run: Run {
            version: row.version,
            set_id: row.set_id,
            rules_version: row.rules_version,
            deadline: row.deadline,
            requested_by: row.requested_by,
            scored_at: row.scored_at,
        },
    })
    .collect())
}

async fn scores(
    conn: &mut PgConnection,
    league_season_ids: &[Uuid],
) -> Result<Vec<TeamRunScore>, Error> {
    Ok(sqlx::query!(
        r#"SELECT scores.league_season_id, scores.matchday, scores.version, scores.team_id,
                  scores.total, scores.home_total, scores.lineup_matchday, scores.lineup_version,
                  scores.fielded AS "fielded: Vec<Option<Uuid>>",
                  scores.fantavoti AS "fantavoti: Vec<Option<i32>>"
           FROM team_scores AS scores JOIN teams ON teams.id = scores.team_id
           WHERE scores.league_season_id = ANY($1)
           ORDER BY scores.league_season_id, scores.matchday, scores.version, teams.created_at,
                    teams.id"#,
        league_season_ids,
    )
    .fetch_all(conn)
    .await?
    .into_iter()
    .map(|row| TeamRunScore {
        league_season_id: row.league_season_id,
        matchday: row.matchday,
        run_version: row.version,
        team_id: row.team_id,
        total: row.total,
        home_total: row.home_total,
        lineup: row.lineup_matchday.zip(row.lineup_version),
        places: row
            .fielded
            .unwrap_or_default()
            .into_iter()
            .zip(row.fantavoti.unwrap_or_default())
            .map(|(player_id, fantavoto)| player_id.zip(fantavoto))
            .collect(),
    })
    .collect())
}

async fn competitions(
    conn: &mut PgConnection,
    league_season_ids: &[Uuid],
) -> Result<Vec<SeasonCompetition>, Error> {
    Ok(sqlx::query!(
        r#"SELECT id, league_season_id, name, format::text AS "format!", created_at,
                  ARRAY(SELECT team_id FROM league_competition_teams
                        WHERE competition_id = league_competitions.id
                        ORDER BY position) AS "team_ids!"
           FROM league_competitions WHERE league_season_id = ANY($1)
           ORDER BY league_season_id, created_at, id"#,
        league_season_ids,
    )
    .fetch_all(conn)
    .await?
    .into_iter()
    .map(|row| SeasonCompetition {
        league_season_id: row.league_season_id,
        competition: LeagueCompetition {
            id: row.id,
            name: row.name,
            format: row.format,
            team_ids: row.team_ids,
            created_at: row.created_at,
        },
    })
    .collect())
}

/// Lineups and scores name only players their team has held.
async fn players(conn: &mut PgConnection, team_ids: &[Uuid]) -> Result<Vec<PlayerRecord>, Error> {
    Ok(sqlx::query_as!(
        PlayerRecord,
        r#"SELECT id, name, source AS "source: Source", source_id, licence AS "licence: Licence"
           FROM players
           WHERE id IN (SELECT player_id FROM roster_entries WHERE team_id = ANY($1))
           ORDER BY source, source_id COLLATE "C""#,
        team_ids,
    )
    .fetch_all(conn)
    .await?)
}

async fn members(
    conn: &mut PgConnection,
    league_id: Uuid,
) -> Result<Vec<LeagueMemberRecord>, Error> {
    Ok(sqlx::query_as!(
        LeagueMemberRecord,
        r#"SELECT id, display_name, role AS "role: Role", joined_at, left_at
               FROM league_members WHERE league_id = $1 ORDER BY joined_at, id"#,
        league_id,
    )
    .fetch_all(conn)
    .await?)
}

async fn seasons(
    conn: &mut PgConnection,
    league_id: Uuid,
) -> Result<Vec<LeagueSeasonRecord>, Error> {
    Ok(sqlx::query_as!(
        LeagueSeasonRecord,
        r#"SELECT league_seasons.id, league_seasons.created_at, seasons.name,
                      seasons.source AS "source: Source", seasons.source_id,
                      seasons.licence AS "licence: Licence",
                      ARRAY(SELECT number FROM matchday_starts AS starts
                            WHERE starts.season_id = seasons.id AND starts.starts_at <= now()
                            ORDER BY number) AS "started!"
               FROM league_seasons JOIN seasons ON seasons.id = league_seasons.season_id
               WHERE league_seasons.league_id = $1
               ORDER BY league_seasons.created_at, league_seasons.id"#,
        league_id,
    )
    .fetch_all(conn)
    .await?)
}

async fn rules(
    conn: &mut PgConnection,
    league_season_ids: &[Uuid],
) -> Result<Vec<RulesRecord>, Error> {
    Ok(sqlx::query_as!(
        RulesRecord,
        r#"SELECT league_season_id, version, effective_from_matchday,
                      document::text AS "document!", created_by, created_at
               FROM league_rules WHERE league_season_id = ANY($1)
               ORDER BY league_season_id, version"#,
        league_season_ids,
    )
    .fetch_all(conn)
    .await?)
}
