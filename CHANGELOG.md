# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0](https://github.com/cortomuso/fantasma/releases/tag/v0.1.0) - 2026-12-26

The first release. A fantacalcio league can play a whole Serie A season, and any app can be its client.

### What a league can do

- **Leagues.** Invite members with a code, name admins, hand the league over. A league spans seasons.
- **Rules.** Start from the Classic template and publish new versions. A new version applies from the next matchday that has not started. Formulas for the fantavoto and the goals are part of the rules.
- **Teams.** Record auction purchases, release players and trade them, within credits and role quotas.
- **Lineups.** Submit until the first kick-off. The rules decide who sees a lineup before then, and whether a missing one carries over.
- **Scoring.** A league follows a publisher, and is scored when the publisher sends final fantavoti. An admin confirms corrections. Earlier results stay readable.
- **Competitions.** Head-to-head championships, cups with groups and one or two legs, and Formula 1, all on the same lineups.

### For people who play

- Sign in with an email link or a passkey, and use one account in every app.
- See the connected apps and withdraw them.
- Download or delete everything the account owns.

### For app developers

- An OpenAPI 3.1 description, in `api/openapi.json`.
- OpenID Connect sign-in. Apps can register themselves.
- One request tells an app what changed in a league.
- An open registry of Serie A clubs, players, squads and matchdays, from Wikidata and Italian Wikipedia. Every row names its source and licence.
- Fantasma holds no votes or statistics from data providers. Apps and publishers compute fantavoti under their own licences.

### For people who host it

- One image at `ghcr.io/cortomuso/fantasma` and one Postgres 18. The image is signed and has an SBOM.
- Run `fantasma migrate`, then `fantasma import wikidata`, `import itwiki` and `import itwiki-calendar` for the season, then `fantasma serve`.
- `.env.example` lists the main settings.

### Not there yet

- Mantra rules (#121).
- Exporting a league and moving it to another server (#41).
- Scheduled registry imports (#118). Until then, run them again to pick up new kick-off times and transfers.
- Push notifications to apps (#168).
