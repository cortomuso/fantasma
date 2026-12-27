//! Turns a file nobody vouches for into rows the rest of the server can rely on.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use fantasma_domain::rules::LINEUP;
use fantasma_domain::{
    Cup, Format, MIN_PRICE, Match, Round, Stage, check_rounds, cup, formula_one,
};
use fantasma_store::{
    KnownSeason, LeagueCompetition, LeagueMemberRecord, LeagueToImport, LineupVersion,
    MAX_COMPETITIONS, MAX_GOALS, MAX_TOTAL, MatchRecord, ResultRecord, RosterRecord, RoundRecord,
    RulesRecord, Run, SeasonCompetition, SeasonLineup, SeasonRun, SeasonTeam, SeasonToImport,
    TeamRunScore,
};
use time::OffsetDateTime;
use uuid::Uuid;

use super::super::{
    FileCompetition, FileLineup, FileMatch, FileMember, FileResult, FileRosterEntry, FileRound,
    FileRules, FileRun, FileScore, FileSeason, FileTeam, LeagueFile, WithheldLineup,
};
use super::{Registry, Seat, Unchecked};
use crate::competitions::{
    MAX_TEAMS, MIN_TEAMS, NO_ROUNDS, NOT_POINTS, increasing, why_unplayable,
};
use crate::leagues::{MAX_DISPLAY_NAME, MAX_NAME, trimmed};
use crate::teams;

/// The API lets a league have as many as people join it. A run scores them all in one go.
const MAX_SEASON_TEAMS: usize = 1000;

/// Leaves room for the versions still to come.
const MAX_VERSION: i32 = i32::MAX / 2;

/// What is wrong, and where in the file.
#[derive(Debug)]
struct Fault {
    path: String,
    detail: String,
}

impl Fault {
    /// Says that the part with the fault is in `outer`.
    fn within(mut self, outer: &str) -> Self {
        let dot = if self.path.is_empty() || self.path.starts_with('[') {
            ""
        } else {
            "."
        };
        self.path = format!("{outer}{dot}{}", self.path);
        self
    }
}

type Checked<T> = Result<T, Fault>;

fn wrong<T>(path: &str, detail: impl Into<String>) -> Checked<T> {
    Err(Fault {
        path: path.to_owned(),
        detail: detail.into(),
    })
}

fn ensure(holds: bool, path: &str, detail: &str) -> Checked<()> {
    if holds { Ok(()) } else { wrong(path, detail) }
}

/// Checks each of `items`, the list called `name`.
fn each<T, R>(
    name: &str,
    items: impl IntoIterator<Item = T>,
    mut check: impl FnMut(T) -> Checked<R>,
) -> Checked<Vec<R>> {
    items
        .into_iter()
        .enumerate()
        .map(|(n, item)| check(item).map_err(|fault| fault.within(&format!("{name}[{n}]"))))
        .collect()
}

fn text(value: &str, path: &str, max: usize) -> Checked<String> {
    match trimmed(value, max) {
        Ok(text) => Ok(text.to_owned()),
        Err(error) => wrong(path, error),
    }
}

/// What the file calls things, and what they are here.
struct Names<T> {
    kind: &'static str,
    by_name: HashMap<String, T>,
}

impl<T> Names<T> {
    fn new(kind: &'static str) -> Self {
        Self {
            kind,
            by_name: HashMap::new(),
        }
    }

    fn add(&mut self, name: String, value: T) -> Checked<()> {
        match self.by_name.entry(name) {
            Entry::Occupied(taken) => wrong(
                "id",
                format!("another {} has the id {:?}", self.kind, taken.key()),
            ),
            Entry::Vacant(free) => {
                free.insert(value);
                Ok(())
            }
        }
    }

    fn get(&self, name: &str, path: &str) -> Checked<&T> {
        self.by_name.get(name).map_or_else(
            || wrong(path, format!("no {} has the id {name:?}", self.kind)),
            Ok,
        )
    }
}

fn distinct<T: Eq + Hash>(items: impl IntoIterator<Item = T>) -> bool {
    let mut seen = HashSet::new();
    items.into_iter().all(|item| seen.insert(item))
}

#[derive(Debug, Clone, Copy)]
struct Member {
    id: Uuid,
    left: bool,
}

/// A lineup already checked.
struct Known {
    /// Where the starters of the file are in the row, which has them by id.
    order: Vec<usize>,
    starters: Vec<Uuid>,
    bench: Vec<Uuid>,
}

struct Team {
    id: Uuid,
    lineups: HashMap<(i16, i32), Known>,
}

/// What the parts of a season refer to.
struct Season<'a> {
    id: Uuid,
    registry: &'a KnownSeason,
    /// The longest bench of each version of the rules.
    benches: Vec<usize>,
    teams: Names<Team>,
    /// The teams each run scored, and whether it has their total at home.
    runs: HashMap<(i16, i32), HashMap<Uuid, bool>>,
}

impl Season<'_> {
    fn matchday(&self, matchday: i16, path: &str) -> Checked<i16> {
        if self.registry.matchdays.contains(&matchday) {
            Ok(matchday)
        } else {
            wrong(path, format!("the season has no matchday {matchday}"))
        }
    }

    /// The longest bench under a version of the rules.
    fn bench(&self, rules_version: i32) -> Checked<usize> {
        usize::try_from(rules_version)
            .ok()
            .and_then(|version| self.benches.get(version.checked_sub(1)?))
            .copied()
            .map_or_else(
                || {
                    wrong(
                        "rules_version",
                        format!("the season has no rules of version {rules_version}"),
                    )
                },
                Ok,
            )
    }
}

struct Checker {
    now: OffsetDateTime,
    members: Names<Member>,
    players: Names<Uuid>,
    league: LeagueToImport,
    /// Each distinct rules document, so that none is compiled twice.
    documents: HashSet<String>,
    unchecked: Vec<Unchecked>,
}

pub(super) fn league(
    file: LeagueFile,
    registry: Registry,
    seat: Seat,
) -> Result<(LeagueToImport, Vec<Unchecked>), String> {
    check(file, registry, seat).map_err(|Fault { path, detail }| {
        if path.is_empty() {
            detail
        } else {
            format!("{path}: {detail}")
        }
    })
}

fn check(
    file: LeagueFile,
    registry: Registry,
    seat: Seat,
) -> Checked<(LeagueToImport, Vec<Unchecked>)> {
    let now = OffsetDateTime::now_utc();
    let mut checker = Checker {
        now,
        members: Names::new("member"),
        players: Names::new("player"),
        league: LeagueToImport {
            name: text(&file.league.name, "league.name", MAX_NAME)?,
            created_at: past(now, file.league.created_at, "league.created_at")?,
            members: Vec::new(),
            importer: Uuid::nil(),
            seasons: Vec::new(),
            rules: Vec::new(),
            teams: Vec::new(),
            roster: Vec::new(),
            lineups: Vec::new(),
            runs: Vec::new(),
            scores: Vec::new(),
            competitions: Vec::new(),
            rounds: Vec::new(),
            matches: Vec::new(),
            results: Vec::new(),
        },
        documents: HashSet::new(),
        unchecked: Vec::new(),
    };
    each("members", file.members, |member| checker.member(member))?;
    checker.league.importer = checker.importer(seat)?;
    let mut seen = HashSet::new();
    each(
        "players",
        file.players.into_iter().zip(registry.players),
        |(player, known)| {
            let id = known.map_or_else(|| wrong("source_id", "not in the registry"), Ok)?;
            ensure(seen.insert(id), "source_id", "this player is listed twice")?;
            checker.players.add(player.id, id)
        },
    )?;
    let mut seen = HashSet::new();
    let mut place = 0..;
    each(
        "seasons",
        file.seasons.into_iter().zip(registry.seasons),
        |(season, known)| {
            let known = known.map_or_else(|| wrong("source_id", "not in the registry"), Ok)?;
            ensure(
                seen.insert(known.id),
                "source_id",
                "this season is listed twice",
            )?;
            checker.season(place.next().unwrap_or(0), season, &known)
        },
    )?;
    Ok((checker.league, checker.unchecked))
}

fn past(now: OffsetDateTime, date: OffsetDateTime, path: &str) -> Checked<OffsetDateTime> {
    ensure(date <= now, path, "is in the future")?;
    ensure(date >= OffsetDateTime::UNIX_EPOCH, path, "is before 1970")?;
    Ok(date)
}

impl Checker {
    fn past(&self, date: OffsetDateTime, path: &str) -> Checked<OffsetDateTime> {
        past(self.now, date, path)
    }

    fn member(&mut self, member: FileMember) -> Checked<()> {
        let id = Uuid::now_v7();
        let left_at = member
            .left_at
            .map(|left_at| self.past(left_at, "left_at"))
            .transpose()?;
        ensure(
            left_at.is_none_or(|left_at| member.joined_at <= left_at),
            "left_at",
            "is before joined_at",
        )?;
        self.league.members.push(LeagueMemberRecord {
            id,
            display_name: text(&member.name, "name", MAX_DISPLAY_NAME)?,
            // Being an owner or an admin of the file gives nobody rights here.
            role: fantasma_store::Role::Member,
            joined_at: self.past(member.joined_at, "joined_at")?,
            left_at,
        });
        let left = left_at.is_some();
        self.members.add(member.id, Member { id, left })
    }

    fn importer(&mut self, seat: Seat) -> Checked<Uuid> {
        match seat {
            Seat::Taken(name) => {
                let member = self.members.get(&name, "seat")?;
                ensure(!member.left, "seat", "this member has left the league")?;
                Ok(member.id)
            }
            Seat::New { display_name } => {
                let id = Uuid::now_v7();
                self.league.members.push(LeagueMemberRecord {
                    id,
                    display_name,
                    role: fantasma_store::Role::Owner,
                    joined_at: self.now,
                    left_at: None,
                });
                Ok(id)
            }
        }
    }

    fn season(&mut self, n: usize, file: FileSeason, registry: &KnownSeason) -> Checked<()> {
        let mut season = Season {
            id: Uuid::now_v7(),
            registry,
            benches: Vec::new(),
            teams: Names::new("team of this season"),
            runs: HashMap::new(),
        };
        self.league.seasons.push(SeasonToImport {
            id: season.id,
            season_id: registry.id,
            created_at: self.past(file.created_at, "created_at")?,
        });
        ensure(!file.rules.is_empty(), "rules", "a season has rules")?;
        let mut place = 0..;
        each("rules", file.rules, |rules| {
            let place = format!("seasons[{n}].rules[{}].document", place.next().unwrap_or(0));
            self.rules(&mut season, rules, place)
        })?;
        ensure(
            file.teams.len() <= MAX_SEASON_TEAMS,
            "teams",
            &format!("a season has at most {MAX_SEASON_TEAMS} teams"),
        )?;
        let mut played_by = HashSet::new();
        let mut held = HashSet::new();
        each("teams", file.teams, |team| {
            self.team(&mut season, team, &mut played_by, &mut held)
        })?;
        each("runs", file.runs, |run| self.run(&mut season, run))?;
        ensure(
            i64::try_from(file.competitions.len()).is_ok_and(|count| count <= MAX_COMPETITIONS),
            "competitions",
            &format!("a season has at most {MAX_COMPETITIONS} competitions"),
        )?;
        let mut names = HashSet::new();
        each("competitions", file.competitions, |competition| {
            self.competition(&season, &competition, &mut names)
        })?;
        for WithheldLineup { team, matchday } in &file.withheld_lineups {
            season.teams.get(team, "withheld_lineups")?;
            season.matchday(*matchday, "withheld_lineups")?;
        }
        Ok(())
    }

    fn rules(&mut self, season: &mut Season, file: FileRules, place: String) -> Checked<()> {
        let expected = season.benches.len() + 1;
        ensure(
            usize::try_from(file.version).is_ok_and(|version| version == expected),
            "version",
            &format!("versions count from 1 without gaps, so this is {expected}"),
        )?;
        ensure(
            expected > 1 || file.effective_from_matchday == 1,
            "effective_from_matchday",
            "the first rules hold from matchday 1",
        )?;
        let rules = file.document;
        // Postgres stores no NUL characters, in JSON either.
        ensure(
            [&rules.fantavoto, &rules.team_score, &rules.match_result]
                .iter()
                .all(|formula| !formula.contains('\0')),
            "document",
            "must not contain NUL characters",
        )?;
        season.benches.push(rules.lineup.bench.into());
        let document = json(&rules)?;
        self.league.rules.push(RulesRecord {
            league_season_id: season.id,
            version: file.version,
            effective_from_matchday: season
                .matchday(file.effective_from_matchday, "effective_from_matchday")?,
            document: document.clone(),
            created_by: self.members.get(&file.created_by, "created_by")?.id,
            created_at: self.past(file.created_at, "created_at")?,
        });
        if self.documents.insert(document) {
            self.unchecked.push(Unchecked { place, rules });
        }
        Ok(())
    }

    fn team(
        &mut self,
        season: &mut Season,
        file: FileTeam,
        played_by: &mut HashSet<Uuid>,
        held: &mut HashSet<Uuid>,
    ) -> Checked<()> {
        let id = Uuid::now_v7();
        let member = *self.members.get(&file.member, "member")?;
        ensure(
            played_by.insert(member.id),
            "member",
            "this member has another team",
        )?;
        self.league.teams.push(SeasonTeam {
            id,
            league_season_id: season.id,
            member_id: member.id,
            name: text(&file.name, "name", teams::MAX_NAME)?,
            created_at: self.past(file.created_at, "created_at")?,
        });
        let mut roster = HashSet::new();
        each("roster", file.roster, |entry| {
            let entry = self.roster_entry(id, &entry)?;
            if entry.released.is_none() {
                ensure(
                    !member.left,
                    "released",
                    "the team of a member who left holds nobody",
                )?;
                ensure(
                    held.insert(entry.player_id),
                    "player",
                    "a team holds this player already",
                )?;
            }
            roster.insert(entry.player_id);
            self.league.roster.push(entry);
            Ok(())
        })?;
        let mut team = Team {
            id,
            lineups: HashMap::new(),
        };
        each("lineups", file.lineups, |lineup| {
            let key = (lineup.matchday, lineup.version);
            let known = self.lineup(season, id, &roster, &lineup)?;
            ensure(
                team.lineups.insert(key, known).is_none(),
                "version",
                "the matchday has this version already",
            )
        })?;
        season.teams.add(file.id, team)
    }

    fn roster_entry(&self, team_id: Uuid, file: &FileRosterEntry) -> Checked<RosterRecord> {
        ensure(
            u32::try_from(file.price).is_ok_and(|price| price >= MIN_PRICE),
            "price",
            &format!("a player costs at least {MIN_PRICE} credit"),
        )?;
        let released = match &file.released {
            Some(release) => {
                ensure(
                    file.acquired_at <= release.at,
                    "released.at",
                    "is before acquired_at",
                )?;
                ensure(
                    (0..=file.price).contains(&release.refund),
                    "released.refund",
                    "is from 0 to the price",
                )?;
                Some((self.past(release.at, "released.at")?, release.refund))
            }
            None => None,
        };
        Ok(RosterRecord {
            team_id,
            player_id: *self.players.get(&file.player, "player")?,
            role: file.role.into(),
            price: file.price,
            acquired_at: self.past(file.acquired_at, "acquired_at")?,
            released,
        })
    }

    fn lineup(
        &mut self,
        season: &Season,
        team_id: Uuid,
        roster: &HashSet<Uuid>,
        file: &FileLineup,
    ) -> Checked<Known> {
        ensure(
            (1..=MAX_VERSION).contains(&file.version),
            "version",
            &format!("is from 1 to {MAX_VERSION}"),
        )?;
        ensure(
            file.starters.len() == usize::from(LINEUP),
            "starters",
            &format!("a lineup has {LINEUP} starters"),
        )?;
        let longest = season.bench(file.rules_version)?;
        ensure(
            file.bench.len() <= longest,
            "bench",
            &format!("the rules allow {longest} players"),
        )?;
        let player = |name: &String| {
            let id = *self.players.get(name, "")?;
            ensure(roster.contains(&id), "", "the team never held this player")?;
            Ok(id)
        };
        let listed = each("starters", &file.starters, player)?;
        let bench = each("bench", &file.bench, player)?;
        ensure(
            distinct(listed.iter().chain(&bench)),
            "",
            "a player is in the lineup twice",
        )?;
        let mut order: Vec<usize> = (0..listed.len()).collect();
        order.sort_unstable_by_key(|n| listed[*n]);
        let starters: Vec<Uuid> = order.iter().map(|n| listed[*n]).collect();
        self.league.lineups.push(SeasonLineup {
            team_id,
            lineup: LineupVersion {
                matchday: season.matchday(file.matchday, "matchday")?,
                version: file.version,
                starters: starters.clone(),
                bench: bench.clone(),
                rules_version: file.rules_version,
                late: file.late,
                submitted_by: self.members.get(&file.submitted_by, "submitted_by")?.id,
                submitted_at: self.past(file.submitted_at, "submitted_at")?,
            },
        });
        Ok(Known {
            order,
            starters,
            bench,
        })
    }

    fn run(&mut self, season: &mut Season, file: FileRun) -> Checked<()> {
        let FileRun {
            matchday, version, ..
        } = file;
        season.matchday(matchday, "matchday")?;
        ensure(
            season.registry.started.contains(&matchday),
            "matchday",
            "has not started on this server",
        )?;
        ensure(
            version == 1
                || season
                    .runs
                    .contains_key(&(matchday, version.saturating_sub(1))),
            "version",
            "the versions of a matchday count from 1 without gaps",
        )?;
        ensure(
            !season.runs.contains_key(&(matchday, version)),
            "version",
            "the matchday has this version already",
        )?;
        season.bench(file.rules_version)?;
        self.league.runs.push(SeasonRun {
            league_season_id: season.id,
            matchday,
            run: Run {
                version,
                set_id: None,
                rules_version: file.rules_version,
                deadline: self.past(file.deadline, "deadline")?,
                requested_by: file
                    .requested_by
                    .map(|member| self.members.get(&member, "requested_by"))
                    .transpose()?
                    .map(|member| member.id),
                scored_at: self.past(file.scored_at, "scored_at")?,
            },
        });
        let mut scored = HashMap::new();
        each("scores", file.scores, |score| {
            let score = self.score(season, (matchday, version), &score)?;
            let at_home = score.home_total.is_some();
            ensure(
                scored.insert(score.team_id, at_home).is_none(),
                "team",
                "the run has a score for this team already",
            )?;
            self.league.scores.push(score);
            Ok(())
        })?;
        season.runs.insert((matchday, version), scored);
        Ok(())
    }

    fn score(
        &self,
        season: &Season,
        (matchday, run_version): (i16, i32),
        file: &FileScore,
    ) -> Checked<TeamRunScore> {
        let team = season.teams.get(&file.team, "team")?;
        for (path, total) in [("total", Some(file.total)), ("home_total", file.home_total)] {
            ensure(
                total.is_none_or(|total| (-MAX_TOTAL..=MAX_TOTAL).contains(&total)),
                path,
                &format!("is from -{MAX_TOTAL} to {MAX_TOTAL}"),
            )?;
        }
        let mut places = Vec::new();
        if let Some(scored) = &file.lineup {
            let lineup = (scored.matchday <= matchday)
                .then(|| team.lineups.get(&(scored.matchday, scored.version)))
                .flatten()
                .map_or_else(
                    || {
                        wrong(
                            "lineup",
                            "the team has no such lineup for this matchday or an earlier one",
                        )
                    },
                    Ok,
                )?;
            ensure(
                scored.places.len() == lineup.starters.len(),
                "lineup.places",
                "there is one for each starter",
            )?;
            let listed = each("lineup.places", &scored.places, |place| {
                place
                    .as_ref()
                    .map(|place| Ok((*self.players.get(&place.player, "player")?, place.points)))
                    .transpose()
            })?;
            places = lineup.order.iter().map(|n| listed[*n]).collect();
            ensure(
                places.iter().zip(&lineup.starters).all(|(place, starter)| {
                    place.is_none_or(|(id, _)| id == *starter || lineup.bench.contains(&id))
                }),
                "lineup.places",
                "a place is the starter's or goes to someone from the bench",
            )?;
            ensure(
                distinct(places.iter().flatten().map(|(id, _)| id)),
                "lineup.places",
                "a player counts twice",
            )?;
        }
        Ok(TeamRunScore {
            league_season_id: season.id,
            matchday,
            run_version,
            team_id: team.id,
            total: file.total,
            home_total: file.home_total,
            lineup: file
                .lineup
                .as_ref()
                .map(|lineup| (lineup.matchday, lineup.version)),
            places,
        })
    }

    fn competition(
        &mut self,
        season: &Season,
        file: &FileCompetition,
        names: &mut HashSet<String>,
    ) -> Checked<()> {
        let id = Uuid::now_v7();
        let name = text(&file.name, "name", MAX_NAME)?;
        ensure(
            names.insert(name.clone()),
            "name",
            "another competition has this name",
        )?;
        ensure(
            (MIN_TEAMS..=MAX_TEAMS).contains(&file.teams.len()),
            "teams",
            &format!("a competition has {MIN_TEAMS} to {MAX_TEAMS} teams"),
        )?;
        let team_ids = each("teams", &file.teams, |team| {
            Ok(season.teams.get(team, "")?.id)
        })?;
        ensure(distinct(&team_ids), "teams", "a team is listed twice")?;
        playable(file)?;
        let format = json(&file.format)?;
        let played = each("rounds", &file.rounds, |round| {
            self.round(season, id, round)
        })?;
        if let Format::Cup { legs, groups } = file.format {
            let cup = Cup::new(legs, groups, team_ids.len())
                .map_err(|error| error.to_string())
                .or_else(|error| wrong("format", error))?;
            let entering = groups.map_or(0, |groups| {
                usize::from(groups.count) * usize::from(groups.qualifiers)
            });
            bracket(&cup, entering, &team_ids, &played)?;
        }
        self.league.competitions.push(SeasonCompetition {
            league_season_id: season.id,
            competition: LeagueCompetition {
                id,
                name,
                format,
                team_ids,
                created_at: self.past(file.created_at, "created_at")?,
            },
        });
        Ok(())
    }

    fn round(
        &mut self,
        season: &Season,
        competition_id: Uuid,
        file: &FileRound,
    ) -> Checked<PlayedRound> {
        self.league.rounds.push(RoundRecord {
            competition_id,
            round: file.round,
            matchday: season.matchday(file.matchday, "matchday")?,
        });
        let mut slots = 1..=i16::MAX;
        let mut played = PlayedRound::default();
        each("matches", &file.matches, |game: &FileMatch| {
            ensure(
                slots.next() == Some(game.slot),
                "slot",
                "slots count from 1 without gaps",
            )?;
            let home_team_id = season.teams.get(&game.home, "home")?.id;
            let away_team_id = game
                .away
                .as_ref()
                .map(|away| Ok(season.teams.get(away, "away")?.id))
                .transpose()?;
            self.league.matches.push(MatchRecord {
                competition_id,
                round: file.round,
                slot: game.slot,
                home_team_id,
                away_team_id,
            });
            played.matches.push((home_team_id, away_team_id));
            played.waiting |= away_team_id.is_some() && game.results.is_empty();
            let mut versions = HashSet::new();
            each("results", &game.results, |result| {
                let away_team_id =
                    away_team_id.map_or_else(|| wrong("", "a bye has no result"), Ok)?;
                ensure(
                    versions.insert(result.run_version),
                    "run_version",
                    "the match has a result of this run already",
                )?;
                let run = season.runs.get(&(file.matchday, result.run_version));
                let run =
                    run.map_or_else(|| wrong("run_version", "the matchday has no such run"), Ok)?;
                ensure(
                    run.get(&home_team_id) == Some(&true) && run.contains_key(&away_team_id),
                    "run_version",
                    "the run has no home total for the home team or no total for the other",
                )?;
                self.league
                    .results
                    .push(result_row((competition_id, file.round, game.slot), result)?);
                Ok(())
            })
        })?;
        Ok(played)
    }
}

fn json(document: &impl serde::Serialize) -> Checked<String> {
    serde_json::to_string(document).or_else(|error| wrong("", error.to_string()))
}

fn result_row(
    (competition_id, round, slot): (Uuid, i16, i16),
    file: &FileResult,
) -> Checked<ResultRecord> {
    for (path, goals) in [
        ("home_goals", file.home_goals),
        ("away_goals", file.away_goals),
    ] {
        ensure(
            (0..=MAX_GOALS).contains(&goals.into()),
            path,
            &format!("is from 0 to {MAX_GOALS}"),
        )?;
    }
    for (path, points) in [
        ("home_points", file.home_points),
        ("away_points", file.away_points),
    ] {
        ensure(points >= 0, path, "is at least 0")?;
    }
    Ok(ResultRecord {
        competition_id,
        round,
        slot,
        run_version: file.run_version,
        home_goals: file.home_goals,
        away_goals: file.away_goals,
        home_points: file.home_points,
        away_points: file.away_points,
    })
}

/// Whether the teams can play the rounds, as when the API creates a competition or changes one.
fn playable(file: &FileCompetition) -> Checked<()> {
    ensure(!file.rounds.is_empty(), "rounds", NO_ROUNDS)?;
    let mut numbers = 1..=i16::MAX;
    each("rounds", &file.rounds, |round| {
        ensure(
            numbers.next() == Some(round.round),
            "round",
            "rounds count from 1 without gaps",
        )
    })?;
    let rounds: Vec<Round<&str>> = file
        .rounds
        .iter()
        .map(|round| Round {
            matchday: round.matchday,
            matches: round
                .matches
                .iter()
                .filter_map(|game| {
                    Some(Match {
                        home: game.home.as_str(),
                        away: game.away.as_deref()?,
                    })
                })
                .collect(),
        })
        .collect();
    let teams: Vec<&str> = file.teams.iter().map(String::as_str).collect();
    if let Err(reason) = check_rounds(&teams, &rounds) {
        return wrong("rounds", why_unplayable(reason));
    }
    let mut matches = file.rounds.iter().flat_map(|round| &round.matches);
    match &file.format {
        Format::Championship {} => ensure(
            matches.all(|game| game.away.is_some()),
            "rounds",
            "a championship has no byes: a team without a match rests",
        ),
        Format::Cup { .. } => {
            let matchdays: Vec<i16> = file.rounds.iter().map(|round| round.matchday).collect();
            increasing(&matchdays).or_else(|error| wrong("rounds", error))
        }
        Format::FormulaOne { points } => {
            ensure(formula_one::are_points(points), "format", NOT_POINTS)?;
            ensure(
                matches.next().is_none(),
                "rounds",
                "a Formula 1 has no matches",
            )
        }
    }
}

/// The matches of a round of a cup.
#[derive(Default)]
struct PlayedRound {
    matches: Vec<(Uuid, Option<Uuid>)>,
    /// Some match has no result yet.
    waiting: bool,
}

/// Whether the matches of a cup are those its draw leads to. The groups and the first knockout
/// round follow from the seeds. Later rounds need the results before them, and pair teams that
/// met in them. Which of the two won is not checked: a corrected result may name another winner
/// once the next round has been played. `entering` teams of the groups play on.
fn bracket(cup: &Cup, entering: usize, seeds: &[Uuid], rounds: &[PlayedRound]) -> Checked<()> {
    ensure(
        rounds.len() == cup.rounds(),
        "rounds",
        &format!("this cup has {} rounds", cup.rounds()),
    )?;
    let groups = cup.groups(seeds);
    // The ties of the first knockout stage, then those of the stage before the one at hand.
    let mut first: Option<Vec<Tie>> = None;
    let mut ties: Vec<Tie> = Vec::new();
    let mut reached = true;
    for (stage, legs) in cup.stages() {
        let start = legs.start;
        let stage_rounds = &rounds[legs];
        let place = format!("rounds[{start}].matches");
        let expected: Vec<Vec<(Uuid, Option<Uuid>)>> = if stage == Stage::Groups {
            cup.group_rounds(seeds)
                .into_iter()
                .map(|round| round.into_iter().map(|m| (m.home, Some(m.away))).collect())
                .collect()
        } else if start > 0 && stage_rounds.iter().all(|round| round.matches.is_empty()) {
            reached = false;
            continue;
        } else {
            ensure(
                reached,
                &place,
                "the matches of an earlier round have no results",
            )?;
            ties = match &first {
                None if groups.is_empty() => cup::first_ties(seeds),
                None => qualified(&groups, entering, cup, &stage_rounds[0].matches)
                    .map_or_else(|| wrong(&place, MISMATCH), Ok)?,
                Some(first) => winners(&ties, &stage_rounds[0].matches)
                    .map(|winners| cup::next_ties(first, &winners))
                    .map_or_else(|| wrong(&place, MISMATCH), Ok)?,
            };
            first.get_or_insert_with(|| ties.clone());
            cup.legs(&ties)
        };
        ensure(
            stage_rounds
                .iter()
                .map(|round| &round.matches)
                .eq(&expected),
            &place,
            MISMATCH,
        )?;
        reached = stage_rounds.iter().all(|round| !round.waiting);
    }
    Ok(())
}

type Tie = fantasma_domain::Tie<Uuid>;

const MISMATCH: &str = "these are not the matches the draw of this cup leads to";

/// The first knockout ties after the groups, whose tables say who plays them. The seed of a team
/// says which group it is from: first the winner of each group, then the second of each, and so on.
fn qualified(
    groups: &[Vec<Uuid>],
    entering: usize,
    cup: &Cup,
    first_leg: &[(Uuid, Option<Uuid>)],
) -> Option<Vec<Tie>> {
    let places: Vec<usize> = (0..entering).collect();
    let ties = cup::first_ties(&places);
    let legs = cup.legs(&ties);
    let pattern = legs.first()?;
    let mut seeds: Vec<Option<Uuid>> = vec![None; entering];
    if pattern.len() != first_leg.len() {
        return None;
    }
    for (&(home_seed, away_seed), &(home, away)) in pattern.iter().zip(first_leg) {
        if away_seed.is_some() != away.is_some() {
            return None;
        }
        seeds[home_seed] = Some(home);
        if let Some(away_seed) = away_seed {
            seeds[away_seed] = away;
        }
    }
    let seeds: Vec<Uuid> = seeds.into_iter().collect::<Option<_>>()?;
    let from_their_groups = seeds
        .iter()
        .enumerate()
        .all(|(seed, team)| groups[seed % groups.len()].contains(team));
    (from_their_groups && distinct(&seeds)).then(|| cup::first_ties(&seeds))
}

/// Of each tie, the team that plays on in `next`.
fn winners(ties: &[Tie], next: &[(Uuid, Option<Uuid>)]) -> Option<Vec<Uuid>> {
    ties.iter()
        .enumerate()
        .map(|(n, tie)| {
            let &(home, away) = next.get(n / 2)?;
            [Some(tie.better_seed), tie.other]
                .into_iter()
                .flatten()
                .find(|team| home == *team || away == Some(*team))
        })
        .collect()
}
