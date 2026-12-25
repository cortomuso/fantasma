use std::collections::BTreeMap;

use divan::{Bencher, black_box};
use fantasma_domain::{
    Checked, Fielded, Pick, Place, Role, Rules, Substitutions, TeamScore, classic, score_team,
};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// As wide as the player ids the store holds.
type Player = u128;

const TEAMS: u128 = 10;
const ROSTER: u128 = 25;
/// Everyone who played in a Serie A matchday: ten matches, up to sixteen on each side.
const PLAYED: u128 = 320;

fn main() {
    divan::main();
}

/// Spreads ids the way random ones are, so lookups walk the whole set.
fn player(n: u128) -> Player {
    n.wrapping_mul(0x9e37_79b9_7f4a_7c15_f39c_c060_5ced_c835)
}

struct Matchday {
    lineups: Vec<Fielded<Player>>,
    fantavoti: BTreeMap<Player, i32>,
}

/// Ten Classic rosters. Every team starts a 4-4-2 whose first defender and first midfielder did
/// not play, with the first defender on the bench out too, so two substitutes come on.
fn matchday() -> Matchday {
    let mut fantavoti: BTreeMap<Player, i32> = (0..PLAYED)
        .zip((400..1200).step_by(50).cycle())
        .map(|(n, fantavoto)| (player(n), fantavoto))
        .collect();
    let lineups = (0..TEAMS)
        .map(|team| {
            let pick = |role, n: u128| Pick {
                id: player(team * ROSTER + n),
                role,
                held: true,
            };
            let line = |role, from, count| (from..from + count).map(move |n| pick(role, n));
            let starters: Vec<_> = line(Role::Goalkeeper, 0, 1)
                .chain(line(Role::Defender, 3, 4))
                .chain(line(Role::Midfielder, 11, 4))
                .chain(line(Role::Forward, 19, 2))
                .collect();
            let bench: Vec<_> = line(Role::Goalkeeper, 1, 1)
                .chain(line(Role::Defender, 7, 2))
                .chain(line(Role::Midfielder, 15, 2))
                .chain(line(Role::Forward, 21, 2))
                .collect();
            for absent in [starters[1], starters[5], bench[1]] {
                fantavoti.remove(&absent.id);
            }
            Fielded { starters, bench }
        })
        .collect();
    Matchday { lineups, fantavoti }
}

fn score(rules: &Checked, matchday: &Matchday) -> Vec<TeamScore<Player>> {
    matchday
        .lineups
        .iter()
        .map(|lineup| score_team(rules, Some(lineup), &matchday.fantavoti, false))
        .collect::<Result<_, _>>()
        .expect("the formula works on these fantavoti")
}

fn rules(same_role: bool) -> Rules {
    Rules {
        substitutions: Substitutions::BenchOrder { max: 3, same_role },
        ..classic()
    }
}

fn check(scores: &[TeamScore<Player>]) {
    assert_eq!(scores.len(), 10);
    for score in scores {
        let TeamScore::Scored { total, places } = score else {
            panic!("every team has a lineup");
        };
        let on = |place: &&Place<Player>| matches!(place, Place::Replaced { .. });
        assert_eq!(places.iter().filter(on).count(), 2);
        assert!(*total > 11 * 400, "{total}");
    }
}

/// A league matchday has a budget of 1 ms (#11).
#[divan::bench(args = [true, false])]
fn league_matchday(bencher: Bencher, same_role: bool) {
    let rules = rules(same_role).check().expect("valid");
    let matchday = matchday();
    check(&score(&rules, &matchday));
    bencher.bench(|| score(black_box(&rules), black_box(&matchday)));
}

/// The same from the stored document, for a scorer that keeps no compiled rules.
#[divan::bench]
fn league_matchday_from_json(bencher: Bencher) {
    let document = serde_json::to_vec(&rules(true)).expect("json");
    let matchday = matchday();
    bencher.bench(|| {
        let rules = Rules::from_json(black_box(&document)).expect("valid");
        score(&rules, black_box(&matchday))
    });
}
