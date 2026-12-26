//! How a cup is laid out: its groups, its bracket and who wins a tie.

use std::fmt;
use std::ops::Range;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::calendar::{Match, round_robin};
use crate::table::{Side, Standing};

/// The group stage before the knockout. Teams enter the groups in seed order, forward then
/// backward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Groups {
    #[schema(minimum = 1)]
    pub count: u8,
    /// How many times each pair of a group meets.
    #[schema(minimum = 1, maximum = 2)]
    pub legs: u8,
    /// How many teams of each group go through.
    #[schema(minimum = 1)]
    pub qualifiers: u8,
}

/// Why these teams cannot play a cup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Infeasible {
    Legs,
    /// The smallest group has fewer than two teams, or there is no group.
    GroupCount,
    /// More than the smallest group has, or fewer than two in all.
    Qualifiers,
}

impl fmt::Display for Infeasible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Legs => "a cup has 1 or 2 legs, in the groups too",
            Self::GroupCount => "a cup with groups has at least 1, and each has at least 2 teams",
            Self::Qualifiers => {
                "at least 2 teams go through in all, and no more of a group than the smallest has"
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Groups,
    Knockout {
        /// The places of the stage, those left empty by byes included.
        teams: usize,
    },
}

/// Two teams that meet for a place in the next stage, or one that has it already.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tie<T> {
    pub better_seed: T,
    /// `None` when `better_seed` has a bye.
    pub other: Option<T>,
}

/// What told the teams of a tie apart. The first that does counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DecidedBy {
    /// More goals over the legs.
    Goals,
    /// More fantavoti over the legs, with what the rules add for playing at home.
    Total,
    /// The better seed.
    Seed,
}

/// A cup these teams can play.
#[derive(Debug, Clone, Copy)]
pub struct Cup {
    teams: usize,
    legs: usize,
    groups: Option<Groups>,
}

impl Cup {
    /// A cup of `teams` teams, with `legs` matches in each knockout tie.
    pub fn new(legs: u8, groups: Option<Groups>, teams: usize) -> Result<Self, Infeasible> {
        if ![Some(legs), groups.map(|groups| groups.legs)]
            .into_iter()
            .flatten()
            .all(|legs| matches!(legs, 1 | 2))
        {
            return Err(Infeasible::Legs);
        }
        if let Some(groups) = groups {
            let count = usize::from(groups.count);
            let qualifiers = usize::from(groups.qualifiers);
            let smallest = teams.checked_div(count).unwrap_or(0);
            if smallest < 2 {
                return Err(Infeasible::GroupCount);
            }
            if qualifiers == 0 || qualifiers > smallest || count * qualifiers < 2 {
                return Err(Infeasible::Qualifiers);
            }
        }
        Ok(Self {
            teams,
            legs: legs.into(),
            groups,
        })
    }

    /// Each stage and its rounds, counted from 0.
    #[must_use]
    pub fn stages(&self) -> Vec<(Stage, Range<usize>)> {
        let mut stages = Vec::new();
        let mut rounds = 0;
        let mut entering = self.teams;
        if let Some(groups) = self.groups {
            let count = usize::from(groups.count);
            rounds = usize::from(groups.legs) * leg_rounds(self.teams.div_ceil(count));
            stages.push((Stage::Groups, 0..rounds));
            entering = count * usize::from(groups.qualifiers);
        }
        let mut teams = entering.next_power_of_two();
        while teams > 1 {
            stages.push((Stage::Knockout { teams }, rounds..rounds + self.legs));
            rounds += self.legs;
            teams /= 2;
        }
        stages
    }

    #[must_use]
    pub fn rounds(&self) -> usize {
        self.stages().last().map_or(0, |(_, rounds)| rounds.end)
    }

    /// The teams of each group, in seed order. None without groups.
    #[must_use]
    pub fn groups<T: Copy>(&self, seeds: &[T]) -> Vec<Vec<T>> {
        let Some(Groups { count, .. }) = self.groups else {
            return Vec::new();
        };
        let count = usize::from(count);
        let mut groups = vec![Vec::new(); count];
        for (n, team) in seeds.iter().enumerate() {
            let place = n % count;
            let forward = (n / count).is_multiple_of(2);
            groups[if forward { place } else { count - 1 - place }].push(*team);
        }
        groups
    }

    /// The matches of each round of the group stage. A smaller group ends earlier.
    #[must_use]
    pub fn group_rounds<T: Copy>(&self, seeds: &[T]) -> Vec<Vec<Match<T>>> {
        let legs = self.groups.map_or(0, |groups| usize::from(groups.legs));
        let mut rounds = Vec::new();
        for group in self.groups(seeds) {
            let calendar = round_robin(&group, legs * leg_rounds(group.len()));
            rounds.resize_with(rounds.len().max(calendar.len()), Vec::new);
            for (round, matches) in rounds.iter_mut().zip(calendar) {
                round.extend(matches);
            }
        }
        rounds
    }

    /// Who goes through from the tables of the groups, in seed order for the knockout: the first
    /// of each group, then the second of each.
    #[must_use]
    pub fn qualified<T: Copy>(&self, tables: &[Vec<Standing<T>>]) -> Vec<T> {
        let qualifiers = self.groups.map_or(0, |groups| groups.qualifiers.into());
        (0..qualifiers)
            .flat_map(|place| tables.iter().filter_map(move |table| table.get(place)))
            .map(|standing| standing.team)
            .collect()
    }

    /// The matches of each leg, in the order of `ties`. The better seed is at home in the last.
    #[must_use]
    pub fn legs<T: Copy>(&self, ties: &[Tie<T>]) -> Vec<Vec<(T, Option<T>)>> {
        (1..=self.legs)
            .map(|leg| {
                ties.iter()
                    .map(|tie| match tie.other {
                        Some(other) if leg < self.legs => (other, Some(tie.better_seed)),
                        other => (tie.better_seed, other),
                    })
                    .collect()
            })
            .collect()
    }
}

/// The rounds in which `teams` teams all meet once.
fn leg_rounds(teams: usize) -> usize {
    if teams.is_multiple_of(2) {
        teams.saturating_sub(1)
    } else {
        teams
    }
}

/// The seeds of the first stage of a bracket of `places`, from 0. The winners of each two pairs
/// in a row meet next, and the two best seeds are in different halves.
fn bracket(places: usize) -> Vec<usize> {
    let mut seeds = vec![0];
    while seeds.len() < places {
        let last = 2 * seeds.len() - 1;
        seeds = seeds.iter().flat_map(|seed| [*seed, last - seed]).collect();
    }
    seeds
}

/// The first knockout stage of `seeds`. The best have a bye when they do not fill the bracket.
#[must_use]
pub fn first_ties<T: Copy>(seeds: &[T]) -> Vec<Tie<T>> {
    bracket(seeds.len().next_power_of_two())
        .chunks(2)
        .filter_map(|pair| {
            Some(Tie {
                better_seed: *seeds.get(*pair.first()?)?,
                other: pair.get(1).and_then(|seed| seeds.get(*seed)).copied(),
            })
        })
        .collect()
}

/// The stage after the one that `winners` won, in the order of its ties. `first` is the first
/// knockout stage, which says who has the better seed.
#[must_use]
pub fn next_ties<T: Copy + Eq>(first: &[Tie<T>], winners: &[T]) -> Vec<Tie<T>> {
    let seeds = bracket(2 * first.len());
    let seed = |team: T| {
        first
            .iter()
            .flat_map(|tie| [Some(tie.better_seed), tie.other])
            .zip(&seeds)
            .find_map(|(place, seed)| (place == Some(team)).then_some(*seed))
    };
    winners
        .as_chunks()
        .0
        .iter()
        .map(|&[one, other]| {
            let (better_seed, other) = if seed(one) <= seed(other) {
                (one, other)
            } else {
                (other, one)
            };
            Tie {
                better_seed,
                other: Some(other),
            }
        })
        .collect()
}

/// Who goes through after `legs`, each with the side at home first, and why. `None` without legs.
#[must_use]
pub fn winner<T: Copy + Eq>(legs: &[[Side<T>; 2]]) -> Option<(T, DecidedBy)> {
    let [home, away] = legs.last()?;
    let lead = |value: fn(&Side<T>) -> i64| {
        legs.iter()
            .flatten()
            .map(|side| {
                if side.team == home.team {
                    value(side)
                } else {
                    -value(side)
                }
            })
            .sum::<i64>()
    };
    let goals = lead(|side| side.goals);
    let total = lead(|side| side.total);
    let (lead, decided_by) = if goals != 0 {
        (goals, DecidedBy::Goals)
    } else if total != 0 {
        (total, DecidedBy::Total)
    } else {
        (0, DecidedBy::Seed)
    };
    let winner = if lead < 0 { away.team } else { home.team };
    Some((winner, decided_by))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn groups(count: u8, legs: u8, qualifiers: u8) -> Groups {
        Groups {
            count,
            legs,
            qualifiers,
        }
    }

    fn cup(legs: u8, groups: Option<Groups>, teams: usize) -> Cup {
        Cup::new(legs, groups, teams).expect("feasible")
    }

    fn tie(better_seed: usize, other: impl Into<Option<usize>>) -> Tie<usize> {
        Tie {
            better_seed,
            other: other.into(),
        }
    }

    fn side(team: char, total: i64, goals: i64) -> Side<char> {
        Side {
            team,
            total,
            goals,
            points: 0,
        }
    }

    /// The ties of each stage of a bracket of the seeds 1 to `teams`, when `wins` picks the winners.
    fn play(teams: usize, wins: impl Fn(usize, usize) -> usize) -> Vec<Vec<Tie<usize>>> {
        let seeds: Vec<usize> = (1..=teams).collect();
        let first = first_ties(&seeds);
        let mut stages = vec![first.clone()];
        while let Some(ties) = stages.last().filter(|ties| ties.len() > 1) {
            let winners: Vec<_> = ties
                .iter()
                .map(|tie| {
                    tie.other
                        .map_or(tie.better_seed, |other| wins(tie.better_seed, other))
                })
                .collect();
            stages.push(next_ties(&first, &winners));
        }
        stages
    }

    #[test]
    fn ten_teams_play_a_bracket_of_sixteen() {
        assert_eq!(
            first_ties(&(1..=10).collect::<Vec<_>>()),
            [
                tie(1, None),
                tie(8, 9),
                tie(4, None),
                tie(5, None),
                tie(2, None),
                tie(7, 10),
                tie(3, None),
                tie(6, None),
            ]
        );
    }

    #[test]
    fn every_bracket_gives_byes_to_the_best_and_keeps_the_first_two_apart() {
        for teams in 2..=50 {
            let stages = play(teams, usize::min);
            let first = &stages[0];
            let entered: Vec<_> = first
                .iter()
                .flat_map(|tie| [Some(tie.better_seed), tie.other])
                .flatten()
                .collect();
            assert_eq!(entered.len(), teams, "{teams} teams enter once");
            assert_eq!(
                entered.iter().copied().collect::<BTreeSet<_>>(),
                (1..=teams).collect(),
                "{teams} teams"
            );
            let byes: BTreeSet<_> = first
                .iter()
                .filter(|tie| tie.other.is_none())
                .map(|tie| tie.better_seed)
                .collect();
            let empty = teams.next_power_of_two() - teams;
            assert_eq!(byes, (1..=empty).collect(), "{teams} teams");
            for (n, ties) in stages.iter().enumerate() {
                let is_final = n == stages.len() - 1;
                assert_eq!(ties.contains(&tie(1, 2)), is_final, "{teams} teams");
            }
            let rounds: usize = cup(1, None, teams).rounds();
            assert_eq!(stages.len(), rounds, "{teams} teams");
        }
    }

    #[test]
    fn the_better_seed_is_named_first_whoever_wins() {
        for teams in 2..=50 {
            for ties in play(teams, usize::max) {
                for tie in ties {
                    assert!(tie.other.is_none_or(|other| tie.better_seed < other));
                }
            }
        }
    }

    #[test]
    fn the_better_seed_is_at_home_in_the_last_leg() {
        let ties = [tie(1, None), tie(2, 3)];
        assert_eq!(
            cup(1, None, 3).legs(&ties),
            [[(1, None), (2, Some(3))].to_vec()]
        );
        assert_eq!(
            cup(2, None, 3).legs(&ties),
            [
                [(1, None), (3, Some(2))].to_vec(),
                [(1, None), (2, Some(3))].to_vec()
            ]
        );
    }

    #[test]
    fn goals_then_the_total_then_the_seed_decide_a_tie() {
        use DecidedBy::{Goals, Seed, Total};
        // A has the better seed, so it is at home in the last leg.
        for (legs, expected) in [
            (vec![[side('A', 60, 0), side('B', 70, 1)]], ('B', Goals)),
            (vec![[side('A', 60, 1), side('B', 61, 1)]], ('B', Total)),
            (vec![[side('A', 62, 1), side('B', 61, 1)]], ('A', Total)),
            (vec![[side('A', 60, 1), side('B', 60, 1)]], ('A', Seed)),
            (
                vec![
                    [side('B', 60, 2), side('A', 90, 0)],
                    [side('A', 60, 1), side('B', 60, 0)],
                ],
                ('B', Goals),
            ),
            (
                vec![
                    [side('B', 70, 2), side('A', 60, 1)],
                    [side('A', 65, 1), side('B', 60, 0)],
                ],
                ('B', Total),
            ),
            (
                vec![
                    [side('B', 70, 2), side('A', 60, 1)],
                    [side('A', 70, 1), side('B', 60, 0)],
                ],
                ('A', Seed),
            ),
        ] {
            assert_eq!(winner(&legs), Some(expected), "{legs:?}");
        }
        assert_eq!(winner::<char>(&[]), None);
    }

    #[test]
    fn unequal_groups_share_the_rounds_and_the_smaller_ends_earlier() {
        let cup = cup(1, Some(groups(2, 2, 2)), 7);
        let seeds = [1, 2, 3, 4, 5, 6, 7];
        assert_eq!(cup.groups(&seeds), [vec![1, 4, 5], vec![2, 3, 6, 7]]);
        let rounds = cup.group_rounds(&seeds);
        assert_eq!(
            rounds.iter().map(Vec::len).collect::<Vec<_>>(),
            [3, 3, 3, 3, 3, 3]
        );

        let cup = Cup::new(1, Some(groups(2, 1, 2)), 9).expect("feasible");
        let seeds: Vec<usize> = (1..=9).collect();
        assert_eq!(cup.groups(&seeds), [vec![1, 4, 5, 8, 9], vec![2, 3, 6, 7]]);
        assert_eq!(
            cup.group_rounds(&seeds)
                .iter()
                .map(Vec::len)
                .collect::<Vec<_>>(),
            [4, 4, 4, 2, 2]
        );
        assert_eq!(
            cup.stages(),
            [
                (Stage::Groups, 0..5),
                (Stage::Knockout { teams: 4 }, 5..6),
                (Stage::Knockout { teams: 2 }, 6..7),
            ]
        );
    }

    #[test]
    fn eight_teams_over_two_legs_need_six_matchdays() {
        assert_eq!(cup(2, None, 8).rounds(), 6);
        assert_eq!(cup(1, None, 2).rounds(), 1);
        assert_eq!(cup(2, Some(groups(2, 1, 2)), 10).rounds(), 5 + 2 * 2);
    }

    #[test]
    fn two_four_or_eight_groups_do_not_meet_again_at_once() {
        for count in [2, 4, 8] {
            for teams in 2 * count..=50 {
                for qualifiers in 1..=teams / count {
                    let few = |n: usize| u8::try_from(n).expect("few");
                    let cup = cup(1, Some(groups(few(count), 1, few(qualifiers))), teams);
                    let seeds: Vec<usize> = (0..teams).collect();
                    let groups = cup.groups(&seeds);
                    let tables: Vec<_> = groups
                        .iter()
                        .map(|group| crate::table(group, &[], crate::TieBreaker::DEFAULT))
                        .collect();
                    let through = cup.qualified(&tables);
                    let expected: BTreeSet<_> = groups
                        .iter()
                        .flat_map(|group| &group[..qualifiers])
                        .collect();
                    assert_eq!(through.iter().collect::<BTreeSet<_>>(), expected);
                    assert_eq!(through.len(), count * qualifiers);
                    let group = |team| groups.iter().position(|group| group.contains(&team));
                    for tie in first_ties(&through) {
                        assert_ne!(
                            Some(group(tie.better_seed)),
                            tie.other.map(group),
                            "{count} groups, {qualifiers} of each, {teams} teams"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_cup_the_teams_cannot_play_is_infeasible() {
        for (legs, groups, teams, why) in [
            (0, None, 8, Infeasible::Legs),
            (3, None, 8, Infeasible::Legs),
            (1, Some(groups(2, 3, 2)), 8, Infeasible::Legs),
            (1, Some(groups(0, 1, 2)), 8, Infeasible::GroupCount),
            (1, Some(groups(3, 1, 1)), 5, Infeasible::GroupCount),
            (1, Some(groups(2, 1, 0)), 8, Infeasible::Qualifiers),
            (1, Some(groups(2, 1, 3)), 5, Infeasible::Qualifiers),
            (1, Some(groups(1, 1, 1)), 5, Infeasible::Qualifiers),
        ] {
            assert_eq!(Cup::new(legs, groups, teams).err(), Some(why));
        }
    }
}
