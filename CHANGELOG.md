# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0](https://github.com/cortomuso/fantasma/releases/tag/v0.1.0) - 2026-12-26

### Added

- *(server)* a stopping server tells the load balancer before it closes its port ([#171](https://github.com/cortomuso/fantasma/pull/171)) ([#172](https://github.com/cortomuso/fantasma/pull/172))
- *(server)* outbound TLS prefers a post-quantum key exchange ([#67](https://github.com/cortomuso/fantasma/pull/67)) ([#164](https://github.com/cortomuso/fantasma/pull/164))
- leagues are scored when their publisher sends a final set, with results and standings ([#38](https://github.com/cortomuso/fantasma/pull/38)) ([#148](https://github.com/cortomuso/fantasma/pull/148))
- *(registry)* import the Serie A calendar from Italian Wikipedia ([#25](https://github.com/cortomuso/fantasma/pull/25)) ([#117](https://github.com/cortomuso/fantasma/pull/117))
- *(registry)* import Serie A squads from Italian Wikipedia ([#111](https://github.com/cortomuso/fantasma/pull/111)) ([#114](https://github.com/cortomuso/fantasma/pull/114))
- *(registry)* import Serie A clubs and players from Wikidata ([#24](https://github.com/cortomuso/fantasma/pull/24)) ([#108](https://github.com/cortomuso/fantasma/pull/108))
- *(api)* per-IP and per-client rate limits and a request body cap ([#19](https://github.com/cortomuso/fantasma/pull/19)) ([#77](https://github.com/cortomuso/fantasma/pull/77))
- *(auth)* dynamic client registration with redirect URI validation ([#17](https://github.com/cortomuso/fantasma/pull/17)) ([#76](https://github.com/cortomuso/fantasma/pull/76))
- *(auth)* OpenID Connect provider core with ES256 tokens and rotating keys ([#15](https://github.com/cortomuso/fantasma/pull/15)) ([#72](https://github.com/cortomuso/fantasma/pull/72))
- *(auth)* accounts and email magic-link sign-in ([#13](https://github.com/cortomuso/fantasma/pull/13)) ([#71](https://github.com/cortomuso/fantasma/pull/71))
- *(ops)* OTLP export over TLS with rustls, ring and the image's root certificates ([#63](https://github.com/cortomuso/fantasma/pull/63)) ([#68](https://github.com/cortomuso/fantasma/pull/68))
- *(ops)* OpenTelemetry traces and request duration metrics over OTLP ([#54](https://github.com/cortomuso/fantasma/pull/54))
- *(api)* RFC 9457 problem responses and a generated OpenAPI 3.1 spec checked against the code ([#52](https://github.com/cortomuso/fantasma/pull/52))

### Fixed

- *(store)* keep a club Wikidata drops from a season while it has squad memberships ([#112](https://github.com/cortomuso/fantasma/pull/112)) ([#115](https://github.com/cortomuso/fantasma/pull/115))
- *(ops)* refuse https OTLP endpoints at startup instead of dropping telemetry silently ([#64](https://github.com/cortomuso/fantasma/pull/64))

### Other

- Rust workspace, Nix devshell, health endpoints and CI pipeline ([#1](https://github.com/cortomuso/fantasma/pull/1)) ([#51](https://github.com/cortomuso/fantasma/pull/51))
