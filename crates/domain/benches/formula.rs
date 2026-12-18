use divan::{Bencher, black_box};
use fantasma_domain::{Counted, Formula, Hook, Role};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    divan::main();
}

/// Scoring a matchday evaluates this once per team: 100k leagues of about ten teams within the
/// 15 minutes after a matchday closes is about 1.1k evaluations a second.
#[divan::bench]
fn team_score(bencher: Bencher) {
    let formula = Formula::compile(
        Hook::TeamScore,
        "players.map(p, p.fantavoto).sum() + (home ? 100 : 0)",
    )
    .expect("compile");
    let eleven: Vec<Counted> = (0..11)
        .map(|n| Counted {
            role: Role::Midfielder,
            vote: 600,
            fantavoto: 600 + n * 50,
        })
        .collect();
    bencher.bench(|| formula.team_score(black_box(&eleven), black_box(true)));
}

#[divan::bench]
fn match_result(bencher: Bencher) {
    let formula = Formula::compile(
        Hook::MatchResult,
        "{'home': goals(home_total, 6600, 600), 'away': goals(away_total, 6600, 600)}",
    )
    .expect("compile");
    bencher.bench(|| formula.match_result(black_box(7250), black_box(6950)));
}

/// Saving rules compiles three formulas, each on a thread of its own.
#[divan::bench]
fn compile(bencher: Bencher) {
    bencher.bench(|| {
        Formula::compile(
            Hook::TeamScore,
            black_box("players.map(p, p.fantavoto).sum() + (home ? 100 : 0)"),
        )
    });
}
