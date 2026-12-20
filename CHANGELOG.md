# Changelog

All crates share one version and one tag. Before 1.0 a minor bump may break; see
`docs/decisions.md` §4.

## v0.1.0 — 2026-12-20

First release: the kits and `ports`, moved from the web shop
`7865fe45613e3a5129878c3e9a76a428bacb1b4e` (copied without history).

- Crates: `kit-api`, `kit-db`, `kit-egress`, `kit-http`, `kit-jobs`, `kit-llm`, `kit-metrics`,
  `kit-money`, `kit-tsgen`, `ports` — code unchanged except below.
- **Change for consumers:** `kit_db::DEFAULT_DATABASE_URL` is now
  `postgres://app:app_dev@127.0.0.1:5432/app_dev` (brand removed). Run `scripts/dev-db` here or
  set `DATABASE_URL` for local tests.
- Starter template (`template/`): app-server with health, readiness, OpenAPI, metrics; app-cli
  with `migrate` and `gen`.
- `scripts/check` builds and tests every consumer against the local checkout.
