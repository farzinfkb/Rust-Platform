# Starter template

The golden path for a new project on the platform: an `app-server` composing the kits from one
route table (health, readiness, OpenAPI at `/api/v1/openapi.json`, request metrics) and an
`app-cli` (`migrate`, `gen` for `openapi.json` + `schema.ts`).

Start a project:

1. Copy this folder to the new repo root.
2. In `Cargo.toml`, replace each `path = "../crates/…"` platform dependency with
   `{ git = "https://github.com/farzinfkb/Rust-Platform", tag = "vX.Y.Z" }` (same tag for all).
3. Add modules: append their routes with `Api::module` in `app-server/src/lib.rs` and their
   migrations to `MIGRATIONS`.

Run locally: `APP_DEV=1 cargo run -p app-server` (API on 127.0.0.1:8080, `APP_LISTEN` to override).

Sign-in, roles, audit and settings are not wired in yet: add `mod-auth`, `mod-audit` and
`mod-settings` as in step 3 when the app needs them.
