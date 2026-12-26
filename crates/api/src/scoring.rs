//! Scores league matchdays: the engine in `fantasma_domain` on what `fantasma_store` keeps.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::time::Duration;

use fantasma_domain::{
    Checked, Fielded, FormulaError, Hook, Invalid, MissingLineup, Pick, Points, Rules, TeamScore,
    score_team,
};
use fantasma_store::{
    Candidate, Db, Error, LineupToScore, MatchResult, Processed, Results, Scored, ScoringInputs,
    TeamResult, TeamToScore,
};
use tokio::sync::watch;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::cups::advance;
use crate::teams::role;

/// How long a worker that found nothing to do, or failed, waits before it looks again.
const POLL: Duration = Duration::from_secs(2);

/// Scores the matchdays of the leagues that final sets serve, `workers` of them at a time, until
/// `stopping` turns true; the tasks then end after what they are doing. Holds up to one database
/// connection for each worker and one more. Any number of instances can do this at once.
#[must_use]
pub fn start_scoring(db: &Db, workers: usize, stopping: &watch::Receiver<bool>) -> JoinSet<()> {
    let mut tasks = JoinSet::new();
    if workers > 0 {
        let db = db.clone();
        tasks.spawn(repeat(stopping.clone(), async move || {
            db.queue_final_set().await.unwrap_or_else(|error| {
                tracing::warn!(%error, "queueing the leagues of a final set failed");
                false
            })
        }));
    }
    for _ in 0..workers {
        let db = db.clone();
        tasks.spawn(repeat(stopping.clone(), async move || {
            score_queued(&db).await
        }));
    }
    tasks
}

/// Runs `work` again and again, and after it returns false only once [`POLL`] has passed.
async fn repeat(mut stopping: watch::Receiver<bool>, work: impl AsyncFn() -> bool) {
    while !*stopping.borrow() {
        if !work().await {
            let _ = tokio::time::timeout(POLL, stopping.wait_for(|stop| *stop)).await;
        }
    }
}

/// Scores the league matchday that has been due longest. Returns whether to go on to the next one
/// at once.
async fn score_queued(db: &Db) -> bool {
    let queued = match db.take_queued_matchday().await {
        Ok(Some(queued)) => queued,
        Ok(None) => return false,
        Err(error) => {
            tracing::warn!(%error, "reading the scoring queue failed");
            return false;
        }
    };
    let league_season_id = queued.league_season_id;
    let matchday = queued.matchday;
    match db.score_queued_matchday(&queued, score, advance).await {
        Ok(Processed::Failed(reason)) => {
            tracing::warn!(%league_season_id, matchday, reason, "a matchday cannot be scored");
            true
        }
        Ok(processed) => {
            tracing::debug!(%league_season_id, matchday, ?processed, "scored a matchday");
            true
        }
        Err(error) => {
            tracing::warn!(
                %error, %league_season_id, matchday, attempts = queued.attempts,
                "scoring a matchday failed and will be tried again"
            );
            false
        }
    }
}

/// Scores a league matchday away from the threads that answer requests.
pub(crate) async fn score(inputs: ScoringInputs) -> Result<Scored, Error> {
    tokio::task::spawn_blocking(move || score_teams(&inputs))
        .await
        .unwrap_or_else(|error| Err(Error::Interrupted(error.to_string())))
}

fn score_teams(inputs: &ScoringInputs) -> Result<Scored, Error> {
    Ok(compiled(&inputs.rules)?.and_then(|rules| results(&rules, inputs)))
}

/// The rules with their formulas ready to run, or why they cannot score.
pub(crate) fn compiled(document: &str) -> Result<Result<Checked, String>, Error> {
    match Rules::from_json(document.as_bytes()) {
        Ok(rules) => Ok(Ok(rules)),
        Err(Invalid::Formula {
            error: FormulaError::Unavailable(error),
            ..
        }) => Err(Error::Interrupted(error)),
        Err(invalid) => Ok(Err(format!("the rules: {invalid}"))),
    }
}

fn results(rules: &Checked, inputs: &ScoringInputs) -> Scored {
    let teams = inputs
        .teams
        .iter()
        .map(|team| {
            score_one(rules, inputs, team).map_err(|error| {
                let hook = Hook::TeamScore.name();
                format!("team {}: {hook}: {error}", team.team_id)
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let by_team: HashMap<Uuid, &TeamResult> = inputs
        .teams
        .iter()
        .map(|team| team.team_id)
        .zip(&teams)
        .collect();
    let matches = inputs
        .matches
        .iter()
        .flatten()
        .map(|game| {
            let home = by_team.get(&game.home_team_id);
            let away = by_team.get(&game.away_team_id);
            play(
                rules,
                (game.home_team_id, home.and_then(|team| team.home_total)),
                (game.away_team_id, away.map(|team| team.total)),
            )
        })
        .collect::<Result<_, _>>()?;
    Ok(Results { teams, matches })
}

/// What the rules make of a match between two teams, each with what it counts for.
pub(crate) fn play(
    rules: &Checked,
    (home_team_id, home): (Uuid, Option<i64>),
    (away_team_id, away): (Uuid, Option<i64>),
) -> Result<MatchResult, String> {
    let missing = || format!("match {home_team_id} against {away_team_id}: a team has no total");
    let home = home.ok_or_else(missing)?;
    let away = away.ok_or_else(missing)?;
    let (home_goals, away_goals) =
        rules
            .match_result
            .match_result(home, away)
            .map_err(|error| {
                let hook = Hook::MatchResult.name();
                format!("match {home_team_id} against {away_team_id}: {hook}: {error}")
            })?;
    let Points { win, draw, loss } = rules.rules.points;
    let (home_points, away_points) = match home_goals.cmp(&away_goals) {
        Ordering::Greater => (win, loss),
        Ordering::Equal => (draw, draw),
        Ordering::Less => (loss, win),
    };
    Ok(MatchResult {
        home_goals,
        away_goals,
        home_points,
        away_points,
    })
}

fn score_one(
    rules: &Checked,
    inputs: &ScoringInputs,
    team: &TeamToScore,
) -> Result<TeamResult, FormulaError> {
    let carries_over = rules.rules.lineup.missing() == MissingLineup::ReuseLast;
    let lineup = team
        .lineup
        .as_ref()
        .filter(|lineup| lineup.matchday == inputs.matchday || carries_over)
        .map(fielded);
    let score = score_team(rules, lineup.as_ref(), &inputs.fantavoti, false)?;
    let home_total = inputs
        .matches
        .as_ref()
        .map(|_| score_team(rules, lineup.as_ref(), &inputs.fantavoti, true))
        .transpose()?
        .map(|score| score.total());
    let total = score.total();
    let fielded = match score {
        TeamScore::NoLineup => None,
        TeamScore::Scored { places, .. } => Some(
            places
                .into_iter()
                .map(|place| {
                    let player_id = place.counted()?;
                    Some((player_id, *inputs.fantavoti.get(&player_id)?))
                })
                .collect(),
        ),
    };
    Ok(TeamResult {
        total,
        home_total,
        fielded,
    })
}

fn fielded(lineup: &LineupToScore) -> Fielded<Uuid> {
    let picks = |candidates: &[Candidate]| {
        candidates
            .iter()
            .map(|candidate| Pick {
                id: candidate.player_id,
                role: role(candidate.role),
                held: candidate.held,
            })
            .collect()
    };
    Fielded {
        starters: picks(&lineup.starters),
        bench: picks(&lineup.bench),
    }
}
