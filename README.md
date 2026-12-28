# Rust-Platform

[![CI](https://github.com/farzinfkb/Rust-Platform/actions/workflows/ci.yml/badge.svg)](https://github.com/farzinfkb/Rust-Platform/actions/workflows/ci.yml)
![Rust 1.100+](https://img.shields.io/badge/rust-1.100%2B-orange)
![unsafe forbidden](https://img.shields.io/badge/unsafe-forbidden-success)

A modular backend platform in Rust: infrastructure kits, domain modules and a starter app for
building web products on **axum**, **sqlx** and **PostgreSQL**. Several production projects share it,
so each feature (sign-in, jobs, notifications, media, audit) is built and secured once.

## Highlights

- **One route table, everything derived.** An endpoint is declared once. The router with its access
  checks, the OpenAPI 3.1 document, the TypeScript types and an MCP action catalog come from it.
- **Modules that cannot tangle.** Each has its own crate, Postgres schema and forward-only migrations.
  They meet only at the traits in `ports`, by ID and through outbox events.
- **Postgres is the only dependency.** Durable jobs, scheduling, rate limits and idempotency run on
  the database you already have.
- **Secure by default.** Argon2id with TOTP and passkeys, constant-time comparison, sealed secrets,
  redacted `Debug` output, `unsafe` forbidden.
- **Tested against real databases.** Every kit and module test that touches SQL gets its own fresh database. A release is
  tagged only after the projects that use the platform build and pass on it.

## Architecture

```mermaid
flowchart TB
    app["Your app<br/>(app-server, app-cli)"]
    subgraph modules["Domain modules"]
        direction LR
        auth[mod-auth] ~~~ notify[mod-notify] ~~~ media[mod-media] ~~~ inbox[mod-inbox]
        audit[mod-audit] ~~~ settings[mod-settings] ~~~ backup[mod-backup]
        wallet[mod-wallet] ~~~ cms[mod-cms] ~~~ tenancy[mod-tenancy] ~~~ keys[mod-access-keys]
        conversations[mod-conversations] ~~~ contacts[mod-contacts] ~~~ events[mod-events] ~~~ webhooks[mod-webhooks-out]
        usage[mod-ai-usage] ~~~ runs[mod-ai-runs] ~~~ knowledge[mod-knowledge] ~~~ triage[mod-triage] ~~~ reply[mod-ai-reply]
    end
    ports["ports<br/>traits and DTOs between modules"]
    subgraph kits["Infrastructure kits"]
        direction LR
        api[kit-api] ~~~ db[kit-db] ~~~ http[kit-http] ~~~ jobs[kit-jobs] ~~~ egress[kit-egress]
        crypto[kit-crypto] ~~~ metrics[kit-metrics] ~~~ money[kit-money] ~~~ decimal[kit-decimal] ~~~ llm[kit-llm] ~~~ tsgen[kit-tsgen] ~~~ telegram[kit-telegram] ~~~ reader[kit-telegram-reader] ~~~ websocket[kit-websocket]
        tenant[kit-tenant] ~~~ kv[kit-kv] ~~~ files[kit-files] ~~~ av[kit-av] ~~~ realtime[kit-realtime] ~~~ webhookin[kit-webhook-in] ~~~ rules[kit-rules] ~~~ agent[kit-ai-agent] ~~~ idem[kit-idempotency] ~~~ mcp[kit-mcp]
    end
    pg[(PostgreSQL)]
    app --> modules --> ports --> kits --> pg
    app --> kits
    modules --> kits
```

## A route, end to end

```rust
Route::new(Method::Get, "/readyz", "readyz", Access::Public, get(readyz))
    .doc("system", "Readiness: the database answers")
    .returns::<Health>(200, || json!({"status": "ok"}))
```

This one declaration mounts the handler, enforces its access rule, documents it in
`/api/v1/openapi.json` and gives the frontend a typed response.

## Crates

### Kits

| Crate | What it does |
|---|---|
| [`kit-ai-agent`](crates/kit-ai-agent) | A turn of a language model with tools of the application: steps, a deadline, another model only when nothing was changed |
| [`kit-api`](crates/kit-api) | Route table → axum router with access checks, OpenAPI 3.1, MCP action catalog; operations that are a route and a tool at once |
| [`kit-av`](crates/kit-av) | Audio and video that people send: size and length of a file, conversion for channels, with `ffmpeg` |
| [`kit-crypto`](crates/kit-crypto) | Keys, sealing (ChaCha20-Poly1305), HKDF/HMAC derivation, webhook signatures |
| [`kit-db`](crates/kit-db) | Postgres pool, per-module forward-only migrations, UUIDv7, key rotation, test databases |
| [`kit-egress`](crates/kit-egress) | Outbound HTTP through configurable relays and proxies, with circuit breakers |
| [`kit-files`](crates/kit-files) | Files the server keeps itself: streaming store on a disk or in memory, safe download headers and ranges |
| [`kit-http`](crates/kit-http) | Error envelope, localized messages, JSON body, query and path extractors, CSV export |
| [`kit-idempotency`](crates/kit-idempotency) | Requests that are safe to repeat: each key makes its change once and gets the same answer again |
| [`kit-jobs`](crates/kit-jobs) | Durable Postgres jobs: worker, scheduler, retention |
| [`kit-kv`](crates/kit-kv) | Disposable values with a time to live, and a distributed lock, on Postgres or in memory |
| [`kit-llm`](crates/kit-llm) | Eleven LLM providers behind one port: tools, files, structured answers, fallbacks and keys per tenant |
| [`kit-mcp`](crates/kit-mcp) | A server for agents over HTTP: tools with permissions, limits, a record, and a preview before what cannot be undone |
| [`kit-metrics`](crates/kit-metrics) | Prometheus text metrics, request layer, scrape endpoint |
| [`kit-money`](crates/kit-money) | Money in integer minor units, with its currency |
| [`kit-decimal`](crates/kit-decimal) | Exact decimal numbers for prices and quantities, without floats or silent rounding |
| [`kit-realtime`](crates/kit-realtime) | Live events for pages: rooms the server chooses, sent with the change, rights that end while a stream is open |
| [`kit-rules`](crates/kit-rules) | Rules that people write: named conditions over facts, the first that matches, words compared as Persian and Arabic writers vary them |
| [`kit-telegram`](crates/kit-telegram) | Telegram bots: client, webhook, router with stored flows, editable texts, broadcasts |
| [`kit-telegram-reader`](crates/kit-telegram-reader) | Reads Telegram channels with a user account: posts in order, edits, gaps, and a position to go on from |
| [`kit-websocket`](crates/kit-websocket) | WebSocket client that connects again by itself and says when messages may be missing |
| [`kit-tenant`](crates/kit-tenant) | One transaction per tenant under row-level security, with tests that every table is classified |
| [`kit-tsgen`](crates/kit-tsgen) | OpenAPI or JSON Schema → TypeScript generator (builds for wasm32) |
| [`kit-webhook-in`](crates/kit-webhook-in) | Webhooks of other services: checked, stored once before the answer, handled by a job that is tried again |

### Modules

| Crate | What it does |
|---|---|
| [`mod-access-keys`](crates/mod-access-keys) | Keys with which programs work in a workspace: permissions, limits, a guard for the routes and a log per key |
| [`mod-ai-reply`](crates/mod-ai-reply) | Customers answered by a model, or a draft for a person: when it may, what stops it, playbooks and hand-over |
| [`mod-ai-runs`](crates/mod-ai-runs) | What AI did in a workspace: outcome, model, tokens, cost and actions of each run, with a report over days |
| [`mod-ai-usage`](crates/mod-ai-usage) | What a workspace spends on AI: its own provider keys, limits checked before each call, a ledger, rules that choose the model |
| [`mod-audit`](crates/mod-audit) | One staff audit trail over pluggable sources |
| [`mod-auth`](crates/mod-auth) | Accounts, OTP, password, TOTP and passkey sign-in, sessions, roles, API tokens, account deletion |
| [`mod-backup`](crates/mod-backup) | Encrypted database backups sent to a Telegram chat or a Dropbox folder, and exports of other data in the same way; restoring is a [manual procedure](crates/mod-backup/README.md) |
| [`mod-cms`](crates/mod-cms) | Articles, pages and FAQs with revisions and scheduling, authors, banners, redirects, sitemap data |
| [`mod-contacts`](crates/mod-contacts) | The people of a workspace across channels: merge with undo, split, suggestions for duplicates, tags, notes, history |
| [`mod-conversations`](crates/mod-conversations) | Conversations and comments of any channel: events stored once and in any order, answers sent once, reply windows |
| [`mod-events`](crates/mod-events) | What happens in a workspace, recorded with the change itself: consumers in the application and a feed that skips nothing |
| [`mod-inbox`](crates/mod-inbox) | In-app notifications and broadcasts with a live unread count |
| [`mod-knowledge`](crates/mod-knowledge) | What a workspace taught its AI: common questions, playbooks with keywords, suggestions for both |
| [`mod-media`](crates/mod-media) | Uploads to S3-compatible storage or through the server, quotas, image renditions |
| [`mod-notify`](crates/mod-notify) | E-mail, SMS and Telegram: templates, preferences, campaigns with one-click unsubscribe |
| [`mod-settings`](crates/mod-settings) | Versioned settings over an app-supplied catalog, saved filters |
| [`mod-tenancy`](crates/mod-tenancy) | Workspaces with one owner, roles and permissions the app names, invitations by one-time link, and the guard for tenant transactions |
| [`mod-triage`](crates/mod-triage) | A conversation read for the team: summary, mood, topic and priority, from rules and a model |
| [`mod-wallet`](crates/mod-wallet) | Customer balances on a double-entry ledger: idempotent movements, credit lines, integrity check, exports |
| [`mod-webhooks-out`](crates/mod-webhooks-out) | Webhooks that a workspace sets up: signed, tried again for two days, with a log and secrets that change without a gap |
| [`ports`](crates/ports) | Traits and DTOs that modules talk through, one file per domain |

## Quick start

The [`template`](template) is a small app on the kits: health checks, OpenAPI, metrics, migrations.

```bash
git clone https://github.com/farzinfkb/Rust-Platform && cd Rust-Platform
docker compose up -d --wait          # or scripts/dev-db with a local PostgreSQL
cd template
APP_DEV=1 cargo run -p app-server    # http://127.0.0.1:8080/api/v1/openapi.json
```

A project pins all crates to the same tag, and publishes its own source ([License](#license)):

```toml
[dependencies]
kit-api = { git = "https://github.com/farzinfkb/Rust-Platform", tag = "v0.10.0" }
kit-db  = { git = "https://github.com/farzinfkb/Rust-Platform", tag = "v0.10.0" }
```

## Development

```bash
SKIP_CONSUMERS=1 scripts/check    # format, lints, tests, docs, wasm32 and the template
cargo deny check                  # advisories, licenses, sources (the gate also checks the template)
```

- [Architecture decisions](docs/decisions.md): what was decided, and why
- [Changelog](CHANGELOG.md): every release, with breaking changes spelled out
- [HTTP API contract](docs/contracts/http-api.md): errors, lists, idempotency, as clients see them
- [Quality standard](docs/quality.md): the bar every change meets
- [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md)

## License

Copyright © 2026 Farzin Kashani. Licensed under the [GNU Affero General Public License v3.0](LICENSE)
(`AGPL-3.0-only`) with an attribution term ([`NOTICE`](NOTICE)). In short; the license text decides:

- **Name the source.** Every copy, and everything built on it, keeps the copyright notice and the
  attribution to this project.
- **No closed products.** Whoever distributes a work based on this code, or runs a modified version as a
  service for others over a network, must offer those users its complete source under the same license.
  An app that builds on these crates is such a work.
- Reading, learning, running it privately and commercial use under these terms are free.

For use in a closed-source product, ask the copyright holder for a separate license.
