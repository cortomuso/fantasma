<div align="center">

# 👻 fantasma

**The ghost backend for fantacalcio: one Rust binary, one Postgres, any app on top.**

[![CI](https://github.com/cortomuso/fantasma/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/cortomuso/fantasma/actions/workflows/ci.yml)
[![CodSpeed](https://img.shields.io/endpoint?url=https://codspeed.io/badge.json)](https://app.codspeed.io/cortomuso/fantasma?utm_source=badge)
[![License: AGPL-3.0](https://img.shields.io/badge/license-AGPL--3.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-stable-orange.svg?logo=rust)](rust-toolchain.toml)
[![Built with Nix](https://img.shields.io/badge/built%20with-nix-5277C3.svg?logo=nixos&logoColor=white)](flake.nix)

[Roadmap](https://github.com/cortomuso/fantasma/milestones) · [Issues](https://github.com/cortomuso/fantasma/issues) · [API spec](api/openapi.json)

</div>

---

Your fantacalcio league shouldn't be locked inside one app. Fantasma stores accounts and leagues and serves them to **any client**: switch apps and keep your league, your rosters and your history.

Clients compute fantavoti with their own data licences and submit them per player. Fantasma aggregates them under the league's rules and keeps the score.

> [!NOTE]
> Fantasma is in early development. The foundations (M0) are being laid; leagues, lineups and scoring arrive with the [milestones](https://github.com/cortomuso/fantasma/milestones) that follow.

## ✨ Why Fantasma

- **Portable.** One account and one league, whatever app you pick.
- **No provider data, ever.** Fantasma never stores or serves licensed football feeds. Clients submit fantavoti, and the registry of clubs, players and matchdays comes only from openly licensed sources, each row tagged with its source and licence.
- **Deterministic scoring.** Points are integer hundredths. Rules are versioned data, not code, and computation runs are append-only, so any score can be replayed.
- **Lean.** One binary and Postgres, no cache, queue or broker. Built for 1M users and 100k leagues: 20k reads/s on live matchdays, 5k writes/s at lineup deadlines, every league scored within 15 minutes of a matchday closing.
- **Open.** AGPL-3.0, with an OpenAPI spec any client can build against.

## 🚀 Quickstart

Everything runs inside the Nix devshell, which pins the Rust toolchain, Postgres 18 and every tool CI uses.

```sh
git clone https://github.com/cortomuso/fantasma
cd fantasma
nix develop        # or: direnv allow
just run serve     # starts a local Postgres and the server on :8080
```

```sh
curl -i localhost:8080/readyz        # 204 once both database pools answer
curl localhost:8080/openapi.json     # the live API spec
```

The server reads flags or `FANTASMA_*` environment variables. See [`.env.example`](.env.example).

| Command             | What it does                                           |
| ------------------- | ------------------------------------------------------ |
| `fantasma serve`    | Run the HTTP API (`--migrate` to apply migrations first) |
| `fantasma migrate`  | Apply the embedded database migrations                 |
| `fantasma openapi`  | Print the OpenAPI spec                                 |

## 🏗️ Architecture

```
   any client app ──HTTP/JSON──▶ ┌──────────── fantasma ────────────┐
                                 │ api     axum router + handlers   │
                                 │ store   sqlx, read/write pools   │──▶ Postgres
                                 │ server  CLI, config, telemetry   │
                                 └──────────────────────────────────┘
                                          │ OTLP traces + metrics
                                          ▼
```

| Crate                              | Role                                                                   |
| ---------------------------------- | ---------------------------------------------------------------------- |
| [`crates/api`](crates/api)         | axum router, middleware and handlers                                   |
| [`crates/store`](crates/store)     | Postgres via sqlx, separate read and write pools, embedded migrations  |
| [`crates/server`](crates/server)   | the `fantasma` binary: CLI, configuration, OpenTelemetry               |

Release builds use fat LTO, one codegen unit, `panic = "abort"` and mimalloc, and ship as a static musl image.

## 🛠️ Development

```sh
just lint       # rustfmt, clippy pedantic, typos
just test       # nextest + doctests against a throwaway Postgres
just coverage   # fails under 90% line coverage
just audit      # cargo deny + cargo machete
just smoke      # container image: size budget, readiness, /readyz p99 under load
just ci         # all of the above
```

Benchmarks of the router hot path run on every PR via [CodSpeed](https://app.codspeed.io/cortomuso/fantasma).

## 🤝 Contributing

Work is tracked as [GitHub issues](https://github.com/cortomuso/fantasma/issues) grouped in [milestones](https://github.com/cortomuso/fantasma/milestones).

- Branches: `m<milestone>/<issue>-<slug>`, e.g. `m0/4-server-skeleton`
- Commits and PR titles: conventional commits ending with the issue number, e.g. `feat(api): readiness probe pings both pools (#4)`
- `just lint`, `just test` and `just coverage` pass before review

## 📄 License

[AGPL-3.0](LICENSE). If you run a modified Fantasma as a service, share your changes.
