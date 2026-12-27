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
just smoke      # static musl image via crane: size budget, readiness, /readyz p99 under load
just ci         # all of the above
just sdk        # generates sdk/ from api/openapi.json; run it after `just openapi`
just sdk-test   # the Swift SDK against a mock server
just example    # a headless Chrome signs in to example/ and submits a lineup, against the image
just docs       # builds docs/ into target/docs; fails on a dead link or an operation with no text
just host       # sets up a server from the settings on stdin: just host prod|staging
just deploy     # verifies a version and rolls it out: just deploy prod|staging 0.2.0 [--no-migrate]
just deploy-test # host and deploy against a Debian VM; run it by hand after changing deploy/ or scripts/
just release    # opens the release PR; merging it tags, publishes and signs the image
```

Before calling work done: `just lint`, `just test` and `just coverage` pass. CI (`.github/workflows/ci.yml`) runs the same recipes in the same devshell; `ci-ok` is the required check.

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

Design for 1M users and 100k leagues: 20k reads/s on live matchdays, 5k writes/s at lineup deadlines, every league scored within 15 minutes of a matchday closing. `just smoke` enforces per-instance budgets (image, memory, `/readyz` p99 and throughput).

One binary and Postgres. No new infrastructure (cache, queue, broker) without an issue carrying benchmark numbers. Immutable reads carry strong ETags and `Cache-Control`. Keyset pagination only. Release builds use fat LTO, one codegen unit, `panic = "abort"` and mimalloc.

## Workflow

- Work and open questions are GitHub issues grouped in milestones (`gh issue list`). A problem that comes up while working becomes an issue, never a comment or note in a file.
- The code is the documentation: types, names and tests carry decisions. Comment only what the code can't say.
- Branches: `m<milestone>/<issue>-<slug>`, e.g. `m0/4-server-skeleton`.
- Commits and PR titles: conventional-commit prefix, a sentence saying what changed, issue number at the end: `feat(api): readiness probe pings both pools (#4)`.
- Never commit `.env`, tokens or real provider responses.

## graphify

graphify builds a knowledge graph of the code in graphify-out/: god nodes, community structure, cross-file relationships. It is gitignored and local to each checkout; build it with `graphify update .` (AST-only, no API cost).

Rules:
- When graphify-out/graph.json exists, run `graphify query "<question>"` before your first grep, search or source-file read for a codebase question, and put this rule in every subagent prompt that explores code. Read raw files only for lines the graph or an earlier read already located. Use `graphify path "<A>" "<B>"` for relationships and `graphify explain "<concept>"` for focused concepts. These return a scoped subgraph, usually much smaller than GRAPH_REPORT.md or raw grep output.
- If graphify-out/wiki/index.md exists, use it for broad navigation instead of raw source browsing.
- Read graphify-out/GRAPH_REPORT.md only for broad architecture review or when query/path/explain do not surface enough context.
- After modifying code, run `graphify update .` to keep the graph current (AST-only, no API cost).
