//! Who meets whom in each round of a head-to-head competition: the calendar Fantasma draws, and
//! the checks on one a league brings.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::cup::Groups;

/// How a competition is played.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Format {
    /// Every team meets the others in turn, and points make the table.
    Championship {},
    /// A knockout, after a group stage when there are `groups`. The winners meet again until one
    /// is left. A tie goes to the team with more goals, then with the higher total, then to the
    /// better seed.
    Cup {
        /// The matches of each knockout tie. The better seed is at home in the last.
        #[schema(minimum = 1, maximum = 2)]
        legs: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        groups: Option<Groups>,
    },
    /// Each matchday places the teams by their totals and gives points for it.
    FormulaOne {
        /// What each place gives, the first place first. They never increase, and a place beyond
        /// them gives none.
        #[schema(min_items = 1, max_items = 50, maximum = 1000)]
        points: Vec<u16>,
    },
}

/// `T` identifies a team.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Match<T> {
    pub home: T,
    pub away: T,
}

/// The matches of each of `rounds` rounds where `teams`, in the order of the draw, all meet each
/// other as evenly as the rounds allow, home and away. With an odd number of teams one rests each
/// round, and has no match in it.
///
/// This is the circle method: the last place stays while the others move by one each round, and
/// with an odd number of teams the last place is empty. A leg has every pair once, and the next
/// leg repeats it with home and away swapped.
#[must_use]
pub fn round_robin<T: Copy>(teams: &[T], rounds: usize) -> Vec<Vec<Match<T>>> {
    let pairs = teams.len().div_ceil(2);
    let leg = (2 * pairs).max(2) - 1;
    let round = |n: usize| {
        let turn = n % leg;
        let second_leg = n / leg % 2 == 1;
        (0..pairs)
            .filter_map(|pair| {
                let (one, other, one_at_home) = if pair == 0 {
                    (turn, leg, turn.is_multiple_of(2))
                } else {
                    let ahead = (turn + pair) % leg;
                    let behind = (turn + leg - pair) % leg;
                    (ahead, behind, pair % 2 == 1)
                };
                let (one, other) = (*teams.get(one)?, *teams.get(other)?);
                Some(if one_at_home == second_leg {
                    Match {
                        home: other,
                        away: one,
                    }
                } else {
                    Match {
                        home: one,
                        away: other,
                    }
                })
            })
            .collect()
    };
    (0..rounds).map(round).collect()
}

/// A round of a competition and the matchday whose lineups play it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Round<T> {
    pub matchday: i16,
    pub matches: Vec<Match<T>>,
}

/// Why a competition may not play its rounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unplayable<T> {
    /// Two rounds are on this matchday.
    RepeatedMatchday(i16),
    /// The team does not take part.
    NotTakingPart(T),
    /// The team meets itself.
    AgainstItself(T),
    /// The team has two matches in the round of this matchday.
    PlaysTwice { team: T, matchday: i16 },
}

/// Whether `teams` can play `rounds`. A team without a match in a round rests.
pub fn check_rounds<T: Copy + Eq>(teams: &[T], rounds: &[Round<T>]) -> Result<(), Unplayable<T>> {
    let mut matchdays = BTreeSet::new();
    for &Round {
        matchday,
        ref matches,
    } in rounds
    {
        if !matchdays.insert(matchday) {
            return Err(Unplayable::RepeatedMatchday(matchday));
        }
        let mut playing = Vec::new();
        for &Match { home, away } in matches {
            if home == away {
                return Err(Unplayable::AgainstItself(home));
            }
            for team in [home, away] {
                if !teams.contains(&team) {
                    return Err(Unplayable::NotTakingPart(team));
                }
                if playing.contains(&team) {
                    return Err(Unplayable::PlaysTwice { team, matchday });
                }
                playing.push(team);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches<const N: usize>(pairs: [(u8, u8); N]) -> Vec<Match<u8>> {
        pairs.map(|(home, away)| Match { home, away }).to_vec()
    }

    /// The most `counts` differ by.
    fn spread(counts: impl Iterator<Item = i32> + Clone) -> i32 {
        counts.clone().max().expect("counts") - counts.min().expect("counts")
    }

    /// Checks what a league expects of the calendar of teams 0 to `n - 1`.
    fn check(n: usize, rounds: usize) {
        let teams: Vec<usize> = (0..n).collect();
        let calendar = round_robin(&teams, rounds);
        let case = format!("{n} teams, {rounds} rounds");
        assert_eq!(calendar, round_robin(&teams, rounds), "{case}: same order");
        assert_eq!(calendar.len(), rounds, "{case}");

        // Matches of the row's team at home to the column's.
        let mut hosted = vec![vec![0_i32; n]; n];
        // Each team's matches in order, 1 at home and -1 away.
        let mut sides = vec![vec![]; n];
        for matches in &calendar {
            assert_eq!(matches.len(), n / 2, "{case}: only an odd team rests");
            let playing: BTreeSet<usize> = matches.iter().flat_map(|m| [m.home, m.away]).collect();
            assert_eq!(playing.len(), 2 * matches.len(), "{case}: one match each");
            for &Match { home, away } in matches {
                hosted[home][away] += 1;
                sides[home].push(1);
                sides[away].push(-1);
            }
        }

        let pairs = (0..n).flat_map(|one| (0..one).map(move |other| (one, other)));
        let meetings = pairs
            .clone()
            .map(|(one, other)| hosted[one][other] + hosted[other][one]);
        assert!(spread(meetings) <= 1, "{case}: meetings");
        for (one, other) in pairs {
            let more_at_home = hosted[one][other] - hosted[other][one];
            assert!(more_at_home.abs() <= 1, "{case}: {one} against {other}");
        }
        let played = sides
            .iter()
            .map(|sides| i32::try_from(sides.len()).expect("few"));
        assert!(spread(played) <= 1, "{case}: rests");

        let leg = if n.is_multiple_of(2) { n - 1 } else { n };
        let most_at_home = if rounds.is_multiple_of(2 * leg) { 0 } else { 2 };
        let longest = if n.is_multiple_of(2) { 3 } else { 2 };
        for (team, sides) in sides.iter().enumerate() {
            let more_at_home: i32 = sides.iter().sum();
            assert!(more_at_home.abs() <= most_at_home, "{case}: team {team}");
            let in_a_row = sides.chunk_by(|a, b| a == b).map(<[_]>::len).max();
            assert!(in_a_row <= Some(longest), "{case}: team {team} in a row");
        }
    }

    #[test]
    fn every_calendar_is_balanced() {
        for teams in 2..=50 {
            for rounds in 1..=38 {
                check(teams, rounds);
            }
        }
    }

    #[test]
    fn a_second_leg_swaps_home_and_away_and_an_odd_team_rests() {
        assert_eq!(
            round_robin(&[1, 2, 3, 4], 4),
            [
                matches([(1, 4), (2, 3)]),
                matches([(4, 2), (3, 1)]),
                matches([(3, 4), (1, 2)]),
                matches([(4, 1), (3, 2)]),
            ]
        );
        assert_eq!(
            round_robin(&[1, 2, 3], 4),
            [
                matches([(2, 3)]),
                matches([(3, 1)]),
                matches([(1, 2)]),
                matches([(3, 2)]),
            ]
        );
    }

    #[test]
    fn a_team_alone_meets_nobody() {
        for teams in [&[][..], &[1]] {
            assert_eq!(round_robin(teams, 2), [vec![], vec![]]);
        }
    }

    #[test]
    fn a_league_may_bring_its_own_rounds() {
        let teams = [1, 2, 3, 4, 5];
        let round = |matchday, matches| Round { matchday, matches };
        let first = round(3, matches([(1, 2), (3, 4)]));
        for (second, expected) in [
            // Who meets whom again, and how many rest, is up to the league.
            (round(4, matches([(1, 2)])), Ok(())),
            (round(4, vec![]), Ok(())),
            (
                round(3, matches([(5, 1)])),
                Err(Unplayable::RepeatedMatchday(3)),
            ),
            (
                round(4, matches([(1, 2), (3, 6)])),
                Err(Unplayable::NotTakingPart(6)),
            ),
            (
                round(4, matches([(1, 2), (3, 3)])),
                Err(Unplayable::AgainstItself(3)),
            ),
            (
                round(4, matches([(1, 2), (3, 1)])),
                Err(Unplayable::PlaysTwice {
                    team: 1,
                    matchday: 4,
                }),
            ),
        ] {
            let rounds = [first.clone(), second];
            assert_eq!(check_rounds(&teams, &rounds), expected, "{rounds:?}");
        }
    }
}
