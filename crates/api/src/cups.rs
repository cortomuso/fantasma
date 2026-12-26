//! Moves a cup on: who plays its next stage, from the results `fantasma_store` keeps.

use std::collections::HashMap;
use std::ops::Range;

use fantasma_domain::{
    Checked, Cup, DecidedBy, Format, Rules, Side, Stage, Standing, Tie, TieBreaker, cup, table,
};
use fantasma_store::{
    Advanced, CompetitionMatch, CompetitionRound, CupToAdvance, Error, Pairing, RoundRun,
    RoundToWrite, ScoredMatch, ScoredSide,
};
use uuid::Uuid;

use crate::scoring::{compiled, play};

/// Which rounds of a cup to write, away from the threads that answer requests.
pub(crate) async fn advance(cup: CupToAdvance) -> Result<Advanced, Error> {
    tokio::task::spawn_blocking(move || rounds_to_write(cup))
        .await
        .unwrap_or_else(|error| Err(Error::Interrupted(error.to_string())))
}

/// The matches of every stage whose teams are known and that has no result yet, where they are not
/// what the cup has. A stage with a result keeps its teams, whatever a correction makes of the one
/// before.
fn rounds_to_write(cup: CupToAdvance) -> Result<Advanced, Error> {
    let CupToAdvance {
        competition,
        mut rounds,
        rules: documents,
    } = cup;
    let unreadable = |error: String| Error::Interrupted(format!("a stored cup: {error}"));
    let layout = match serde_json::from_str(&competition.format) {
        Ok(Format::Cup { legs, groups }) => Cup::new(legs, groups, competition.team_ids.len())
            .map_err(|infeasible| unreadable(infeasible.to_string()))?,
        Ok(_) => return Ok(Ok(Vec::new())),
        Err(error) => return Err(unreadable(error.to_string())),
    };
    let stages = layout.stages();
    if rounds.len() != layout.rounds() {
        return Err(unreadable(format!("it has {} rounds", rounds.len())));
    }
    let document = |version: i32| {
        documents
            .get(&version)
            .ok_or_else(|| unreadable(format!("no rules {version}")))
    };
    let mut ready: HashMap<i32, Checked> = HashMap::new();
    let mut to_write = Vec::new();
    for [(stage, played), (_, next)] in stages.array_windows() {
        if !rounds[played.clone()].iter().all(is_over) {
            break;
        }
        if has_result(&rounds[next.clone()]) {
            continue;
        }
        let ties = match stage {
            Stage::Groups => {
                let rounds = &rounds[played.clone()];
                let Some(run) = rounds.iter().rev().find_map(|round| round.run.as_ref()) else {
                    break;
                };
                let rules: Rules = serde_json::from_str(document(run.rules_version)?)
                    .map_err(|error| unreadable(error.to_string()))?;
                let teams = &competition.team_ids;
                let tables = group_tables(&layout, teams, rounds, rules.tie_breakers());
                cup::first_ties(&layout.qualified(&tables))
            }
            Stage::Knockout { .. } => {
                let legs = &rounds[played.clone()];
                let winners: Option<Vec<Uuid>> = legs[0]
                    .matches
                    .iter()
                    .map(|game| Some(winner(legs, game.slot)?.0))
                    .collect();
                let Some(winners) = winners else {
                    break;
                };
                cup::next_ties(&first_knockout(&stages, &rounds), &winners)
            }
        };
        for (round, matches) in rounds[next.clone()].iter_mut().zip(layout.legs(&ties)) {
            let pairings: Vec<Pairing> = matches
                .into_iter()
                .map(|(home_team_id, away_team_id)| Pairing {
                    home_team_id,
                    away_team_id,
                })
                .collect();
            if round
                .matches
                .iter()
                .map(|game| game.teams)
                .eq(pairings.iter().copied())
            {
                continue;
            }
            if let Some(run) = &round.run
                && !ready.contains_key(&run.rules_version)
            {
                match compiled(document(run.rules_version)?)? {
                    Ok(rules) => ready.insert(run.rules_version, rules),
                    Err(reason) => return Ok(Err(reason)),
                };
            }
            let rules = round
                .run
                .as_ref()
                .and_then(|run| Some((ready.get(&run.rules_version)?, run)));
            match with_results(round.round, &pairings, rules) {
                Ok((new, matches)) => {
                    to_write.push(new);
                    round.matches = matches;
                }
                Err(reason) => return Ok(Err(reason)),
            }
        }
    }
    Ok(Ok(to_write))
}

/// The round to write, and its matches as the store will show them.
fn with_results(
    round: i16,
    pairings: &[Pairing],
    scored: Option<(&Checked, &RoundRun)>,
) -> Result<(RoundToWrite, Vec<CompetitionMatch>), String> {
    let mut to_write = Vec::new();
    let mut matches = Vec::new();
    for (slot, &teams) in (1..).zip(pairings) {
        let home_team_id = teams.home_team_id;
        let mut result = None;
        let mut shown = None;
        if let Some((rules, run)) = scored
            && let Some(away_team_id) = teams.away_team_id
        {
            let home = run.totals.get(&home_team_id).and_then(|own| own.home_total);
            let away = run.totals.get(&away_team_id).map(|own| own.total);
            let played = play(rules, (home_team_id, home), (away_team_id, away))?;
            let side = |total: Option<i64>, goals: i64, points: u8| ScoredSide {
                total: total.unwrap_or_default(),
                // The store refuses more goals than fit.
                goals: i32::try_from(goals).unwrap_or(i32::MAX),
                points: points.into(),
            };
            shown = Some(ScoredMatch {
                run_version: run.version,
                home: side(home, played.home_goals, played.home_points),
                away: side(away, played.away_goals, played.away_points),
            });
            result = Some(played);
        }
        to_write.push((teams, result));
        matches.push(CompetitionMatch {
            slot,
            teams,
            result: shown,
        });
    }
    let round = RoundToWrite {
        round,
        matches: to_write,
    };
    Ok((round, matches))
}

/// Whether the round has its matches and all have been played.
fn is_over(round: &CompetitionRound) -> bool {
    let played =
        |game: &CompetitionMatch| game.teams.away_team_id.is_none() || game.result.is_some();
    !round.matches.is_empty() && round.matches.iter().all(played)
}

fn has_result(rounds: &[CompetitionRound]) -> bool {
    rounds
        .iter()
        .flat_map(|round| &round.matches)
        .any(|game| game.result.is_some())
}

/// The first knockout stage as it was drawn, read from its last leg.
fn first_knockout(stages: &[(Stage, Range<usize>)], rounds: &[CompetitionRound]) -> Vec<Tie<Uuid>> {
    stages
        .iter()
        .find(|(stage, _)| matches!(stage, Stage::Knockout { .. }))
        .and_then(|(_, legs)| rounds.get(legs.clone())?.last())
        .into_iter()
        .flat_map(|leg| &leg.matches)
        .map(|game| Tie {
            better_seed: game.teams.home_team_id,
            other: game.teams.away_team_id,
        })
        .collect()
}

/// Both sides of a match that has a result, the home side first.
pub(crate) fn sides(game: &CompetitionMatch) -> Option<[Side<Uuid>; 2]> {
    let result = game.result?;
    let side = |team, side: ScoredSide| Side {
        team,
        total: side.total,
        goals: side.goals.into(),
        points: side.points.into(),
    };
    Some([
        side(game.teams.home_team_id, result.home),
        side(game.teams.away_team_id?, result.away),
    ])
}

/// Who goes through in the tie that has this slot in each of `legs`, and why: `None` for the why
/// of a bye. `None` until every leg has a result.
pub(crate) fn winner(legs: &[CompetitionRound], slot: i16) -> Option<(Uuid, Option<DecidedBy>)> {
    let matches: Vec<&CompetitionMatch> = legs
        .iter()
        .map(|leg| leg.matches.iter().find(|game| game.slot == slot))
        .collect::<Option<_>>()?;
    let last = matches.last()?;
    if last.teams.away_team_id.is_none() {
        return Some((last.teams.home_team_id, None));
    }
    let legs: Vec<_> = matches.into_iter().map(sides).collect::<Option<_>>()?;
    let (team, decided_by) = cup::winner(&legs)?;
    Some((team, Some(decided_by)))
}

/// The table of each group after `rounds`, the rounds of the group stage.
pub(crate) fn group_tables(
    layout: &Cup,
    seeds: &[Uuid],
    rounds: &[CompetitionRound],
    tie_breakers: [TieBreaker; 4],
) -> Vec<Vec<Standing<Uuid>>> {
    let matches: Vec<_> = rounds
        .iter()
        .flat_map(|round| &round.matches)
        .filter_map(sides)
        .collect();
    layout
        .groups(seeds)
        .iter()
        .map(|group| table(group, &matches, tie_breakers))
        .collect()
}
