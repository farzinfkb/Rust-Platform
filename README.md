# Rust-Platform

Shared Rust kits and generic domain modules for several projects. Architecture and the release
plan: [`docs/decisions.md`](docs/decisions.md). Changes per release: [`CHANGELOG.md`](CHANGELOG.md).

## Crates (v0.2.1)

| Crate | What it is |
|---|---|
| `kit-api` | Route table → axum router with access checks, OpenAPI 3.1, MCP action catalog |
| `kit-db` | Postgres pool, per-module forward-only migrations, UUIDv7, test harness (`testing`) |
| `kit-crypto` | Keys, sealing (ChaCha20-Poly1305), HKDF/HMAC derivation, MACs, constant-time compare |
| `kit-egress` | Outbound HTTP through a configurable egress (relay/proxy) |
| `kit-http` | Contract error envelope, i18n messages, JSON body, CSV |
| `kit-jobs` | Durable Postgres jobs, worker, scheduler, retention |
| `kit-llm` | LLM provider clients behind `ports::llm` |
| `kit-metrics` | Prometheus text metrics, request layer, scrape endpoint |
| `kit-money` | Integer minor-unit money with currency |
| `kit-tsgen` | OpenAPI → TypeScript generator (wasm32-safe) |
| `ports` | Traits and DTOs that modules talk through, one file per domain |
| `mod-auth` | Accounts, sessions, roles and permissions, API tokens, account deletion |
| `mod-audit` | Unified staff audit trail over pluggable sources |
| `mod-settings` | Versioned settings groups over an app-supplied catalog, saved filters |
| `mod-backup` | Database backups and restore checks |
| `mod-media` | Uploads to S3-compatible storage over app-supplied purposes, image renditions |
| `mod-inbox` | In-app notifications and staff broadcasts over app-supplied kinds and audiences, live unread count |
| `mod-notify` | Customer messages over an app catalog: editable templates, per-user channel preferences, SMTP, Telegram and SMS providers, marketing campaigns with one-click unsubscribe |

## Using it

```toml
[dependencies]
kit-api = { git = "https://github.com/farzinfkb/Rust-Platform", tag = "v0.2.11" }
```

Pin every platform crate to the same tag. New projects start from [`template/`](template/).

## Development

```bash
scripts/dev-db      # create the local dev database (postgres://app:app_dev@127.0.0.1:5432/app_dev)
scripts/check       # quality gate: platform, template and every consumer
```

Requests: issues labelled `platform`. Urgent-fix PRs are welcome.
