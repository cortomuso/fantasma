//! The table of a head-to-head competition, from the results of its matches.

use std::cmp::Reverse;

use crate::rules::TieBreaker;

/// One side of a scored match. `T` identifies its team.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Side<T> {
    pub team: T,
    /// The fantavoti that counted for the match, in hundredths.
    pub total: i64,
    pub goals: i64,
    /// Table points, whole.
    pub points: i64,
}

/// A team's row in the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Standing<T> {
    /// From 1. Level teams share it, and the next team's counts them all.
    pub rank: usize,
    pub team: T,
    pub played: u32,
    pub won: u32,
    pub drawn: u32,
    pub lost: u32,
    pub points: i64,
    pub goals_for: i64,
    pub goals_against: i64,
    /// In hundredths.
    pub total: i64,
}

/// The table of `teams` after `matches`, by points and then by `tie_breakers`. Teams level on
/// everything keep the order of `teams`.
#[must_use]
pub fn table<T: Copy + Eq>(
    teams: &[T],
    matches: &[[Side<T>; 2]],
    tie_breakers: [TieBreaker; 4],
) -> Vec<Standing<T>> {
    let rows = teams.iter().map(|&team| row(team, matches)).collect();
    let mut levels = split(vec![rows], |row, _| row.points);
    for tie_breaker in tie_breakers {
        levels = split(levels, |row, level| match tie_breaker {
            TieBreaker::Total => row.total,
            TieBreaker::HeadToHead => sides_of(row.team, matches)
                .filter(|(_, opponent)| level.iter().any(|row| row.team == opponent.team))
                .map(|(side, _)| side.points)
                .sum(),
            TieBreaker::GoalDifference => row.goals_for - row.goals_against,
            TieBreaker::GoalsScored => row.goals_for,
        });
    }
    let mut above = 0;
    for level in &mut levels {
        for row in level.iter_mut() {
            row.rank = above + 1;
        }
        above += level.len();
    }
    levels.concat()
}

/// The team's side of each of its matches, then its opponent's.
fn sides_of<T: Copy + Eq>(
    team: T,
    matches: &[[Side<T>; 2]],
) -> impl Iterator<Item = (Side<T>, Side<T>)> {
    matches
        .iter()
        .flat_map(|&[home, away]| [(home, away), (away, home)])
        .filter(move |(side, _)| side.team == team)
}

fn row<T: Copy + Eq>(team: T, matches: &[[Side<T>; 2]]) -> Standing<T> {
    let mut row = Standing {
        rank: 1,
        team,
        played: 0,
        won: 0,
        drawn: 0,
        lost: 0,
        points: 0,
        goals_for: 0,
        goals_against: 0,
        total: 0,
    };
    for (side, opponent) in sides_of(team, matches) {
        row.played += 1;
        row.won += u32::from(side.goals > opponent.goals);
        row.drawn += u32::from(side.goals == opponent.goals);
        row.lost += u32::from(side.goals < opponent.goals);
        row.points += side.points;
        row.goals_for += side.goals;
        row.goals_against += opponent.goals;
        // A league's formula may return any total.
        row.total = row.total.saturating_add(side.total);
    }
    row
}

/// Splits each group of level teams by `score`, given the team's row and its whole group, the
/// highest first.
fn split<T: Copy>(
    levels: Vec<Vec<Standing<T>>>,
    score: impl Fn(&Standing<T>, &[Standing<T>]) -> i64,
) -> Vec<Vec<Standing<T>>> {
    let mut smaller = Vec::new();
    for level in levels {
        let mut scored: Vec<_> = level.iter().map(|row| (score(row, &level), *row)).collect();
        scored.sort_by_key(|(score, _)| Reverse(*score));
        smaller.extend(
            scored
                .chunk_by(|(one, _), (other, _)| one == other)
                .map(|level| level.iter().map(|(_, row)| *row).collect()),
        );
    }
    smaller
}

#[cfg(test)]
mod tests {
    use super::*;
    use TieBreaker::{GoalDifference, GoalsScored, HeadToHead, Total};

    /// A match between two teams who both total 7000, worth 3, 1 and 0 points.
    fn scored(home: char, goals: (i64, i64), away: char) -> [Side<char>; 2] {
        let side = |team, goals: i64, conceded: i64| Side {
            team,
            total: 7000,
            goals,
            points: match goals.cmp(&conceded) {
                std::cmp::Ordering::Greater => 3,
                std::cmp::Ordering::Equal => 1,
                std::cmp::Ordering::Less => 0,
            },
        };
        [side(home, goals.0, goals.1), side(away, goals.1, goals.0)]
    }

    fn ranks(table: &[Standing<char>]) -> Vec<(usize, char)> {
        table.iter().map(|row| (row.rank, row.team)).collect()
    }

    #[test]
    fn a_row_adds_up_the_teams_matches() {
        let mut matches = [
            scored('A', (2, 1), 'B'),
            scored('C', (3, 0), 'A'),
            scored('A', (1, 1), 'C'),
        ];
        matches[0][0].total = 7250;
        matches[1][1].total = 5900;
        let table = table(&['A', 'B', 'C'], &matches, TieBreaker::DEFAULT);
        assert_eq!(ranks(&table), [(1, 'A'), (2, 'C'), (3, 'B')]);
        assert_eq!(
            table[0],
            Standing {
                rank: 1,
                team: 'A',
                played: 3,
                won: 1,
                drawn: 1,
                lost: 1,
                points: 4,
                goals_for: 3,
                goals_against: 5,
                total: 7250 + 5900 + 7000,
            }
        );
    }

    #[test]
    fn each_tie_breaker_decides_when_it_comes_first() {
        // A to D all have 9 points. A has the best total, B beat the other three, C has the best
        // goal difference and D scored the most goals.
        let mut matches = [
            scored('B', (1, 0), 'A'),
            scored('B', (1, 0), 'C'),
            scored('D', (0, 1), 'B'),
            scored('A', (1, 0), 'C'),
            scored('C', (1, 0), 'D'),
            scored('D', (1, 0), 'A'),
            scored('E', (1, 0), 'B'),
            scored('F', (1, 0), 'B'),
            scored('A', (1, 0), 'E'),
            scored('A', (1, 0), 'F'),
            scored('C', (5, 0), 'E'),
            scored('C', (1, 0), 'F'),
            scored('D', (9, 8), 'E'),
            scored('D', (1, 0), 'F'),
        ];
        matches[8][0].total = 7100;
        for (tie_breakers, first) in [
            ([Total, HeadToHead, GoalDifference, GoalsScored], 'A'),
            ([HeadToHead, Total, GoalDifference, GoalsScored], 'B'),
            ([GoalDifference, Total, HeadToHead, GoalsScored], 'C'),
            ([GoalsScored, Total, HeadToHead, GoalDifference], 'D'),
        ] {
            let table = table(&['F', 'E', 'D', 'C', 'B', 'A'], &matches, tie_breakers);
            assert_eq!(ranks(&table)[0], (1, first), "{tie_breakers:?}");
            assert!(table[..4].iter().all(|row| row.points == 9));
        }
    }

    #[test]
    fn head_to_head_counts_only_the_matches_among_the_level_teams() {
        // Each of A, B and C has 6 points. Among them A has 6, B 3 and C none, while D beat A.
        let mut matches = vec![
            scored('A', (1, 0), 'B'),
            scored('C', (0, 1), 'A'),
            scored('B', (1, 0), 'C'),
            scored('D', (9, 0), 'A'),
            scored('B', (1, 0), 'D'),
            scored('C', (5, 0), 'D'),
            scored('C', (5, 0), 'D'),
        ];
        let head_to_head_first = [HeadToHead, GoalDifference, GoalsScored, Total];
        let teams = ['D', 'C', 'B', 'A'];
        assert_eq!(
            ranks(&table(&teams, &matches, head_to_head_first)),
            [(1, 'A'), (2, 'B'), (3, 'C'), (4, 'D')]
        );

        // Once the totals set A apart, only the match between B and C counts. B took 6 points
        // from A, which would have put it first.
        matches = vec![
            scored('B', (1, 0), 'A'),
            scored('A', (0, 1), 'B'),
            scored('C', (1, 0), 'B'),
            scored('A', (1, 0), 'D'),
            scored('A', (1, 0), 'D'),
            scored('C', (1, 0), 'D'),
        ];
        for side in matches.iter_mut().flatten() {
            side.total = match side.team {
                'A' => 9000,
                // Two matches to B's three.
                'C' => 10500,
                _ => 7000,
            };
        }
        assert_eq!(
            ranks(&table(&teams, &matches, TieBreaker::DEFAULT)),
            [(1, 'A'), (2, 'C'), (3, 'B'), (4, 'D')]
        );
    }

    #[test]
    fn teams_head_to_head_leaves_level_go_to_the_next_tie_breaker() {
        // All have 9 points. Among them A has 9, and B and C 3 each: B beat C, but C has the
        // better goal difference.
        let matches = [
            scored('A', (1, 0), 'B'),
            scored('A', (1, 0), 'B'),
            scored('A', (1, 0), 'C'),
            scored('C', (1, 0), 'A'),
            scored('B', (1, 0), 'C'),
            scored('B', (1, 0), 'D'),
            scored('B', (1, 0), 'D'),
            scored('C', (5, 0), 'D'),
            scored('C', (5, 0), 'D'),
        ];
        assert_eq!(
            ranks(&table(
                &['A', 'B', 'C', 'D'],
                &matches,
                [HeadToHead, GoalDifference, GoalsScored, Total]
            )),
            [(1, 'A'), (2, 'C'), (3, 'B'), (4, 'D')]
        );
    }

    #[test]
    fn level_teams_share_a_rank_in_the_order_of_the_draw() {
        let teams = ['C', 'A', 'D', 'B'];
        assert_eq!(
            ranks(&table(&teams, &[], TieBreaker::DEFAULT)),
            teams.map(|team| (1, team))
        );
        let matches = [
            scored('A', (1, 0), 'B'),
            scored('A', (1, 0), 'B'),
            scored('C', (1, 1), 'D'),
        ];
        assert_eq!(
            ranks(&table(&teams, &matches, TieBreaker::DEFAULT)),
            [(1, 'A'), (2, 'C'), (2, 'D'), (4, 'B')]
        );
    }
}
