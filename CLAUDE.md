# Fantasma
Fantasma stores fantacalcio leagues and serves them to any client: one portable account and league, whatever app the user picks. Clients compute fantavoti with their own data licences; Fantasma aggregates them under the league's rules. Rust, Postgres, one binary. AGPL-3.0.

## Commands

Run everything inside `nix develop` (or direnv). The devshell pins the Rust toolchain (`rust-toolchain.toml`), Postgres 18 and every tool CI uses.

```sh
just lint       # rustfmt, clippy pedantic -D warnings, typos, no task-marker comments
just test       # nextest + doctests against a throwaway Postgres on port 5433 in .pgdata/
just coverage   # library crates, fails under 90% lines
just audit      # cargo deny (advisories, licences, bans, sources) + cargo machete
just secrets    # gitleaks over the full history
just workflows  # actionlint + zizmor
just run serve  # the server against the devshell Postgres
just bench-build && codspeed run -m simulation -- just bench  # CodSpeed benchmarks
just ci         # all of the above
```

Before calling work done: `just lint`, `just test` and `just coverage` pass. CI (`.github/workflows/ci.yml`) runs the same recipes in the same devshell; `ci-ok` is the required check. `.github/workflows/codspeed.yml` runs the benchmarks in `crates/*/benches/` (divan through `codspeed-divan-compat`) in CPU simulation and walltime on every PR, and CodSpeed reports regressions on the PR.

## Architecture

- `crates/store`: Postgres via sqlx, write and read pools, migrations in `crates/store/migrations/` embedded in the binary.
- `crates/api`: axum router, middleware, handlers. Tests drive the router with `tower::ServiceExt::oneshot` and `#[sqlx::test]`.
- `crates/server`: the `fantasma` binary (`serve`, `migrate`). Config from flags or `FANTASMA_*` env, see `.env.example`.
- New crates (domain, registry, auth) arrive with the milestone that needs them. `domain` stays pure: no I/O, no clock, no randomness.

## Invariants

- **No provider data, ever.** Fantasma never stores or serves third-party football data (Sportmonks or any other licensed feed): no ratings, stats, events, squads or fixtures from a provider. Clients submit per-player fantavoti only. Provider IDs are opaque `namespace:id` strings.
- The registry of clubs, players and matchdays comes only from openly licensed sources; every row records its source and licence.
- Points are integer hundredths. Scoring is deterministic; computation runs are append-only and versioned.
- League rules are versioned data, not code.

## Lean and fast

One binary and Postgres. No new infrastructure (cache, queue, broker) without an issue carrying benchmark numbers. Immutable reads carry strong ETags and `Cache-Control`. Keyset pagination only. Release builds use fat LTO, one codegen unit, `panic = "abort"` and mimalloc.

## Workflow

- Work and open questions are GitHub issues grouped in milestones (`gh issue list`). A problem that comes up while working becomes an issue, never a comment or note in a file.
- The code is the documentation: types, names and tests carry decisions. Comment only what the code can't say.
- Branches: `m<milestone>/<issue>-<slug>`, e.g. `m0/4-server-skeleton`.
- Commits and PR titles: conventional-commit prefix, a sentence saying what changed, issue number at the end: `feat(api): readiness probe pings both pools (#4)`.
- Never commit `.env`, tokens or real provider responses.
