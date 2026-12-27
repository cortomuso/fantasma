//! The league file: a whole league in an open format, version 1. The types write the file, read
//! it and make its JSON Schema, so a field is documented where it is declared.

pub(crate) mod import;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::Hash;
use std::sync::LazyLock;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use fantasma_domain::{Format, Rules};
use fantasma_store::{
    LeagueData, LeagueMemberRecord, LeagueSeasonRecord, MatchRecord, PlayerRecord, ResultRecord,
    RosterRecord, RoundRecord, RulesRecord, SeasonCompetition, SeasonLineup, SeasonRun, SeasonTeam,
    TeamRunScore,
};
use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use time::OffsetDateTime;
use utoipa::{PartialSchema, ToSchema};
use uuid::Uuid;

use crate::auth::NO_STORE;
use crate::competitions::stored;
use crate::document::AnyObject;
use crate::leagues::{READ, Role, database, id, refused};
use crate::lineups::Viewer;
use crate::oidc::bearer_account;
use crate::registry::{Position, licence_name, source_name};
use crate::teams::rules;
use crate::{AppState, Problem, SPEC_CACHE_CONTROL, cached, etag};

/// Several times the longest a `Format` can be, however it is indented.
const MAX_FORMAT_BYTES: usize = 8 * 1024;

/// A fantacalcio league and its whole history, to keep, read or move to another server. Ids mean
/// something only inside the file. Points and totals are integers, in hundredths. Fields this
/// schema does not name are refused.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LeagueFile {
    format: FileFormat,
    /// Rises with every new field.
    #[schema(value_type = i32, minimum = 1, maximum = 1)]
    version: Version1,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    exported_at: OffsetDateTime,
    /// The server that says it wrote the file. Anyone can edit a file, so this proves nothing.
    #[schema(example = "https://fantasma.example")]
    exported_from: String,
    league: FileLeague,
    /// Everyone who was ever in the league, in the order they joined.
    members: Vec<FileMember>,
    /// Every player the rosters name, with where their entry in the football registry is from.
    players: Vec<FilePlayer>,
    /// Oldest first.
    seasons: Vec<FileSeason>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub enum FileFormat {
    #[serde(rename = "fantasma.league")]
    League,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(try_from = "i32", into = "i32")]
struct Version1;

impl TryFrom<i32> for Version1 {
    type Error = String;

    fn try_from(version: i32) -> Result<Self, String> {
        if version == 1 {
            Ok(Self)
        } else {
            Err(format!("version {version} is not supported, only 1 is"))
        }
    }
}

impl From<Version1> for i32 {
    fn from(_: Version1) -> Self {
        1
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileLeague {
    name: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
}

/// Someone who is or was in the league. Nothing here says which account they had.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileMember {
    #[schema(example = "m1")]
    id: String,
    /// "Deleted user" when their account was deleted before the export.
    name: String,
    role: Role,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    joined_at: OffsetDateTime,
    /// Absent while they are in the league.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = DateTime)]
    left_at: Option<OffsetDateTime>,
}

/// A player as the football registry knows them. `source` and `source_id` name them on every
/// server.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FilePlayer {
    #[schema(example = "p1")]
    id: String,
    #[schema(example = "wikidata")]
    source: String,
    #[schema(example = "Q20010812")]
    source_id: String,
    /// The licence the source publishes the entry under.
    #[schema(example = "CC0-1.0")]
    licence: String,
    name: String,
}

/// A championship season the league plays. `source` and `source_id` name it on every server.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileSeason {
    #[schema(example = "wikidata")]
    source: String,
    source_id: String,
    /// The licence the source publishes the entry under.
    #[schema(example = "CC0-1.0")]
    licence: String,
    name: String,
    /// When the league took it on.
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
    /// Every version, oldest first.
    rules: Vec<FileRules>,
    /// Oldest first.
    teams: Vec<FileTeam>,
    /// Every time a matchday was scored, by matchday and version.
    runs: Vec<FileRun>,
    /// Oldest first.
    competitions: Vec<FileCompetition>,
    /// What the member who exported the file could not see yet. Its lineups are left out of the
    /// teams, and out of the scores when the matchday was scored before its kick-off was put
    /// back.
    withheld_lineups: BTreeSet<WithheldLineup>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRules {
    #[schema(minimum = 1)]
    version: i32,
    /// They hold from this matchday until the one a later version starts from.
    #[schema(minimum = 1)]
    effective_from_matchday: i16,
    /// The member who published them.
    #[schema(example = "m1")]
    created_by: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
    /// It has a `schema_version` of its own.
    document: Rules,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileTeam {
    #[schema(example = "s1t1")]
    id: String,
    /// Who plays it.
    #[schema(example = "m1")]
    member: String,
    name: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
    /// Everyone the team ever held, in the order it got them.
    roster: Vec<FileRosterEntry>,
    /// Every version, by matchday.
    lineups: Vec<FileLineup>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRosterEntry {
    #[schema(example = "p1")]
    player: String,
    /// The player's role when they joined the team.
    role: Position,
    /// Credits paid.
    #[schema(minimum = 1)]
    price: i32,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    acquired_at: OffsetDateTime,
    /// Absent while the team holds the player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    released: Option<FileRelease>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRelease {
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    at: OffsetDateTime,
    /// Credits the team got back, at most the price.
    #[schema(minimum = 0)]
    refund: i32,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileLineup {
    #[schema(minimum = 1)]
    matchday: i16,
    /// Counts the lineups the team submitted for that matchday.
    #[schema(minimum = 1)]
    version: i32,
    #[schema(example = json!(["p1", "p2"]))]
    starters: Vec<String>,
    /// In the order they come on.
    #[schema(example = json!(["p3"]))]
    bench: Vec<String>,
    /// The rules it was checked under.
    rules_version: i32,
    /// Whether it was submitted once its matchday had started.
    late: bool,
    /// The team's member, or the owner or an admin in their place.
    #[schema(example = "m1")]
    submitted_by: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    submitted_at: OffsetDateTime,
}

/// A matchday scored once. The newest version counts.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRun {
    #[schema(minimum = 1)]
    matchday: i16,
    #[schema(minimum = 1)]
    version: i32,
    rules_version: i32,
    /// When the matchday started, as known when it was scored.
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    deadline: OffsetDateTime,
    /// The member who asked for it; absent when nobody had to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = "m1")]
    requested_by: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    scored_at: OffsetDateTime,
    /// One for each team there was.
    scores: Vec<FileScore>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileScore {
    #[schema(example = "s1t1")]
    team: String,
    total: i64,
    /// The total of the team when at home; absent when no match needed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    home_total: Option<i64>,
    /// Absent when none counted, or when `withheld_lineups` has the team and the matchday.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lineup: Option<FileScoredLineup>,
}

/// The lineup a team was scored with.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileScoredLineup {
    /// The matchday it was submitted for, earlier than the scored one when it was carried over.
    #[schema(minimum = 1)]
    matchday: i16,
    #[schema(minimum = 1)]
    version: i32,
    /// Who counted in the place of each starter, in the lineup's order; null where nobody did.
    places: Vec<Option<FilePlace>>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FilePlace {
    /// The starter, or who came on from the bench.
    #[schema(example = "p1")]
    player: String,
    #[schema(example = 650)]
    points: i32,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileCompetition {
    name: String,
    #[serde(deserialize_with = "format_of_few_bytes")]
    format: Format,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    created_at: OffsetDateTime,
    /// Who takes part, in draw order, which for a cup is the seed order.
    #[schema(example = json!(["s1t1", "s1t2"]))]
    teams: Vec<String>,
    rounds: Vec<FileRound>,
}

/// serde keeps a tagged value whole, in many times its bytes, before it reads the variant.
fn format_of_few_bytes<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Format, D::Error> {
    let json = Box::<RawValue>::deserialize(deserializer)?;
    let json = json.get();
    if json.len() > MAX_FORMAT_BYTES {
        return Err(D::Error::custom(format!(
            "the format of a competition has at most {MAX_FORMAT_BYTES} bytes"
        )));
    }
    serde_json::from_str(json).map_err(|error| D::Error::custom(format!("format: {error}")))
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRound {
    #[schema(minimum = 1)]
    round: i16,
    #[schema(minimum = 1)]
    matchday: i16,
    /// None in a competition without matches, and in a round of a cup nobody has reached.
    matches: Vec<FileMatch>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileMatch {
    /// Its place in the round.
    #[schema(minimum = 1)]
    slot: i16,
    #[schema(example = "s1t1")]
    home: String,
    /// Absent when the home team has a bye.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = "s1t2")]
    away: Option<String>,
    /// One for each run of the matchday that gave one, oldest first.
    results: Vec<FileResult>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileResult {
    #[schema(minimum = 1)]
    run_version: i32,
    #[schema(minimum = 0)]
    home_goals: i32,
    #[schema(minimum = 0)]
    away_goals: i32,
    /// Table points, which a knockout does not use.
    #[schema(minimum = 0)]
    home_points: i16,
    #[schema(minimum = 0)]
    away_points: i16,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WithheldLineup {
    #[schema(example = "s1t1")]
    team: String,
    #[schema(minimum = 1)]
    matchday: i16,
}

fn unknown(id: Uuid) -> Response {
    tracing::error!(%id, "a league names a row it does not have");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

/// What each id of the server is called in the file.
struct Ids(HashMap<Uuid, String>);

impl Ids {
    fn new(prefix: &str, ids: impl Iterator<Item = Uuid>) -> Self {
        Self(
            ids.zip(1..)
                .map(|(id, n)| (id, format!("{prefix}{n}")))
                .collect(),
        )
    }

    fn of(&self, id: Uuid) -> Result<String, Response> {
        self.0.get(&id).cloned().ok_or_else(|| unknown(id))
    }

    fn all(&self, ids: &[Uuid]) -> Result<Vec<String>, Response> {
        ids.iter().map(|id| self.of(*id)).collect()
    }
}

/// The rows under each parent, in the order they had.
struct Children<K, T>(HashMap<K, Vec<T>>);

impl<K: Eq + Hash, T> Children<K, T> {
    fn new(rows: Vec<T>, parent: impl Fn(&T) -> K) -> Self {
        let mut children: HashMap<K, Vec<T>> = HashMap::new();
        for row in rows {
            children.entry(parent(&row)).or_default().push(row);
        }
        Self(children)
    }

    fn take(&mut self, parent: &K) -> Vec<T> {
        self.0.remove(parent).unwrap_or_default()
    }
}

/// The lineups of a league season as the member who exports it sees them.
struct Sight {
    viewer: Viewer,
    started: Vec<i16>,
    /// Rules documents by version.
    documents: HashMap<i32, String>,
    withheld: BTreeSet<WithheldLineup>,
}

impl Sight {
    /// Whether the file may show the lineup of `team` that counts for `matchday`, submitted for
    /// `submitted_for`. When it may not, it says so.
    fn shows(
        &mut self,
        team: &str,
        played_by: Uuid,
        rules_version: i32,
        submitted_for: i16,
        matchday: i16,
    ) -> Result<bool, Response> {
        let document = self
            .documents
            .get(&rules_version)
            .map_or("", String::as_str);
        let started = [submitted_for, matchday]
            .iter()
            .all(|matchday| self.started.contains(matchday));
        let shows = self
            .viewer
            .sees(played_by, rules_version, document, started)?;
        if !shows {
            self.withheld.insert(WithheldLineup {
                team: team.to_owned(),
                matchday,
            });
        }
        Ok(shows)
    }
}

/// The rows of a league still to be written, and the ids that hold in the whole file.
struct Writer {
    caller: Uuid,
    members: Ids,
    players: Ids,
    rules: Children<Uuid, RulesRecord>,
    teams: Children<Uuid, SeasonTeam>,
    roster: Children<Uuid, RosterRecord>,
    lineups: Children<Uuid, SeasonLineup>,
    runs: Children<Uuid, SeasonRun>,
    scores: Children<(Uuid, i16, i32), TeamRunScore>,
    competitions: Children<Uuid, SeasonCompetition>,
    rounds: Children<Uuid, RoundRecord>,
    matches: Children<(Uuid, i16), MatchRecord>,
    results: Children<(Uuid, i16, i16), ResultRecord>,
}

/// A team as the scores of its league season refer to it.
struct ScoredTeam {
    id: String,
    played_by: Uuid,
    /// The rules each lineup was checked under, by matchday and version.
    lineups: HashMap<(i16, i32), i32>,
}

impl LeagueFile {
    /// The league as `data.league`'s member sees it.
    fn new(data: LeagueData, exported_from: &str) -> Result<Self, Response> {
        let mut writer = Writer {
            caller: data.league.member_id,
            members: Ids::new("m", data.members.iter().map(|member| member.id)),
            players: Ids::new("p", data.players.iter().map(|player| player.id)),
            rules: Children::new(data.rules, |rules| rules.league_season_id),
            teams: Children::new(data.teams, |team| team.league_season_id),
            roster: Children::new(data.roster, |entry| entry.team_id),
            lineups: Children::new(data.lineups, |lineup| lineup.team_id),
            runs: Children::new(data.runs, |run| run.league_season_id),
            scores: Children::new(data.scores, |score| {
                (score.league_season_id, score.matchday, score.run_version)
            }),
            competitions: Children::new(data.competitions, |season| season.league_season_id),
            rounds: Children::new(data.rounds, |round| round.competition_id),
            matches: Children::new(data.matches, |pair| (pair.competition_id, pair.round)),
            results: Children::new(data.results, |result| {
                (result.competition_id, result.round, result.slot)
            }),
        };
        Ok(Self {
            format: FileFormat::League,
            version: Version1,
            exported_at: OffsetDateTime::now_utc(),
            exported_from: exported_from.to_owned(),
            league: FileLeague {
                name: data.league.name,
                created_at: data.league.created_at,
            },
            seasons: (1..)
                .zip(data.seasons)
                .map(|(n, season)| writer.season(n, season))
                .collect::<Result<_, _>>()?,
            members: data
                .members
                .into_iter()
                .map(|member| writer.member(member))
                .collect::<Result<_, _>>()?,
            players: data
                .players
                .into_iter()
                .map(|player| writer.player(player))
                .collect::<Result<_, _>>()?,
        })
    }
}

impl Writer {
    fn member(&self, member: LeagueMemberRecord) -> Result<FileMember, Response> {
        Ok(FileMember {
            id: self.members.of(member.id)?,
            name: member.display_name,
            role: member.role.into(),
            joined_at: member.joined_at,
            left_at: member.left_at,
        })
    }

    fn player(&self, player: PlayerRecord) -> Result<FilePlayer, Response> {
        Ok(FilePlayer {
            id: self.players.of(player.id)?,
            source: source_name(player.source).to_owned(),
            source_id: player.source_id,
            licence: licence_name(player.licence).to_owned(),
            name: player.name,
        })
    }

    /// The `n`th season of the league.
    fn season(&mut self, n: usize, season: LeagueSeasonRecord) -> Result<FileSeason, Response> {
        let versions = self.rules.take(&season.id);
        let mut sight = Sight {
            viewer: Viewer::new(self.caller),
            started: season.started,
            documents: versions
                .iter()
                .map(|rules| (rules.version, rules.document.clone()))
                .collect(),
            withheld: BTreeSet::new(),
        };
        let team_rows = self.teams.take(&season.id);
        let ids = Ids::new(&format!("s{n}t"), team_rows.iter().map(|team| team.id));
        let mut scored = HashMap::new();
        let mut teams = Vec::new();
        for team in team_rows {
            let lineups = self.lineups.take(&team.id);
            let known = ScoredTeam {
                id: ids.of(team.id)?,
                played_by: team.member_id,
                lineups: lineups
                    .iter()
                    .map(|SeasonLineup { lineup, .. }| {
                        ((lineup.matchday, lineup.version), lineup.rules_version)
                    })
                    .collect(),
            };
            teams.push(FileTeam {
                id: known.id.clone(),
                member: self.members.of(team.member_id)?,
                name: team.name,
                created_at: team.created_at,
                roster: self.roster(team.id)?,
                lineups: self.lineups(&known, lineups, &mut sight)?,
            });
            scored.insert(team.id, known);
        }
        let mut runs = Vec::new();
        for run in self.runs.take(&season.id) {
            runs.push(self.run(run, &scored, &mut sight)?);
        }
        let mut competitions = Vec::new();
        for SeasonCompetition { competition, .. } in self.competitions.take(&season.id) {
            competitions.push(FileCompetition {
                name: competition.name,
                format: stored(&competition.format)?,
                created_at: competition.created_at,
                teams: ids.all(&competition.team_ids)?,
                rounds: self.rounds(competition.id, &ids)?,
            });
        }
        Ok(FileSeason {
            source: source_name(season.source).to_owned(),
            source_id: season.source_id,
            licence: licence_name(season.licence).to_owned(),
            name: season.name,
            created_at: season.created_at,
            rules: versions
                .into_iter()
                .map(|version| self.rules(&version))
                .collect::<Result<_, _>>()?,
            teams,
            runs,
            competitions,
            withheld_lineups: sight.withheld,
        })
    }

    fn rules(&self, version: &RulesRecord) -> Result<FileRules, Response> {
        Ok(FileRules {
            version: version.version,
            effective_from_matchday: version.effective_from_matchday,
            created_by: self.members.of(version.created_by)?,
            created_at: version.created_at,
            document: rules(&version.document)?,
        })
    }

    fn roster(&mut self, team_id: Uuid) -> Result<Vec<FileRosterEntry>, Response> {
        self.roster
            .take(&team_id)
            .into_iter()
            .map(|entry| {
                Ok(FileRosterEntry {
                    player: self.players.of(entry.player_id)?,
                    role: entry.role.into(),
                    price: entry.price,
                    acquired_at: entry.acquired_at,
                    released: entry
                        .released
                        .map(|(at, refund)| FileRelease { at, refund }),
                })
            })
            .collect()
    }

    fn lineups(
        &self,
        team: &ScoredTeam,
        lineups: Vec<SeasonLineup>,
        sight: &mut Sight,
    ) -> Result<Vec<FileLineup>, Response> {
        let mut shown = Vec::new();
        for SeasonLineup { lineup, .. } in lineups {
            if !sight.shows(
                &team.id,
                team.played_by,
                lineup.rules_version,
                lineup.matchday,
                lineup.matchday,
            )? {
                continue;
            }
            shown.push(FileLineup {
                matchday: lineup.matchday,
                version: lineup.version,
                starters: self.players.all(&lineup.starters)?,
                bench: self.players.all(&lineup.bench)?,
                rules_version: lineup.rules_version,
                late: lineup.late,
                submitted_by: self.members.of(lineup.submitted_by)?,
                submitted_at: lineup.submitted_at,
            });
        }
        Ok(shown)
    }

    fn run(
        &mut self,
        SeasonRun {
            league_season_id,
            matchday,
            run,
        }: SeasonRun,
        teams: &HashMap<Uuid, ScoredTeam>,
        sight: &mut Sight,
    ) -> Result<FileRun, Response> {
        let mut scores = Vec::new();
        for score in self.scores.take(&(league_season_id, matchday, run.version)) {
            let team = teams
                .get(&score.team_id)
                .ok_or_else(|| unknown(score.team_id))?;
            scores.push(self.score(score, team, sight)?);
        }
        Ok(FileRun {
            matchday,
            version: run.version,
            rules_version: run.rules_version,
            deadline: run.deadline,
            requested_by: run
                .requested_by
                .map(|member_id| self.members.of(member_id))
                .transpose()?,
            scored_at: run.scored_at,
            scores,
        })
    }

    fn score(
        &self,
        score: TeamRunScore,
        team: &ScoredTeam,
        sight: &mut Sight,
    ) -> Result<FileScore, Response> {
        let lineup = match score.lineup {
            Some((matchday, version))
                if sight.shows(
                    &team.id,
                    team.played_by,
                    team.lineups
                        .get(&(matchday, version))
                        .copied()
                        .unwrap_or_default(),
                    matchday,
                    score.matchday,
                )? =>
            {
                Some(FileScoredLineup {
                    matchday,
                    version,
                    places: score
                        .places
                        .into_iter()
                        .map(|place| {
                            place
                                .map(|(player_id, points)| {
                                    Ok(FilePlace {
                                        player: self.players.of(player_id)?,
                                        points,
                                    })
                                })
                                .transpose()
                        })
                        .collect::<Result<_, Response>>()?,
                })
            }
            _ => None,
        };
        Ok(FileScore {
            team: team.id.clone(),
            total: score.total,
            home_total: score.home_total,
            lineup,
        })
    }

    fn rounds(&mut self, competition_id: Uuid, teams: &Ids) -> Result<Vec<FileRound>, Response> {
        let mut rounds = Vec::new();
        for RoundRecord {
            round, matchday, ..
        } in self.rounds.take(&competition_id)
        {
            let mut matches = Vec::new();
            for pair in self.matches.take(&(competition_id, round)) {
                matches.push(FileMatch {
                    slot: pair.slot,
                    home: teams.of(pair.home_team_id)?,
                    away: pair.away_team_id.map(|away| teams.of(away)).transpose()?,
                    results: self
                        .results
                        .take(&(competition_id, round, pair.slot))
                        .into_iter()
                        .map(FileResult::from)
                        .collect(),
                });
            }
            rounds.push(FileRound {
                round,
                matchday,
                matches,
            });
        }
        Ok(rounds)
    }
}

impl From<ResultRecord> for FileResult {
    fn from(result: ResultRecord) -> Self {
        Self {
            run_version: result.run_version,
            home_goals: result.home_goals,
            away_goals: result.away_goals,
            home_points: result.home_points,
            away_points: result.away_points,
        }
    }
}

/// The whole league as one open file, to keep or to move to another server. Owner and admins.
/// Its schema is at `/schemas/league/v1.json`. Every version of the rules, the lineups and the
/// results is in it, and players the teams released. Lineups the caller may not see yet are left
/// out and listed in `withheld_lineups`, for the owner and admins too. It has the names members
/// go by in the league, and no account ids, emails or fantavoti sets. A file exported before a
/// member deleted their account still has their name: Fantasma cannot reach that copy, so
/// whoever holds it answers for it.
#[utoipa::path(
    get,
    path = "/v1/leagues/{league_id}/export",
    operation_id = "export_league",
    tag = "leagues",
    params(("league_id" = String, Path, format = "uuid")),
    security(("bearer" = ["leagues:read"])),
    responses(
        (status = 200, description = "The league, as an attachment in the format of `/schemas/league/v1.json`", body = inline(AnyObject), content_type = "application/json", headers(("content-disposition" = String, description = "attachment; filename=\"fantasma-league.json\""))),
        (status = 401, description = "No valid access token"),
        (status = 403, description = "The token lacks `leagues:read`, or the caller is a plain member", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league, or the caller is not in it", body = Problem, content_type = "application/problem+json")
    )
)]
pub async fn export(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(league_id): Path<String>,
) -> Result<Response, Response> {
    let account_id = bearer_account(&state, &headers, READ)?;
    let data = state
        .db
        .league_data(account_id, id(&league_id)?)
        .await
        .map_err(|error| database(&error))?
        .map_err(|refusal| refused(refusal, ""))?;
    Ok((
        [
            (header::CACHE_CONTROL, NO_STORE),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"fantasma-league.json\""),
            ),
        ],
        Json(LeagueFile::new(data, &state.issuer)?),
    )
        .into_response())
}

/// The JSON Schema of the league file, from the types that write and read it.
#[must_use]
pub fn league_schema() -> Value {
    let mut components = Vec::new();
    LeagueFile::schemas(&mut components);
    let components: BTreeMap<_, _> = components.into_iter().collect();
    // OpenAPI 3.1 schemas are JSON Schema 2020-12, apart from where the shared ones live.
    let mut schema: Value = serde_json::to_string(&json!({
        "root": LeagueFile::schema(),
        "$defs": components,
    }))
    .map(|text| text.replace("#/components/schemas/", "#/$defs/"))
    .and_then(|text| serde_json::from_str(&text))
    .unwrap_or_default();
    let mut root = schema["root"].take();
    root["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
    root["$comment"] = json!("SPDX-License-Identifier: CC0-1.0");
    root["title"] = json!("Fantasma league file, version 1");
    root["$defs"] = schema["$defs"].take();
    root
}

/// The committed copy, which a test compares with [`league_schema`]. Making it at run time adds
/// the code of every schema to the image.
const SCHEMA: &str = include_str!("../../../api/league-v1.schema.json");

static SCHEMA_ETAG: LazyLock<HeaderValue> = LazyLock::new(|| etag(SCHEMA.as_bytes()));

/// The JSON Schema of the league file `/v1/leagues/{league_id}/export` returns. It is in the
/// public domain (CC0-1.0), so any tool may read and write the format.
#[utoipa::path(
    get,
    path = "/schemas/league/v1.json",
    operation_id = "league_file_schema",
    tag = "meta",
    responses(
        (status = 200, description = "A JSON Schema, draft 2020-12", content_type = "application/json"),
        (status = 304, description = "The cached document is current")
    )
)]
pub async fn schema(headers: HeaderMap) -> Response {
    cached(
        &headers,
        Bytes::from_static(SCHEMA.as_bytes()),
        &SCHEMA_ETAG,
        SPEC_CACHE_CONTROL,
    )
}
