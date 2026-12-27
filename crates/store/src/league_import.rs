use std::collections::HashMap;

use sqlx::PgConnection;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::fantavoti::lock_account;
use crate::leagues::my_league;
use crate::{
    Db, Error, LeagueMemberRecord, MatchRecord, MyLeague, Position, ResultRecord, RosterRecord,
    RoundRecord, RulesRecord, SeasonCompetition, SeasonLineup, SeasonRun, SeasonTeam, Source,
    TeamRunScore,
};

/// Postgres walks an array that holds a null from its start for every slice, so the time to insert
/// scores together grows with their square.
const SCORES_AT_ONCE: usize = 1000;

/// A league from a file, as the rows to write. The ids are new, and everything has been checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeagueToImport {
    pub name: String,
    pub created_at: OffsetDateTime,
    pub members: Vec<LeagueMemberRecord>,
    /// The member the importing account becomes, who owns the league.
    pub importer: Uuid,
    pub seasons: Vec<SeasonToImport>,
    pub rules: Vec<RulesRecord>,
    pub teams: Vec<SeasonTeam>,
    pub roster: Vec<RosterRecord>,
    pub lineups: Vec<SeasonLineup>,
    pub runs: Vec<SeasonRun>,
    pub scores: Vec<TeamRunScore>,
    pub competitions: Vec<SeasonCompetition>,
    pub rounds: Vec<RoundRecord>,
    pub matches: Vec<MatchRecord>,
    pub results: Vec<ResultRecord>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeasonToImport {
    pub id: Uuid,
    /// The registry's.
    pub season_id: Uuid,
    pub created_at: OffsetDateTime,
}

/// A season of this server's registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownSeason {
    pub id: Uuid,
    pub matchdays: Vec<i16>,
    /// The matchdays whose first kick-off has passed.
    pub started: Vec<i16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Imported {
    New(MyLeague),
    /// The account imported the same file before and is still in the league.
    Already(MyLeague),
}

impl Db {
    /// The registry season behind each source and source id, in their order.
    pub async fn seasons_named(
        &self,
        entries: &[(Source, &str)],
    ) -> Result<Vec<Option<KnownSeason>>, Error> {
        let (sources, source_ids) = columns(entries);
        Ok(sqlx::query!(
            r#"SELECT seasons.id AS "id?",
                      ARRAY(SELECT number FROM matchdays WHERE season_id = seasons.id
                            ORDER BY number) AS "matchdays!",
                      ARRAY(SELECT number FROM matchday_starts AS starts
                            WHERE starts.season_id = seasons.id AND starts.starts_at <= now()
                            ORDER BY number) AS "started!"
               FROM unnest($1::registry_source[], $2::text[]) WITH ORDINALITY
                    AS entry (source, source_id, nth)
                    LEFT JOIN seasons ON seasons.source = entry.source
                                     AND seasons.source_id = entry.source_id
               ORDER BY entry.nth"#,
            &sources as &[Source],
            &source_ids as &[&str],
        )
        .fetch_all(self.write())
        .await?
        .into_iter()
        .map(|row| {
            row.id.map(|id| KnownSeason {
                id,
                matchdays: row.matchdays,
                started: row.started,
            })
        })
        .collect())
    }

    /// The registry player behind each source and source id, in their order.
    pub async fn players_named(
        &self,
        entries: &[(Source, &str)],
    ) -> Result<Vec<Option<Uuid>>, Error> {
        let (sources, source_ids) = columns(entries);
        Ok(sqlx::query_scalar!(
            r#"SELECT players.id AS "id?"
               FROM unnest($1::registry_source[], $2::text[]) WITH ORDINALITY
                    AS entry (source, source_id, nth)
                    LEFT JOIN players ON players.source = entry.source
                                     AND players.source_id = entry.source_id
               ORDER BY entry.nth"#,
            &sources as &[Source],
            &source_ids as &[&str],
        )
        .fetch_all(self.write())
        .await?)
    }

    /// The league `account_id` made of the file with this SHA-256, while they are in it.
    pub async fn imported_league(
        &self,
        account_id: Uuid,
        file_hash: &[u8; 32],
    ) -> Result<Option<MyLeague>, Error> {
        imported_league(&mut *self.write().acquire().await?, account_id, file_hash).await
    }

    /// Writes the whole league or nothing, owned by `account_id`. `None` when the account no
    /// longer exists. Holds only the account and rows nobody else can see.
    pub async fn import_league(
        &self,
        account_id: Uuid,
        file_hash: &[u8; 32],
        league: LeagueToImport,
    ) -> Result<Option<Imported>, Error> {
        let mut tx = self.write().begin().await?;
        // A request that times out leaves its statement running, with the account locked.
        sqlx::query!("SET LOCAL statement_timeout = '10s'")
            .execute(&mut *tx)
            .await?;
        if !lock_account(&mut tx, account_id).await? {
            return Ok(None);
        }
        if let Some(league) = imported_league(&mut tx, account_id, file_hash).await? {
            return Ok(Some(Imported::Already(league)));
        }
        // They handed over the league they made of it before and left, so this one is theirs.
        sqlx::query!(
            "UPDATE league_imports SET account_id = NULL WHERE account_id = $1 AND file_hash = $2",
            account_id,
            file_hash,
        )
        .execute(&mut *tx)
        .await?;
        let league_id = sqlx::query_scalar!(
            "INSERT INTO leagues (name, created_at) VALUES ($1, $2) RETURNING id",
            league.name,
            league.created_at,
        )
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query!(
            "INSERT INTO league_imports (league_id, account_id, file_hash) VALUES ($1, $2, $3)",
            league_id,
            account_id,
            file_hash,
        )
        .execute(&mut *tx)
        .await?;
        let season_of: HashMap<Uuid, Uuid> = league
            .teams
            .iter()
            .map(|team| (team.id, team.league_season_id))
            .collect();
        add_members(
            &mut tx,
            league_id,
            account_id,
            league.importer,
            &league.members,
        )
        .await?;
        add_seasons(&mut tx, league_id, &league.seasons).await?;
        add_rules(&mut tx, &league.rules).await?;
        add_teams(&mut tx, &league.teams).await?;
        add_roster(&mut tx, &season_of, &league.roster).await?;
        add_lineups(&mut tx, &league.lineups).await?;
        add_runs(&mut tx, &league.runs).await?;
        for scores in league.scores.chunks(SCORES_AT_ONCE) {
            add_scores(&mut tx, scores).await?;
        }
        add_standings(&mut tx, league_id).await?;
        add_competitions(&mut tx, &league.competitions).await?;
        add_rounds(&mut tx, &league.rounds).await?;
        add_matches(&mut tx, &league.matches).await?;
        add_results(&mut tx, &league.results).await?;
        let imported = my_league(&mut *tx, account_id, league_id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;
        tx.commit().await?;
        Ok(Some(Imported::New(imported)))
    }
}

fn columns<'a>(entries: &[(Source, &'a str)]) -> (Vec<Source>, Vec<&'a str>) {
    entries.iter().copied().unzip()
}

async fn imported_league(
    conn: &mut PgConnection,
    account_id: Uuid,
    file_hash: &[u8; 32],
) -> Result<Option<MyLeague>, Error> {
    let Some(league_id) = sqlx::query_scalar!(
        "SELECT league_id FROM league_imports WHERE account_id = $1 AND file_hash = $2",
        account_id,
        file_hash,
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(None);
    };
    my_league(conn, account_id, league_id).await
}

async fn add_members(
    conn: &mut PgConnection,
    league_id: Uuid,
    account_id: Uuid,
    importer: Uuid,
    members: &[LeagueMemberRecord],
) -> Result<(), Error> {
    let ids: Vec<Uuid> = members.iter().map(|member| member.id).collect();
    let names: Vec<&str> = members.iter().map(|m| m.display_name.as_str()).collect();
    let joined_at: Vec<OffsetDateTime> = members.iter().map(|member| member.joined_at).collect();
    let left_at: Vec<Option<OffsetDateTime>> = members.iter().map(|m| m.left_at).collect();
    sqlx::query!(
        "INSERT INTO league_members (id, league_id, account_id, display_name, role, joined_at,
                                     left_at)
         SELECT id, $1, CASE WHEN id = $3 THEN $2::uuid END, name,
                CASE WHEN id = $3 THEN 'owner'::league_role ELSE 'member' END, joined_at, left_at
         FROM unnest($4::uuid[], $5::text[], $6::timestamptz[], $7::timestamptz[])
              AS member (id, name, joined_at, left_at)",
        league_id,
        account_id,
        importer,
        &ids,
        &names as &[&str],
        &joined_at,
        &left_at as &[Option<OffsetDateTime>],
    )
    .execute(conn)
    .await?;
    Ok(())
}

async fn add_seasons(
    conn: &mut PgConnection,
    league_id: Uuid,
    seasons: &[SeasonToImport],
) -> Result<(), Error> {
    let ids: Vec<Uuid> = seasons.iter().map(|season| season.id).collect();
    let season_ids: Vec<Uuid> = seasons.iter().map(|season| season.season_id).collect();
    let created_at: Vec<OffsetDateTime> = seasons.iter().map(|season| season.created_at).collect();
    sqlx::query!(
        "INSERT INTO league_seasons (id, league_id, season_id, created_at)
         SELECT id, $1, season_id, created_at
         FROM unnest($2::uuid[], $3::uuid[], $4::timestamptz[])
              AS season (id, season_id, created_at)",
        league_id,
        &ids,
        &season_ids,
        &created_at,
    )
    .execute(conn)
    .await?;
    Ok(())
}

async fn add_rules(conn: &mut PgConnection, rules: &[RulesRecord]) -> Result<(), Error> {
    let seasons: Vec<Uuid> = rules.iter().map(|rules| rules.league_season_id).collect();
    let versions: Vec<i32> = rules.iter().map(|rules| rules.version).collect();
    let matchdays: Vec<i16> = rules.iter().map(|r| r.effective_from_matchday).collect();
    let documents: Vec<&str> = rules.iter().map(|rules| rules.document.as_str()).collect();
    let created_by: Vec<Uuid> = rules.iter().map(|rules| rules.created_by).collect();
    let created_at: Vec<OffsetDateTime> = rules.iter().map(|rules| rules.created_at).collect();
    sqlx::query!(
        "INSERT INTO league_rules (league_season_id, version, effective_from_matchday,
                                   schema_version, document, created_by, created_at)
         SELECT league_season_id, version, effective_from_matchday,
                (document::json ->> 'schema_version')::smallint, document::jsonb, created_by,
                created_at
         FROM unnest($1::uuid[], $2::integer[], $3::smallint[], $4::text[], $5::uuid[],
                     $6::timestamptz[])
              AS rules (league_season_id, version, effective_from_matchday, document, created_by,
                        created_at)",
        &seasons,
        &versions,
        &matchdays,
        &documents as &[&str],
        &created_by,
        &created_at,
    )
    .execute(conn)
    .await?;
    Ok(())
}

async fn add_teams(conn: &mut PgConnection, teams: &[SeasonTeam]) -> Result<(), Error> {
    let ids: Vec<Uuid> = teams.iter().map(|team| team.id).collect();
    let seasons: Vec<Uuid> = teams.iter().map(|team| team.league_season_id).collect();
    let members: Vec<Uuid> = teams.iter().map(|team| team.member_id).collect();
    let names: Vec<&str> = teams.iter().map(|team| team.name.as_str()).collect();
    let created_at: Vec<OffsetDateTime> = teams.iter().map(|team| team.created_at).collect();
    sqlx::query!(
        "INSERT INTO teams (id, league_season_id, member_id, name, created_at)
         SELECT * FROM unnest($1::uuid[], $2::uuid[], $3::uuid[], $4::text[], $5::timestamptz[])",
        &ids,
        &seasons,
        &members,
        &names as &[&str],
        &created_at,
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Entries are numbered in the order given, which is the order of those bought at the same time.
async fn add_roster(
    conn: &mut PgConnection,
    season_of: &HashMap<Uuid, Uuid>,
    roster: &[RosterRecord],
) -> Result<(), Error> {
    let teams: Vec<Uuid> = roster.iter().map(|entry| entry.team_id).collect();
    let seasons: Vec<Option<Uuid>> = teams.iter().map(|t| season_of.get(t).copied()).collect();
    let players: Vec<Uuid> = roster.iter().map(|entry| entry.player_id).collect();
    let roles: Vec<Position> = roster.iter().map(|entry| entry.role).collect();
    let prices: Vec<i32> = roster.iter().map(|entry| entry.price).collect();
    let acquired_at: Vec<OffsetDateTime> = roster.iter().map(|entry| entry.acquired_at).collect();
    let (released_at, refunds): (Vec<Option<OffsetDateTime>>, Vec<Option<i32>>) =
        roster.iter().map(|entry| entry.released.unzip()).unzip();
    sqlx::query!(
        "INSERT INTO roster_entries (team_id, league_season_id, player_id, role, price, acquired_at,
                                     released_at, refund)
         SELECT * FROM unnest($1::uuid[], $2::uuid[], $3::uuid[], $4::player_position[],
                              $5::integer[], $6::timestamptz[], $7::timestamptz[], $8::integer[])",
        &teams,
        &seasons as &[Option<Uuid>],
        &players,
        &roles as &[Position],
        &prices,
        &acquired_at,
        &released_at as &[Option<OffsetDateTime>],
        &refunds as &[Option<i32>],
    )
    .execute(conn)
    .await?;
    Ok(())
}

fn length<T>(items: &[T]) -> i32 {
    i32::try_from(items.len()).unwrap_or(i32::MAX)
}

/// Postgres has no arrays of arrays of different lengths, so each lineup is a slice of everyone's,
/// which ends where the running sum says, as places are in [`add_scores`].
async fn add_lineups(conn: &mut PgConnection, lineups: &[SeasonLineup]) -> Result<(), Error> {
    let teams: Vec<Uuid> = lineups.iter().map(|lineup| lineup.team_id).collect();
    let lineups: Vec<_> = lineups.iter().map(|lineup| &lineup.lineup).collect();
    let matchdays: Vec<i16> = lineups.iter().map(|lineup| lineup.matchday).collect();
    let versions: Vec<i32> = lineups.iter().map(|lineup| lineup.version).collect();
    let starting: Vec<i32> = lineups.iter().map(|l| length(&l.starters)).collect();
    let benched: Vec<i32> = lineups.iter().map(|l| length(&l.bench)).collect();
    let starters: Vec<Uuid> = lineups.iter().flat_map(|l| &l.starters).copied().collect();
    let bench: Vec<Uuid> = lineups.iter().flat_map(|l| &l.bench).copied().collect();
    let rules_versions: Vec<i32> = lineups.iter().map(|lineup| lineup.rules_version).collect();
    let late: Vec<bool> = lineups.iter().map(|lineup| lineup.late).collect();
    let submitted_by: Vec<Uuid> = lineups.iter().map(|lineup| lineup.submitted_by).collect();
    let submitted_at: Vec<OffsetDateTime> = lineups.iter().map(|l| l.submitted_at).collect();
    sqlx::query!(
        "INSERT INTO lineups (team_id, matchday, version, starters, bench, rules_version, late,
                              submitted_by, submitted_at)
         SELECT team_id, matchday, version,
                ($10::uuid[])[starters_end - starting + 1 : starters_end],
                ($11::uuid[])[bench_end - benched + 1 : bench_end],
                rules_version, late, submitted_by, submitted_at
         FROM (SELECT *, sum(starting) OVER (ORDER BY nth)::integer AS starters_end,
                      sum(benched) OVER (ORDER BY nth)::integer AS bench_end
               FROM unnest($1::uuid[], $2::smallint[], $3::integer[], $4::integer[], $5::integer[],
                           $6::integer[], $7::boolean[], $8::uuid[], $9::timestamptz[])
                    WITH ORDINALITY
                    AS lineup (team_id, matchday, version, starting, benched, rules_version, late,
                               submitted_by, submitted_at, nth)) AS lineup",
        &teams,
        &matchdays,
        &versions,
        &starting,
        &benched,
        &rules_versions,
        &late,
        &submitted_by,
        &submitted_at,
        &starters,
        &bench,
    )
    .execute(conn)
    .await?;
    Ok(())
}

async fn add_runs(conn: &mut PgConnection, runs: &[SeasonRun]) -> Result<(), Error> {
    let seasons: Vec<Uuid> = runs.iter().map(|run| run.league_season_id).collect();
    let matchdays: Vec<i16> = runs.iter().map(|run| run.matchday).collect();
    let versions: Vec<i32> = runs.iter().map(|run| run.run.version).collect();
    let sets: Vec<Option<Uuid>> = runs.iter().map(|run| run.run.set_id).collect();
    let rules_versions: Vec<i32> = runs.iter().map(|run| run.run.rules_version).collect();
    let deadlines: Vec<OffsetDateTime> = runs.iter().map(|run| run.run.deadline).collect();
    let requested_by: Vec<Option<Uuid>> = runs.iter().map(|run| run.run.requested_by).collect();
    let scored_at: Vec<OffsetDateTime> = runs.iter().map(|run| run.run.scored_at).collect();
    sqlx::query!(
        "INSERT INTO scoring_runs (league_season_id, matchday, version, set_id, rules_version,
                                   deadline, requested_by, scored_at)
         SELECT * FROM unnest($1::uuid[], $2::smallint[], $3::integer[], $4::uuid[], $5::integer[],
                              $6::timestamptz[], $7::uuid[], $8::timestamptz[])",
        &seasons,
        &matchdays,
        &versions,
        &sets as &[Option<Uuid>],
        &rules_versions,
        &deadlines,
        &requested_by as &[Option<Uuid>],
        &scored_at,
    )
    .execute(conn)
    .await?;
    Ok(())
}

async fn add_scores(conn: &mut PgConnection, scores: &[TeamRunScore]) -> Result<(), Error> {
    let seasons: Vec<Uuid> = scores.iter().map(|score| score.league_season_id).collect();
    let matchdays: Vec<i16> = scores.iter().map(|score| score.matchday).collect();
    let versions: Vec<i32> = scores.iter().map(|score| score.run_version).collect();
    let teams: Vec<Uuid> = scores.iter().map(|score| score.team_id).collect();
    let totals: Vec<i64> = scores.iter().map(|score| score.total).collect();
    let home_totals: Vec<Option<i64>> = scores.iter().map(|score| score.home_total).collect();
    let (lineup_matchdays, lineup_versions): (Vec<Option<i16>>, Vec<Option<i32>>) =
        scores.iter().map(|score| score.lineup.unzip()).unzip();
    let places: Vec<i32> = scores.iter().map(|score| length(&score.places)).collect();
    let (fielded, fantavoti): (Vec<Option<Uuid>>, Vec<Option<i32>>) = scores
        .iter()
        .flat_map(|score| &score.places)
        .map(|place| place.unzip())
        .unzip();
    sqlx::query!(
        "INSERT INTO team_scores (league_season_id, matchday, version, team_id, lineup_matchday,
                                  lineup_version, fielded, fantavoti, total, home_total)
         SELECT league_season_id, matchday, version, team_id, lineup_matchday, lineup_version,
                CASE WHEN lineup_version IS NOT NULL
                     THEN ($10::uuid[])[upto - places + 1 : upto] END,
                CASE WHEN lineup_version IS NOT NULL
                     THEN ($11::integer[])[upto - places + 1 : upto] END,
                total, home_total
         FROM (SELECT *, sum(places) OVER (ORDER BY nth)::integer AS upto
               FROM unnest($1::uuid[], $2::smallint[], $3::integer[], $4::uuid[], $5::smallint[],
                           $6::integer[], $7::integer[], $8::bigint[], $9::bigint[])
                    WITH ORDINALITY
                    AS score (league_season_id, matchday, version, team_id, lineup_matchday,
                              lineup_version, places, total, home_total, nth)) AS score",
        &seasons,
        &matchdays,
        &versions,
        &teams,
        &lineup_matchdays as &[Option<i16>],
        &lineup_versions as &[Option<i32>],
        &places,
        &totals,
        &home_totals as &[Option<i64>],
        &fielded as &[Option<Uuid>],
        &fantavoti as &[Option<i32>],
    )
    .execute(conn)
    .await?;
    Ok(())
}

async fn add_standings(conn: &mut PgConnection, league_id: Uuid) -> Result<(), Error> {
    sqlx::query!(
        "INSERT INTO standings (league_season_id, team_id, total, matchdays)
         SELECT league_season_id, scores.team_id, sum(scores.total), count(*)
         FROM (SELECT DISTINCT ON (league_season_id, matchday) league_season_id, matchday, version
               FROM scoring_runs
               WHERE league_season_id IN (SELECT id FROM league_seasons WHERE league_id = $1)
               ORDER BY league_season_id, matchday, version DESC) AS newest
              JOIN team_scores AS scores USING (league_season_id, matchday, version)
         GROUP BY league_season_id, scores.team_id",
        league_id,
    )
    .execute(conn)
    .await?;
    Ok(())
}

async fn add_competitions(
    conn: &mut PgConnection,
    competitions: &[SeasonCompetition],
) -> Result<(), Error> {
    let seasons: Vec<Uuid> = competitions.iter().map(|c| c.league_season_id).collect();
    let competitions: Vec<_> = competitions.iter().map(|c| &c.competition).collect();
    let ids: Vec<Uuid> = competitions.iter().map(|c| c.id).collect();
    let names: Vec<&str> = competitions.iter().map(|c| c.name.as_str()).collect();
    let formats: Vec<&str> = competitions.iter().map(|c| c.format.as_str()).collect();
    let created_at: Vec<OffsetDateTime> = competitions.iter().map(|c| c.created_at).collect();
    sqlx::query!(
        "INSERT INTO league_competitions (id, league_season_id, name, format, created_at)
         SELECT id, league_season_id, name, format::jsonb, created_at
         FROM unnest($1::uuid[], $2::uuid[], $3::text[], $4::text[], $5::timestamptz[])
              AS competition (id, league_season_id, name, format, created_at)",
        &ids,
        &seasons,
        &names as &[&str],
        &formats as &[&str],
        &created_at,
    )
    .execute(&mut *conn)
    .await?;
    let (competition_ids, team_ids): (Vec<Uuid>, Vec<Uuid>) = competitions
        .iter()
        .flat_map(|c| c.team_ids.iter().map(|team_id| (c.id, *team_id)))
        .unzip();
    sqlx::query!(
        "INSERT INTO league_competition_teams (competition_id, team_id, position)
         SELECT competition_id, team_id, row_number() OVER (PARTITION BY competition_id ORDER BY nth)
         FROM unnest($1::uuid[], $2::uuid[]) WITH ORDINALITY AS team (competition_id, team_id, nth)",
        &competition_ids,
        &team_ids,
    )
    .execute(conn)
    .await?;
    Ok(())
}

async fn add_rounds(conn: &mut PgConnection, rounds: &[RoundRecord]) -> Result<(), Error> {
    let competitions: Vec<Uuid> = rounds.iter().map(|round| round.competition_id).collect();
    let numbers: Vec<i16> = rounds.iter().map(|round| round.round).collect();
    let matchdays: Vec<i16> = rounds.iter().map(|round| round.matchday).collect();
    sqlx::query!(
        "INSERT INTO league_competition_rounds (competition_id, round, matchday)
         SELECT * FROM unnest($1::uuid[], $2::smallint[], $3::smallint[])",
        &competitions,
        &numbers,
        &matchdays,
    )
    .execute(conn)
    .await?;
    Ok(())
}

async fn add_matches(conn: &mut PgConnection, matches: &[MatchRecord]) -> Result<(), Error> {
    let competitions: Vec<Uuid> = matches.iter().map(|m| m.competition_id).collect();
    let rounds: Vec<i16> = matches.iter().map(|m| m.round).collect();
    let slots: Vec<i16> = matches.iter().map(|m| m.slot).collect();
    let home: Vec<Uuid> = matches.iter().map(|m| m.home_team_id).collect();
    let away: Vec<Option<Uuid>> = matches.iter().map(|m| m.away_team_id).collect();
    sqlx::query!(
        "INSERT INTO league_competition_matches (competition_id, round, slot, home_team_id,
                                                 away_team_id)
         SELECT * FROM unnest($1::uuid[], $2::smallint[], $3::smallint[], $4::uuid[], $5::uuid[])",
        &competitions,
        &rounds,
        &slots,
        &home,
        &away as &[Option<Uuid>],
    )
    .execute(conn)
    .await?;
    Ok(())
}

async fn add_results(conn: &mut PgConnection, results: &[ResultRecord]) -> Result<(), Error> {
    let competitions: Vec<Uuid> = results.iter().map(|r| r.competition_id).collect();
    let rounds: Vec<i16> = results.iter().map(|result| result.round).collect();
    let slots: Vec<i16> = results.iter().map(|result| result.slot).collect();
    let runs: Vec<i32> = results.iter().map(|result| result.run_version).collect();
    let home_goals: Vec<i32> = results.iter().map(|result| result.home_goals).collect();
    let away_goals: Vec<i32> = results.iter().map(|result| result.away_goals).collect();
    let home_points: Vec<i16> = results.iter().map(|result| result.home_points).collect();
    let away_points: Vec<i16> = results.iter().map(|result| result.away_points).collect();
    sqlx::query!(
        "INSERT INTO league_competition_results (competition_id, round, slot, run_version,
                                                 home_goals, away_goals, home_points, away_points)
         SELECT * FROM unnest($1::uuid[], $2::smallint[], $3::smallint[], $4::integer[],
                              $5::integer[], $6::integer[], $7::smallint[], $8::smallint[])",
        &competitions,
        &rounds,
        &slots,
        &runs,
        &home_goals,
        &away_goals,
        &home_points,
        &away_points,
    )
    .execute(conn)
    .await?;
    Ok(())
}
