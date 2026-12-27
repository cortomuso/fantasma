<p align="center"><img alt="Fantasma logo: a pink ghost holding a football" src="assets/logo.png" width="200"></p>

<h1 align="center">fantasma</h1>

<p align="center"><strong>The ghost backend for fantacalcio: one Rust binary, one Postgres, any app on top.</strong></p>

<p align="center">
  <a href="https://github.com/cortomuso/fantasma/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/cortomuso/fantasma/actions/workflows/ci.yml/badge.svg?branch=main"></a>
  <a href="https://app.codspeed.io/cortomuso/fantasma?utm_source=badge"><img alt="CodSpeed" src="https://img.shields.io/endpoint?url=https://codspeed.io/badge.json"></a>
  <a href="LICENSE"><img alt="License: AGPL-3.0" src="https://img.shields.io/badge/license-AGPL--3.0-blue.svg"></a>
</p>

Your fantacalcio league, portable across every client: one account, any app. Clients compute fantavoti with their own data licences; Fantasma scores them under the league's rules.

> [!NOTE]
> Early days. Follow the [roadmap](https://github.com/cortomuso/fantasma/milestones).

```sh
nix develop
just run serve
just ci
```

## Documentation

- [Write an app](docs/src/index.md)
- [Sign people in](docs/src/sign-in.md)
- [Run a server](docs/src/server.md)

`nix develop --command just docs` builds them as a site, with the API reference. Open `target/docs/index.html`.

[Fantasma for Swift](sdk/swift/README.md), [Fantasma for Kotlin](sdk/kotlin/README.md) and [Fantasma for TypeScript](sdk/typescript/README.md) call the league API from an app. Any other language can use [`api/openapi.json`](api/openapi.json).

[`example/`](example/README.md) is a small web app to copy. It signs in, shows a team and submits a lineup.

The server is under the [AGPL-3.0](LICENSE). The code in `sdk/` and `example/` is under the [MIT licence](sdk/LICENSE).
