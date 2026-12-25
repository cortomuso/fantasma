//! A team's lineup against the players it holds and its league season's rules.

use crate::Role;
use crate::rules::{Formation, LINEUP, Lineup};

/// Why a team may not field a lineup. `P` identifies a player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unfielded<P> {
    /// This many starters instead of [`LINEUP`].
    Starters(usize),
    /// This many players on the bench, more than the rules allow.
    BenchTooLong(usize),
    /// The player appears twice among the starters and the bench.
    Duplicate(P),
    /// The team does not hold the player.
    NotHeld(P),
    /// This many goalkeepers among the starters instead of one.
    Goalkeepers(u8),
    /// The rules do not allow the starters' formation.
    NotAllowed(Formation),
}

/// The formation a team holding `held` fields with `starters`, in any order, and `bench`, in the
/// order they come on. Any role may sit on the bench.
pub fn check_lineup<P: Copy + Eq>(
    rules: &Lineup,
    held: &[(P, Role)],
    starters: &[P],
    bench: &[P],
) -> Result<Formation, Unfielded<P>> {
    // The sizes first: they bound the searches below, whatever a client sends.
    if starters.len() != usize::from(LINEUP) {
        return Err(Unfielded::Starters(starters.len()));
    }
    if bench.len() > usize::from(rules.bench) {
        return Err(Unfielded::BenchTooLong(bench.len()));
    }
    let players: Vec<P> = starters.iter().chain(bench).copied().collect();
    let mut goalkeepers = 0;
    let mut formation = Formation {
        defenders: 0,
        midfielders: 0,
        forwards: 0,
    };
    for (n, player) in players.iter().enumerate() {
        if players[..n].contains(player) {
            return Err(Unfielded::Duplicate(*player));
        }
        let (_, role) = held
            .iter()
            .find(|(held, _)| held == player)
            .ok_or(Unfielded::NotHeld(*player))?;
        if n < starters.len() {
            *match role {
                Role::Goalkeeper => &mut goalkeepers,
                Role::Defender => &mut formation.defenders,
                Role::Midfielder => &mut formation.midfielders,
                Role::Forward => &mut formation.forwards,
            } += 1;
        }
    }
    if goalkeepers != 1 {
        return Err(Unfielded::Goalkeepers(goalkeepers));
    }
    if !rules.formations.contains(&formation) {
        return Err(Unfielded::NotAllowed(formation));
    }
    Ok(formation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classic;

    /// A full Classic roster: goalkeepers 1 to 3, defenders 11 to 18, midfielders 21 to 28 and
    /// forwards 31 to 36.
    fn roster() -> Vec<(u8, Role)> {
        [
            (Role::Goalkeeper, 1..=3),
            (Role::Defender, 11..=18),
            (Role::Midfielder, 21..=28),
            (Role::Forward, 31..=36),
        ]
        .into_iter()
        .flat_map(|(role, players)| players.map(move |player| (player, role)))
        .collect()
    }

    fn formation(defenders: u8, midfielders: u8, forwards: u8) -> Formation {
        Formation {
            defenders,
            midfielders,
            forwards,
        }
    }

    const FOUR_FOUR_TWO: [u8; 11] = [1, 11, 12, 13, 14, 21, 22, 23, 24, 31, 32];
    const BENCH: [u8; 7] = [2, 15, 16, 25, 26, 33, 34];

    #[test]
    fn a_lineup_fields_the_formation_its_starters_make() {
        let rules = classic().lineup;
        for (starters, bench, expected) in [
            (FOUR_FOUR_TWO, &BENCH[..], formation(4, 4, 2)),
            // The order of the starters means nothing, and a bench may be empty.
            (
                [32, 21, 11, 1, 22, 12, 31, 13, 23, 14, 24],
                &[],
                formation(4, 4, 2),
            ),
            (
                [3, 11, 12, 13, 21, 22, 23, 24, 31, 32, 33],
                &BENCH[..1],
                formation(3, 4, 3),
            ),
            // The bench needs no goalkeeper, nor a mix of roles.
            (
                [1, 11, 12, 13, 14, 15, 21, 22, 23, 24, 31],
                &[32, 33, 34, 35, 36, 25, 26],
                formation(5, 4, 1),
            ),
        ] {
            assert_eq!(
                check_lineup(&rules, &roster(), &starters, bench),
                Ok(expected),
                "{starters:?} {bench:?}"
            );
        }
    }

    #[test]
    fn a_lineup_the_rules_do_not_allow_names_what_is_wrong() {
        let rules = classic().lineup;
        let eleven = &FOUR_FOUR_TWO[..];
        for (starters, bench, expected) in [
            (&eleven[..10], &[][..], Unfielded::Starters(10)),
            (&[], &[], Unfielded::Starters(0)),
            (
                &[1, 11, 12, 13, 14, 21, 22, 23, 24, 31, 32, 33],
                &[],
                Unfielded::Starters(12),
            ),
            (
                eleven,
                &[2, 15, 16, 25, 26, 33, 34, 35],
                Unfielded::BenchTooLong(8),
            ),
            (
                &[1, 11, 12, 13, 14, 21, 22, 23, 24, 31, 31],
                &[],
                Unfielded::Duplicate(31),
            ),
            (eleven, &[33, 15, 33], Unfielded::Duplicate(33)),
            (eleven, &[2, 14], Unfielded::Duplicate(14)),
            (
                &[1, 11, 12, 13, 14, 21, 22, 23, 24, 31, 99],
                &[],
                Unfielded::NotHeld(99),
            ),
            (eleven, &[2, 98], Unfielded::NotHeld(98)),
            (
                &[11, 12, 13, 14, 21, 22, 23, 24, 31, 32, 33],
                &[1],
                Unfielded::Goalkeepers(0),
            ),
            (
                &[1, 2, 11, 12, 13, 21, 22, 23, 24, 31, 32],
                &[],
                Unfielded::Goalkeepers(2),
            ),
            (
                &[1, 11, 12, 21, 22, 23, 24, 25, 31, 32, 33],
                &[],
                Unfielded::NotAllowed(formation(2, 5, 3)),
            ),
        ] {
            assert_eq!(
                check_lineup(&rules, &roster(), starters, bench),
                Err(expected),
                "{starters:?} {bench:?}"
            );
        }
    }

    #[test]
    fn the_rules_set_the_formations_and_the_bench() {
        let mut rules = classic().lineup;
        rules.formations = vec![formation(3, 4, 3)];
        rules.bench = 2;
        assert_eq!(
            check_lineup(&rules, &roster(), &FOUR_FOUR_TWO, &BENCH[..2]),
            Err(Unfielded::NotAllowed(formation(4, 4, 2)))
        );
        assert_eq!(
            check_lineup(&rules, &roster(), &FOUR_FOUR_TWO, &BENCH[..3]),
            Err(Unfielded::BenchTooLong(3))
        );
    }
}
