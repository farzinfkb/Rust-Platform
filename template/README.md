# Starter template

The golden path for a new project on the platform: an `app-server` composing the kits from one
route table (health, readiness, OpenAPI at `/api/v1/openapi.json`, Prometheus metrics at
`/metrics`), with error messages in the caller's language and database time limits, and an
`app-cli` (`migrate`, `gen` for `openapi.json` + `schema.ts`).

Start a project. It is a work based on this one: it keeps the attribution of [`NOTICE`](../NOTICE), and its
source is open under the same [`LICENSE`](../LICENSE) once others use it.

1. Copy this folder to the new repo root, and `LICENSE` and `NOTICE` from the root of this one next to it;
   the two links above then lose their `../`.
2. In `Cargo.toml`, replace each `path = "../crates/…"` platform dependency with
   `{ git = "https://github.com/farzinfkb/Rust-Platform", tag = "vX.Y.Z" }` (same tag for all).
3. Add modules: append their routes with `Api::module` in `app-server/src/lib.rs` and their
   migrations to `MIGRATIONS`, and call `kit_http::i18n::register(<module>::MESSAGES)` once at startup
   for each that has `MESSAGES` (`mod-audit` and `mod-backup` have none): without it callers read error codes or English instead of text in their language.

The app and its tests need PostgreSQL at `DATABASE_URL`. Without that variable, `APP_DEV=1` and the tests use
`postgres://app:app_dev@127.0.0.1:5432/app_dev`; copy `scripts/dev-db` or `docker-compose.yml` from the platform
to create it.

Run locally: `APP_DEV=1 cargo run -p app-server` (API on 127.0.0.1:8080, `APP_LISTEN` to override).
`/metrics` answers 503 until `APP_METRICS_TOKEN` is set; the scraper sends it as
`Authorization: Bearer <token>`.

Sign-in, roles, audit and settings are not wired in yet: add `mod-auth`, `mod-audit` and
`mod-settings` as in step 3 when the app needs them. Sign-in also needs two middlewares in
`app-server/src/lib.rs`, right after `.router()` and in this order, so that the session is known
before the CSRF check runs:

```rust
.layer(middleware::from_fn(mod_auth::csrf_layer))
.layer(middleware::from_fn_with_state(auth.clone(), mod_auth::session_layer))
```

Without the first, cookie requests from other sites are not refused; without the second, every
signed-in route answers 401.

## Scheduled work

The modules clean up after themselves only when the app asks them to. With the first module that uses jobs,
add `kit-jobs` (its migrations, a `Worker`, a `Scheduler`) and schedule what applies; an app that leaves these
out keeps every expired session, code and finished job, and its queue gets slower with them.

| Work | How often |
|---|---|
| `kit_jobs::archive_done` | daily |
| `mod_auth::prune` | hourly |
| `mod_media::CLEANUP_JOB` | hourly |
| `mod_media::VARIANTS_SWEEP_JOB` | every few minutes |
| `mod_notify::CAMPAIGNS_JOB` | every minute |
| `mod_backup::BACKUP_JOB` | daily, with `BACKUP_ATTEMPTS` |

Watch `kit_jobs::queue_stats` too: a dead job waits for a person, and a due job of a kind without a handler
waits for ever and is passed over by every claim.
