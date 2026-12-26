//! One team's matchday: who counts once the bench has covered for the absent, and the total the
//! league's rules make of them.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use crate::Role;
use crate::formula::{Counted, FormulaError};
use crate::roster::RoleCounts;
use crate::rules::{Checked, Rules, Substitutions};

/// A player a lineup names. `P` identifies them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pick<P> {
    pub id: P,
    /// The role the team's roster has them in, or had when it last held them.
    pub role: Role,
    /// Whether the team held them at the matchday's deadline. Someone it did not is absent,
    /// whatever their fantavoto.
    pub held: bool,
}

/// A lineup [`check_lineup`](crate::check_lineup) passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fielded<P> {
    pub starters: Vec<Pick<P>>,
    /// In the order they come on.
    pub bench: Vec<Pick<P>>,
}

/// What became of a starter's place in the team.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place<P> {
    /// The starter counts.
    Starter(P),
    /// The starter was absent and `by`, from the bench, counts instead.
    Replaced { starter: P, by: P },
    /// The starter was absent and nobody counts instead.
    Uncovered(P),
}

impl<P> Place<P> {
    /// The player who counts in this place.
    #[must_use]
    pub fn counted(self) -> Option<P> {
        match self {
            Self::Starter(player) | Self::Replaced { by: player, .. } => Some(player),
            Self::Uncovered(_) => None,
        }
    }
}

/// A team's score for a matchday.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeamScore<P> {
    /// The team fielded nobody, so there was nothing to score.
    NoLineup,
    Scored {
        /// In hundredths.
        total: i64,
        /// One for each starter, in lineup order.
        places: Vec<Place<P>>,
    },
}

impl<P> TeamScore<P> {
    /// The total in hundredths: zero without a lineup.
    #[must_use]
    pub fn total(&self) -> i64 {
        match self {
            Self::NoLineup => 0,
            Self::Scored { total, .. } => *total,
        }
    }
}

/// A player with a fantavoto that counts for the team.
struct Played<P> {
    id: P,
    counted: Counted,
}

/// A starter's place, and who fills it so far.
struct Slot<P> {
    starter: Pick<P>,
    filled: Option<Played<P>>,
}

/// Scores `lineup`, the one that counts for the matchday once the rules' `missing` is applied, on
/// the `fantavoti` in hundredths of everyone who played. The error is `team_score` failing on
/// these players: such a team has no total, not even zero.
pub fn score_team<P: Copy + Ord>(
    rules: &Checked,
    lineup: Option<&Fielded<P>>,
    fantavoti: &BTreeMap<P, i32>,
    home: bool,
) -> Result<TeamScore<P>, FormulaError> {
    let Some(lineup) = lineup else {
        return Ok(TeamScore::NoLineup);
    };
    let played = |pick: &Pick<P>| {
        let points = fantavoti.get(&pick.id).filter(|_| pick.held)?;
        Some(Played {
            id: pick.id,
            counted: Counted {
                role: pick.role,
                fantavoto: i64::from(*points),
            },
        })
    };
    let mut slots: Vec<Slot<P>> = lineup
        .starters
        .iter()
        .map(|starter| Slot {
            starter: *starter,
            filled: played(starter),
        })
        .collect();
    substitute(
        &rules.rules,
        &mut slots,
        lineup.bench.iter().filter_map(played),
    );

    let mut players: Vec<Counted> = on_the_pitch(&slots).collect();
    players.sort_by_key(|player| (player.role, Reverse(player.fantavoto)));
    let total = rules.team_score.team_score(&players, home)?;
    let places = slots
        .into_iter()
        .map(|slot| match (slot.starter.id, slot.filled) {
            (starter, None) => Place::Uncovered(starter),
            (starter, Some(Played { id, .. })) if id == starter => Place::Starter(starter),
            (starter, Some(Played { id, .. })) => Place::Replaced { starter, by: id },
        })
        .collect();
    Ok(TeamScore::Scored { total, places })
}

fn on_the_pitch<P>(slots: &[Slot<P>]) -> impl Iterator<Item = Counted> {
    slots
        .iter()
        .filter_map(|slot| slot.filled.as_ref().map(|player| player.counted))
}

/// Fills the empty `slots` from `bench`, the bench players who played, as [`Substitutions`] says.
fn substitute<P>(rules: &Rules, slots: &mut [Slot<P>], bench: impl Iterator<Item = Played<P>>) {
    let Substitutions::BenchOrder { max, same_role } = rules.substitutions;
    let started: RoleCounts = slots.iter().map(|slot| slot.starter.role).collect();
    let mut left = max;
    for player in bench {
        if left == 0 {
            return;
        }
        let role = player.counted.role;
        let with_player: RoleCounts = on_the_pitch(slots)
            .map(|player| player.role)
            .chain([role])
            .collect();
        let allowed = rules
            .lineup
            .formations
            .iter()
            .map(|formation| RoleCounts::from(*formation))
            .chain([started])
            .any(|formation| with_player.fits_in(formation));
        let replaces = |starter: Role| {
            role == starter || !same_role && role != Role::Goalkeeper && starter != Role::Goalkeeper
        };
        let slot = slots
            .iter_mut()
            .find(|slot| slot.filled.is_none() && replaces(slot.starter.role));
        if let Some(slot) = slot.filter(|_| allowed) {
            slot.filled = Some(player);
            left -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::{Formation, classic};

    /// Goalkeepers are 1 to 9, defenders 11 to 19, midfielders 21 to 29 and forwards 31 to 39.
    fn role(id: u8) -> Role {
        Role::ALL[usize::from(id / 10)]
    }

    fn pick(id: u8) -> Pick<u8> {
        Pick {
            id,
            role: role(id),
            held: true,
        }
    }

    fn fielded(starters: &[u8], bench: &[u8]) -> Fielded<u8> {
        Fielded {
            starters: starters.iter().copied().map(pick).collect(),
            bench: bench.iter().copied().map(pick).collect(),
        }
    }

    const FOUR_FOUR_TWO: [u8; 11] = [1, 11, 12, 13, 14, 21, 22, 23, 24, 31, 32];
    const BENCH: [u8; 7] = [2, 15, 16, 25, 26, 33, 34];

    /// Six for everyone in the lineup, except for the players `but` lists.
    fn sixes(lineup: &Fielded<u8>, but: &[(u8, Option<i32>)]) -> BTreeMap<u8, i32> {
        let mut fantavoti: BTreeMap<u8, i32> = lineup
            .starters
            .iter()
            .chain(&lineup.bench)
            .map(|pick| (pick.id, 600))
            .collect();
        for (player, fantavoto) in but {
            match fantavoto {
                Some(points) => fantavoti.insert(*player, *points),
                None => fantavoti.remove(player),
            };
        }
        fantavoti
    }

    fn classic_rules() -> Checked {
        classic().check().expect("valid")
    }

    fn rules(max: u8, same_role: bool, formations: &[&str]) -> Checked {
        let mut rules = classic();
        rules.substitutions = Substitutions::BenchOrder { max, same_role };
        rules.lineup.formations = formations
            .iter()
            .map(|formation| formation.parse().expect("formation"))
            .collect();
        rules.check().expect("valid")
    }

    /// The total, who replaced whom and who was left uncovered.
    fn summary(
        rules: &Checked,
        lineup: &Fielded<u8>,
        fantavoti: &BTreeMap<u8, i32>,
    ) -> (i64, Vec<(u8, u8)>, Vec<u8>) {
        let score = score_team(rules, Some(lineup), fantavoti, false).expect("score");
        let TeamScore::Scored { total, places } = score else {
            panic!("a team with a lineup is scored");
        };
        let mut replaced = Vec::new();
        let mut uncovered = Vec::new();
        for place in places {
            match place {
                Place::Starter(_) => {}
                Place::Replaced { starter, by } => replaced.push((starter, by)),
                Place::Uncovered(starter) => uncovered.push(starter),
            }
        }
        (total, replaced, uncovered)
    }

    #[test]
    fn a_full_eleven_counts_and_the_bench_does_not() {
        let lineup = fielded(&FOUR_FOUR_TWO, &BENCH);
        let fantavoti = sixes(
            &lineup,
            &[(31, Some(1300)), (1, Some(-50)), (33, Some(1600))],
        );
        assert_eq!(
            score_team(&classic_rules(), Some(&lineup), &fantavoti, false),
            Ok(TeamScore::Scored {
                total: 9 * 600 + 1300 - 50,
                places: FOUR_FOUR_TWO.map(Place::Starter).to_vec(),
            })
        );
    }

    #[test]
    fn the_first_of_the_role_on_the_bench_covers_an_absent_starter() {
        let lineup = fielded(&FOUR_FOUR_TWO, &BENCH);
        for (absent, but, by) in [
            (22, vec![(25, Some(750))], 25),
            (1, vec![(2, Some(750))], 2),
            // 15 did not play, so 16 is the first defender who can come on.
            (12, vec![(15, None), (16, Some(750))], 16),
        ] {
            let but = [but, vec![(absent, None)]].concat();
            assert_eq!(
                summary(&classic_rules(), &lineup, &sixes(&lineup, &but)),
                (10 * 600 + 750, vec![(absent, by)], vec![]),
                "{absent}"
            );
        }
    }

    #[test]
    fn bench_order_decides_and_lineup_order_pairs() {
        let lineup = fielded(&FOUR_FOUR_TWO, &[34, 26, 33, 25]);
        let fantavoti = sixes(&lineup, &[(32, None), (31, None), (23, None)]);
        assert_eq!(
            summary(&classic_rules(), &lineup, &fantavoti),
            (6600, vec![(23, 26), (31, 34), (32, 33)], vec![])
        );
    }

    #[test]
    fn an_absent_starter_nobody_can_cover_leaves_the_team_short() {
        // Two forwards out and one on the bench; then a goalkeeper out with none on the bench.
        for (bench, absent, replaced, uncovered) in [
            (&[2, 15, 25, 33][..], &[31, 32][..], vec![(31, 33)], 32),
            (&[15, 25, 33], &[1], vec![], 1),
        ] {
            let lineup = fielded(&FOUR_FOUR_TWO, bench);
            let but: Vec<_> = absent.iter().map(|player| (*player, None)).collect();
            assert_eq!(
                summary(&classic_rules(), &lineup, &sixes(&lineup, &but)),
                (6000, replaced, vec![uncovered])
            );
        }
    }

    #[test]
    fn nobody_comes_on_past_the_maximum() {
        let lineup = fielded(&FOUR_FOUR_TWO, &BENCH);
        let fantavoti = sixes(&lineup, &[(1, None), (11, None), (21, None), (31, None)]);
        assert_eq!(
            summary(&classic_rules(), &lineup, &fantavoti),
            (6000, vec![(1, 2), (11, 15), (21, 25)], vec![31]),
            "33 played, but would be the fourth"
        );
        let none = rules(0, true, &["4-4-2"]);
        assert_eq!(
            summary(&none, &lineup, &fantavoti),
            (4200, vec![], vec![1, 11, 21, 31])
        );
    }

    #[test]
    fn a_player_the_team_no_longer_held_is_absent() {
        let mut lineup = fielded(&FOUR_FOUR_TWO, &BENCH);
        lineup.starters[5].held = false;
        lineup.bench[3].held = false;
        let fantavoti = sixes(&lineup, &[(21, Some(1500)), (25, Some(1500))]);
        assert_eq!(
            summary(&classic_rules(), &lineup, &fantavoti),
            (6600, vec![(21, 26)], vec![])
        );
    }

    #[test]
    fn no_lineup_scores_zero_without_running_the_formula() {
        let mut rules = classic();
        rules.team_score = "home ? 100 : 200".into();
        let rules = rules.check().expect("valid");
        let score = score_team::<u8>(&rules, None, &BTreeMap::new(), true).expect("score");
        assert_eq!(score, TeamScore::NoLineup);
        assert_eq!(score.total(), 0);

        let lineup = fielded(&FOUR_FOUR_TWO, &BENCH);
        let nobody_played =
            score_team(&rules, Some(&lineup), &BTreeMap::new(), true).expect("score");
        assert_eq!(
            nobody_played,
            TeamScore::Scored {
                total: 100,
                places: FOUR_FOUR_TWO.map(Place::Uncovered).to_vec(),
            },
            "a lineup nobody of which played is still scored"
        );
    }

    #[test]
    fn a_formula_that_fails_on_real_values_is_an_error_and_not_a_zero() {
        let mut rules = classic();
        rules.team_score = "players.map(p, 360000 / p.fantavoto).sum()".into();
        let rules = rules.check().expect("fine on the sample's sixes");
        let lineup = fielded(&FOUR_FOUR_TWO, &BENCH);
        let score = |but| score_team(&rules, Some(&lineup), &sixes(&lineup, but), false);
        assert_eq!(score(&[]).expect("score").total(), 6600);
        let Err(FormulaError::Evaluation(reason)) = score(&[(31, Some(0))]) else {
            panic!("a division by zero has no total");
        };
        assert!(reason.contains("zero"), "{reason}");
    }

    #[test]
    fn a_loop_over_a_map_the_samples_miss_fails_for_the_same_reason_every_time() {
        let lineup = fielded(&FOUR_FOUR_TWO, &BENCH);
        let fantavoti = sixes(&lineup, &[(31, Some(1000))]);
        for (branch, expected) in [
            (
                "players[0].map(key, key == 'role' ? 1 : 2)[0]",
                "cannot loop over a map",
            ),
            ("players[0] + 1", "Unsupported binary operator"),
            ("players[0].sum()", "Unexpected type"),
        ] {
            let mut rules = classic();
            rules.team_score = format!("players.exists(p, p.fantavoto > 900) ? {branch} : 0");
            let rules = rules.check().expect("no sample reaches the branch");
            let reasons: BTreeSet<String> = (0..64)
                .map(|_| {
                    score_team(&rules, Some(&lineup), &fantavoti, false)
                        .expect_err(branch)
                        .to_string()
                })
                .collect();
            assert_eq!(reasons.len(), 1, "{branch}: {reasons:?}");
            assert!(reasons.iter().all(|reason| reason.contains(expected)));
        }
    }

    #[test]
    fn the_formula_sees_who_counts_from_goalkeeper_to_forwards_and_best_first() {
        let mut rules = classic();
        rules.team_score = [
            "players.size() < 11 ? 0 :",
            "players[0].fantavoto + players[1].fantavoto * 10 + players[10].fantavoto * 100",
            "+ (players[0].role == 'goalkeeper' && players[10].role == 'forward' ? 0 : 1)",
            "+ (home ? 100000000 : 0)",
        ]
        .join(" ");
        let rules = rules.check().expect("valid");
        let starters = [32, 24, 14, 1, 31, 11, 21, 12, 22, 13, 23];
        let lineup = fielded(&starters, &[]);
        let fantavoti = sixes(&lineup, &[(1, Some(5)), (13, Some(900)), (32, Some(700))]);
        for (home, bonus) in [(true, 100_000_000), (false, 0)] {
            let score = score_team(&rules, Some(&lineup), &fantavoti, home).expect("score");
            assert_eq!(score.total(), 5 + 900 * 10 + 600 * 100 + bonus);
        }
    }

    #[test]
    fn another_role_comes_on_while_an_allowed_formation_has_room() {
        let usual = [
            "3-4-3", "3-5-2", "4-3-3", "4-4-2", "4-5-1", "5-3-2", "5-4-1",
        ];
        for (formations, bench, absent, replaced, uncovered) in [
            // 3-3-3 fits in 3-4-3; 3-3-4 fits nowhere.
            (
                &usual[..],
                &[33, 34][..],
                &[11, 21][..],
                vec![(11, 33)],
                vec![21],
            ),
            (
                &usual,
                &[33, 25],
                &[11, 21],
                vec![(11, 33), (21, 25)],
                vec![],
            ),
            // A second forward would leave 3-3-4, but the midfielder after them comes on.
            (
                &usual,
                &[33, 34, 25],
                &[11, 21],
                vec![(11, 33), (21, 25)],
                vec![],
            ),
            // Only like for like when no other formation is allowed.
            (&["4-4-2"], &[33, 25, 15], &[11], vec![(11, 15)], vec![]),
            // A goalkeeper only for a goalkeeper, and nobody else for one.
            (&usual, &[2, 33], &[11], vec![(11, 33)], vec![]),
            (&usual, &[33, 25, 2], &[1], vec![(1, 2)], vec![]),
            (&usual, &[33, 25], &[1], vec![], vec![1]),
            (&usual, &[33], &[1, 11], vec![(11, 33)], vec![1]),
        ] {
            let lineup = fielded(&FOUR_FOUR_TWO, bench);
            let but: Vec<_> = absent.iter().map(|player| (*player, None)).collect();
            let (_, on, short) =
                summary(&rules(3, false, formations), &lineup, &sixes(&lineup, &but));
            assert_eq!(
                (on, short),
                (replaced, uncovered),
                "{bench:?} for {absent:?}"
            );
        }
    }

    #[test]
    fn bench_order_can_leave_a_team_shorter_than_another_order_would() {
        let rules = rules(3, false, &["5-3-2", "3-5-2"]);
        let starters = [1, 11, 12, 13, 14, 15, 21, 22, 23, 31, 32];
        for (bench, replaced, uncovered) in [
            // The midfielder commits the team to 3-5-2, which has no room for a defender.
            ([24, 16, 17], vec![(11, 24)], vec![12]),
            ([16, 17, 24], vec![(11, 16), (12, 17)], vec![]),
        ] {
            let lineup = fielded(&starters, &bench);
            let fantavoti = sixes(&lineup, &[(11, None), (12, None)]);
            let (_, on, short) = summary(&rules, &lineup, &fantavoti);
            assert_eq!((on, short), (replaced, uncovered), "{bench:?}");
        }
    }

    #[test]
    fn a_lineup_carried_into_rules_without_its_formation_is_still_covered() {
        let lineup = fielded(&FOUR_FOUR_TWO, &[33, 15]);
        let fantavoti = sixes(&lineup, &[(11, None)]);
        assert_eq!(
            summary(&rules(3, false, &["5-4-1"]), &lineup, &fantavoti),
            (6600, vec![(11, 15)], vec![])
        );
    }

    /// `SplitMix64`: the same cases on every run.
    struct Cases(u64);

    impl Cases {
        fn below(&mut self, limit: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut mixed = self.0;
            mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            mixed ^= mixed >> 31;
            usize::try_from(mixed % limit as u64).expect("below a usize")
        }

        fn shuffled<T: Clone>(&mut self, items: &[T]) -> Vec<T> {
            let mut items = items.to_vec();
            for last in (1..items.len()).rev() {
                items.swap(last, self.below(last + 1));
            }
            items
        }
    }

    struct Case {
        max: u8,
        same_role: bool,
        lineup: Fielded<u8>,
        fantavoti: BTreeMap<u8, i32>,
    }

    /// A lineup Classic allows, in any order, with a random share of absent players.
    fn case(cases: &mut Cases) -> Case {
        let formations = classic().lineup.formations;
        let Formation {
            defenders,
            midfielders,
            forwards,
        } = formations[cases.below(formations.len())];
        let mut starters = Vec::new();
        let mut rest = Vec::new();
        for (line, count) in [
            (1..=3, 1),
            (11..=18, defenders),
            (21..=28, midfielders),
            (31..=36, forwards),
        ] {
            let line = cases.shuffled(&line.collect::<Vec<u8>>());
            let (first, others) = line.split_at(usize::from(count));
            starters.extend_from_slice(first);
            rest.extend_from_slice(others);
        }
        let bench_size = cases.below(8);
        let mut lineup = fielded(
            &cases.shuffled(&starters),
            &cases.shuffled(&rest)[..bench_size],
        );
        let absent_percent = [5, 20, 50, 100][cases.below(4)];
        for pick in lineup.starters.iter_mut().chain(&mut lineup.bench) {
            pick.held = cases.below(100) >= 5;
        }
        let mut fantavoti = BTreeMap::new();
        for id in (1..=36).filter(|id| id % 10 != 0) {
            if cases.below(100) >= absent_percent {
                let points = i32::try_from(cases.below(60)).expect("small") * 50 - 500;
                fantavoti.insert(id, points);
            }
        }
        Case {
            max: u8::try_from(cases.below(8)).expect("small"),
            same_role: cases.below(2) == 0,
            lineup,
            fantavoti,
        }
    }

    #[test]
    fn every_score_keeps_its_promises() {
        const CASES: u32 = 5000;
        let mut cases = Cases(37);
        let mut checked = classic_rules();
        let (mut at_max, mut short, mut other_role, mut goalkeepers) = (0, 0, 0, 0);
        for n in 0..CASES {
            let Case {
                max,
                same_role,
                lineup,
                fantavoti,
            } = case(&mut cases);
            checked.rules.substitutions = Substitutions::BenchOrder { max, same_role };
            let context = format!("case {n}: max {max}, same_role {same_role}, {lineup:?}");
            let score = score_team(&checked, Some(&lineup), &fantavoti, false).expect("score");
            assert_eq!(
                score_team(&checked, Some(&lineup), &fantavoti, false).as_ref(),
                Ok(&score),
                "{context}"
            );
            let TeamScore::Scored { total, places } = score else {
                panic!("{context}");
            };

            let starters: Vec<u8> = places
                .iter()
                .map(|place| match *place {
                    Place::Starter(starter)
                    | Place::Replaced { starter, .. }
                    | Place::Uncovered(starter) => starter,
                })
                .collect();
            let expected: Vec<u8> = lineup.starters.iter().map(|pick| pick.id).collect();
            assert_eq!(starters, expected, "{context}");

            let counted: Vec<u8> = places.iter().filter_map(|place| place.counted()).collect();
            let once: BTreeSet<u8> = counted.iter().copied().collect();
            assert_eq!(once.len(), counted.len(), "nobody counts twice, {context}");
            let playing = |picks: &[Pick<u8>], id: u8| {
                fantavoti.contains_key(&id) && picks.iter().any(|pick| pick.id == id && pick.held)
            };
            let mut substitutions = 0;
            for place in &places {
                match *place {
                    Place::Starter(id) => assert!(playing(&lineup.starters, id), "{context}"),
                    Place::Uncovered(id) => assert!(!playing(&lineup.starters, id), "{context}"),
                    Place::Replaced { starter, by } => {
                        substitutions += 1;
                        assert!(!playing(&lineup.starters, starter), "{context}");
                        assert!(playing(&lineup.bench, by), "{context}");
                        let (on, off) = (role(by), role(starter));
                        assert!(!same_role || on == off, "{context}");
                        assert_eq!(on == Role::Goalkeeper, off == Role::Goalkeeper, "{context}");
                        other_role += u32::from(on != off);
                        goalkeepers += u32::from(on == Role::Goalkeeper);
                    }
                }
            }
            assert!(substitutions <= max, "{context}");
            let fits = |extra: Option<Role>| {
                let roles: RoleCounts = counted.iter().map(|id| role(*id)).chain(extra).collect();
                let mut formations = checked.rules.lineup.formations.iter();
                formations.any(|formation| roles.fits_in((*formation).into()))
            };
            assert!(fits(None), "{context}");
            for id in lineup.bench.iter().map(|pick| pick.id) {
                if substitutions < max && playing(&lineup.bench, id) && !once.contains(&id) {
                    let own_role_absent = places.iter().any(
                        |place| matches!(place, Place::Uncovered(off) if role(*off) == role(id)),
                    );
                    assert!(
                        !if same_role {
                            own_role_absent
                        } else {
                            fits(Some(role(id)))
                        },
                        "{id} could have come on, {context}"
                    );
                }
            }
            let sum: i64 = counted.iter().map(|id| i64::from(fantavoti[id])).sum();
            assert_eq!(total, sum, "{context}");
            at_max += u32::from(max > 0 && substitutions == max);
            short += u32::from(counted.len() < 11);
        }
        for (what, seen) in [
            ("max reached", at_max),
            ("team short", short),
            ("another role on", other_role),
            ("goalkeeper covered", goalkeepers),
        ] {
            assert!(seen > CASES / 50, "{what} only {seen} times");
        }
    }

    #[test]
    fn the_order_of_the_input_does_not_change_the_score() {
        let mut cases = Cases(38);
        let mut rules = classic();
        rules.team_score =
            "players.size() == 0 ? 0 : players[0].fantavoto * 7 + players[players.size() - 1].fantavoto"
                .into();
        let mut checked = rules.check().expect("valid");
        for n in 0..2000 {
            let Case {
                max,
                same_role,
                lineup,
                fantavoti,
            } = case(&mut cases);
            checked.rules.substitutions = Substitutions::BenchOrder { max, same_role };
            let score = score_team(&checked, Some(&lineup), &fantavoti, false).expect("score");

            let pairs: Vec<(u8, i32)> = fantavoti.into_iter().collect();
            let shuffled: BTreeMap<u8, i32> = cases.shuffled(&pairs).into_iter().collect();
            assert_eq!(
                score_team(&checked, Some(&lineup), &shuffled, false).as_ref(),
                Ok(&score),
                "case {n}: the fantavoti"
            );

            let reordered = Fielded {
                starters: cases.shuffled(&lineup.starters),
                bench: lineup.bench,
            };
            let other = score_team(&checked, Some(&reordered), &shuffled, false).expect("score");
            assert_eq!(other.total(), score.total(), "case {n}: the starters");
            assert_eq!(counted(&other), counted(&score), "case {n}: the starters");
        }
    }

    fn counted(score: &TeamScore<u8>) -> BTreeSet<u8> {
        let TeamScore::Scored { places, .. } = score else {
            return BTreeSet::new();
        };
        places.iter().filter_map(|place| place.counted()).collect()
    }
}
