# Changelog

All crates share one version and one tag. Before 1.0 a minor bump may break; see
`docs/decisions.md` §4.

## Unreleased

Security and reliability fixes.

## v0.2.15 — 2026-12-22

`kit-crypto`, additive (no OpenAPI output change):

- `kit_crypto::webhook::standard`: the Standard Webhooks format (standardwebhooks.com) beside the
  `v1=hex` scheme. `Secret::parse("whsec_<base64>")` (prefix optional; wiped on drop, `Debug`
  prints `Secret(..)`), `Secret::from_bytes`, `Secret::to_text`.
  `sign(&[&Secret], id, timestamp, body)` gives the `webhook-signature` value: one
  `v1,<base64 HMAC-SHA256(key, "<id>.<timestamp>.<body>")>` per secret, space-separated, for
  rotation. `verify(&[&Secret], id, timestamp, signature, body, now)` accepts any `v1` signature
  (first `MAX_SIGNATURES` = 8 entries) under any secret, constant-time, same canonical timestamp
  and ±300 s window as `webhook::verify`, same `VerifyError`. Header constants `ID_HEADER`,
  `TIMESTAMP_HEADER`, `SIGNATURE_HEADER`. Checked against the specification's reference vector.

## v0.2.14 — 2026-12-22

`kit-crypto`, additive (no OpenAPI output change):

- `kit_crypto::webhook`: one scheme for signed webhooks, lifted from the web shop's two identical
  copies. `sign(secret, timestamp, body) -> "v1=<hex>"` with
  `HMAC-SHA256(secret, "<timestamp>.<body>")`; `verify(secret, timestamp_header,
  signature_header, body, now) -> Result<(), VerifyError>` with `BadTimestamp`, `Stale` and
  `BadSignature`. Only the canonical timestamp spelling is accepted (digits only, no sign,
  padding or leading zero, at most 11 digits; `parse_timestamp`), the window is
  `MAX_SKEW_SECS` = 300 either way, and the signature is compared in constant time. Constants
  `TIMESTAMP_HEADER` (`X-Timestamp`), `SIGNATURE_HEADER` (`X-Signature`) and `SIGNATURE_PREFIX`.
  Signatures are byte-identical to the copies they replace (known-answer tests from an
  independent HMAC).

## v0.2.13 — 2026-12-22

`kit-db`, additive (no OpenAPI output change):

- `SessionTimeouts { statement, lock, idle_in_transaction }` (each `Option<Duration>`; `NONE`,
  `RECOMMENDED` = 30 s / 10 s / 60 s) and `Db::connect_with(url, max_conns, timeouts)` /
  `Db::connect_options_with(options, ..)`: the limits are set on every pooled connection right
  after it connects. `Db::connect` is unchanged (no limits). `SessionTimeouts::set_local(&mut conn)`
  raises or lowers them for the current transaction only (`SET LOCAL`), for long jobs.
- Migrations: a file whose first non-empty line is `-- kit:no-transaction`
  (`kit_db::NO_TRANSACTION`) runs outside a transaction, so `CREATE INDEX CONCURRENTLY` works. Keep
  such a file to one statement and make it re-runnable (`IF NOT EXISTS`): it is recorded only after
  it succeeds. It runs with no statement or lock timeout.
- `kit_db::migrate_with(db, modules, &MigrateOptions { lock, statement })`; `migrate` uses the
  default.

`kit-db`, behaviour change (not breaking for code):

- Each transactional migration (and a baseline) now runs with `SET LOCAL lock_timeout = 5s` and
  `statement_timeout = 0`. A migration that waits more than 5 s for a lock fails with
  `MigrationFailed` instead of blocking the table; run it again when the table is quiet, or raise
  `MigrateOptions::lock`. The migration connection also lifts the pool's own limits while it waits
  for the migration lock, and puts them back afterwards; after a failed run that connection is
  dropped instead of returning to the pool.

Tests: `kit-jobs` heartbeat test uses a 1 s lease (was 300 ms, flaky under load).

## v0.2.12 — 2026-12-22

Documentation only (OpenAPI output changes, so apps regenerate their generated files):

- `Route::describe` on the 21 platform operations that had no description: 17 in `mod-auth`
  (admin staff, roles, audit, unblock and session revocation; `logout`, `getMe`,
  `renameMyPasskey`, `listMySessions`, `revokeMyOtherSessions`), 2 in `mod-settings`
  (`adminGetSiteSettings`, `adminDeleteSavedFilter`) and 2 in `mod-inbox`
  (`unreadNotificationCount`, `markAllNotificationsRead`). Each states the permission, the
  checks, the side effects and the notable error codes.

## v0.2.11 — 2026-12-22

`kit-api`, additive (no OpenAPI output change):

- `kit_api::idempotency`: `key(&HeaderMap) -> Result<Option<String>, ApiError>` and
  `require_key(&HeaderMap) -> Result<String, ApiError>`, plus the axum extractors
  `IdempotencyKey(Option<String>)` and `RequiredIdempotencyKey(String)` (re-exported at the root).
  The key is trimmed and must be 1..=128 bytes of visible ASCII, sent once. A bad key is 422
  `validation_failed` with `field_invalid` on `Idempotency-Key`; a missing required key is
  `field_required`, as `Route::idempotent_required()` documents.

`mod-notify`, fix:

- A campaign sent "now" is stamped with the database clock (`COALESCE($2, now())`). It was stamped
  with the app server's clock, and the run compares with the database's `now()`, so a server clock
  ahead of the database held an immediate send back until the next run.

## v0.2.10 — 2026-12-22

`kit-api`, additive (OpenAPI output changes, so apps regenerate their generated files):

- `Route::idempotent_required()`: `Idempotency-Key` documented as required (new
  `IdempotencyKeyRequired` parameter), with 422 `validation_failed`; the MCP tool requires
  `idempotency_key` (`McpTool::idempotency_required`). The handler still enforces it.
- `Route::conditional_get()` (GET only, checked by `validate`): optional `If-None-Match`
  (new `IfNoneMatch` parameter), 304 Not Modified, and an `ETag` header on the success response.
- `x-error-codes` lists each code once (a route declaring 412 `precondition_failed` with an
  optional `If-Match` listed it twice since v0.2.8).

## v0.2.9 — 2026-12-22

Additive only.

- `kit_api::cursor::{Cursor, CursorPage}` (also at the crate root): opaque keyset cursors for
  newest-first lists. `Cursor::after(at, id)`, `encode()` (base64url of version byte `1`, the
  timestamp as big-endian `i64` microseconds, the 16-byte id) and `decode()` (422 `field_invalid`
  on `cursor` for anything else). `CursorPage<T>` is `{results, count, next_cursor}`, schema name
  `CursorPage{T}`. Byte-compatible with the copies apps had, so issued cursors stay valid.

## v0.2.8 — 2026-12-22

`kit-api` OpenAPI output (no route API break; apps regenerate their generated files):

- An operation's `summary` is the first sentence or clause of its `.doc` text (cut at the first
  `. `, `; ` or `: `, at most 80 characters on a word boundary); the whole text becomes its
  `description` whenever it says more. MCP tool descriptions keep the whole text.
- `Route::describe(text)` (and the `description` field) sets an explicit long description.
- Routes with an optional `If-Match` also list 412 `precondition_failed`.

## v0.2.7 — 2026-12-22

Additive only.

- New crate `kit-crypto`: `Key` (32 bytes, wiped on drop, hidden from `Debug`), `Key::derive(label)`
  (HKDF-SHA256, no salt, label as info) and `Key::derive_hmac(label)` (the older
  `HMAC-SHA256(key, label)` derivation, for keys that already exist), `seal`/`open`
  (ChaCha20-Poly1305, `nonce || ciphertext || tag`, bound to `aad`; byte-compatible with what
  modules store today), `mac` (HMAC-SHA256) and `ct_eq`. Builds for wasm32 with
  `--no-default-features` (no `seal` there: it needs OS randomness).
- `kit_db::ratelimit::{hit, prune, Decision}`: a fixed-window counter on a `schema.rate_limits`
  table the module owns (shape in the module docs). `retry_after` is whole seconds, rounded up.
- `kit_egress::{ResponseExt, BodyError}`: `response.bytes_capped(max)` refuses an announced
  `Content-Length` over `max` and stops reading as soon as a streamed body passes it.

## v0.2.6 — 2026-12-22

Additive only; every new trait method has a default, so existing implementations and fakes build.

- `ports::vouchers::VoucherPort::preview`: what `reserve` would answer, without reserving (checkout
  quotes). Default: `reserve` in a rolled-back savepoint (writes nothing, but its row locks last
  until the caller's transaction ends); implementations should override it.
- `ports::stock::StockPort::reserve_many(conn, &[(variant, order)], ttl)`: one item per pair,
  stopping at the first shortage (`OutOfStockAt { index }`). Default: `reserve` per pair.
- `ports::rates::{ActiveRatesPort, Rate, RATE_CHANGED_JOB}`: every active rate at once, and the
  shared `pricing.rate_changed` job kind.
- `mod_audit::HttpLog::shutdown(timeout)`: stops new records and waits for the queued ones to be
  written; call it at process shutdown so a batch queued at SIGTERM is not lost.

## v0.2.5 — 2026-12-20

New crate `mod-notify` (outbound notifications), copied from the source app and made generic.
New for the platform, so additive; the source app's switch is breaking for it only:

- `Notify::new(db, &'static NotifyCatalog)`: the app hands in its messages (`Entry` list),
  preference categories (`CategoryDef` list, which must contain locked `security` and opt-in
  `marketing`) and the event → category map. Check it with `check_catalog` in a test.
- `decide`, `is_enabled` and `Overrides::render` take the catalog; `category_of_event` is a
  catalog method. The shop's event consts, `CATALOG`, `CATEGORIES` and the other category keys
  are gone from the module.
- `UnsubscribeSigner::derive(master, SignerLabels)`: pass the labels your links were signed with.
- `CustomerMailer`, `MailOutcome` and the `render_*_mail` functions left the module; the
  module keeps `CustomerMail`, `MailSink`, `escape_html`, `html_shell` and `text_to_html`.
- The login-code `brand` sample in the template preview is `Acme`.

## v0.2.4 — 2026-12-20

`mod-media` fix (the web shop request): rendition policy v2. Before, a rendition not smaller than
the original was dropped per format, so for small, well-compressed originals WebP often had fewer
widths than AVIF (a browser without AVIF then picked from a shorter srcset; the native width was
lost most). Now every rendition the transcoder makes is kept, so both formats cover the same
widths.

- The variants job's dedupe key gains the policy version: `media.variants:<id>:w<widths>:v2`
  (`RENDITION_POLICY`; bump it whenever the output rules change). Finished jobs under the old
  keys no longer block the re-run.
- Migration 0009 sets `variants_state = NULL` for every image the job finished (`done`), so the
  sweep makes their renditions again and the job replaces the old files.
- No API change. Consumers only move the tag; the sweep re-runs on the next deploy.

## v0.2.3 — 2026-12-20

New crate `mod-inbox`, moved from the web shop `5e27c617` and made generic over the app's
notification kinds, broadcast audiences and link prefix (contract:
`docs/contracts/v0.2.x-media-inbox-notify.md`, rev 4). Migrations 0001–0003 are byte-identical
to the source; 0004 drops `broadcasts_audience_check` and `broadcasts_link_check` and adds the
500-character `broadcasts_link_length`. Additive for the platform; for the source app, its switch
patch:

- a `shop-inbox` crate takes the `NotificationKind` and `Audience` enums, the `Catalog`
  (`InboxCatalog`, prefix `/panel/`), the planners, event constants, `link_for`, `render`,
  `toman` and the kind texts (`shop_inbox::MESSAGES`, registered next to `mod_inbox::MESSAGES`);
- `Inbox` → `Inbox<C>` (alias `shop_inbox::Inbox`), `routes()` → `routes::<S, C>()`,
  `insert_plans(pool, plans)` → `insert_plans::<C>(pool, plans)`;
- broadcast visibility is decided by the catalog's `AudienceFilter`s, bound as audience keys.

`scripts/check`: when a consumer takes crates from an interim source (the web shop) that pin this
repo at a released tag, that source is patched too and the stale lock entries are refreshed (no
second copy of the platform crates); `FREE_PLATFORM_TARGETS=1` deletes this checkout's build
output before the consumer builds; a consumer build left by a failure is deleted on exit unless
`KEEP_CONSUMER_TARGETS=1`.

## v0.2.2 — 2026-12-20

New crate `mod-media`, moved from the web shop `6cee7d64` and made generic over the app's
upload purposes (contract: `docs/contracts/v0.2.x-media-inbox-notify.md`, rev 3). Migrations
0001–0007 are byte-identical to the source; 0008 drops the `media_purpose_check` constraint.
Additive for the platform; for the source app, its switch patch:

- the `Purpose` enum moves to the app and implements `MediaPurpose` (rules, site assets,
  rendition widths, personal purposes, the two route descriptions);
- `Media` → `Media<P>`, `routes()` → `routes::<S, P>()`, `MediaLookup` → `MediaLookup<P>`,
  `AccountDataService` → `AccountDataService::<P>::new()`;
- `check_catalog_image(file, bytes)` → `check_image_file(purpose, file, bytes)`,
  `import_catalog_image(owner, ..)` → `import_image(purpose, owner, ..)`;
- `TARGET_WIDTHS` / `CATALOG_TARGET_WIDTHS` → `DEFAULT_WIDTHS` and the purpose's `widths()`.

## v0.2.1 — 2026-12-20

- `mod-auth`: `with_not_delegable`, `with_permission_descriptions`, `with_kyc`,
  `with_media` and `with_support` **panic** when called after the state was cloned. Build `Auth` fully before cloning it into routers or layers.
- `mod-auth`: `Auth::not_delegable(perm)` is public, so an app can assert its token scopes.
- `scripts/check` refuses a consumer switch patch that adds absolute paths.

## v0.2.0 — 2026-12-20

Base modules `mod-auth`, `mod-audit`, `mod-settings`, `mod-backup`, moved from the web shop
`1c760d3` and made generic (contract: `docs/contracts/v0.2.0-registries.md`, rev 3). Migration
files are byte-identical to the source, so existing databases migrate with no checksum change.

Additive:

- `kit-api`: `KeyRegistry<M>`, `Api::key_component` (publishes a registry as a closed enum
  component), `Api::example_text` (replaces an example string across the document).
- `kit-db`: `Baseline` for fresh schemas, `ModuleMigrations::new`,
  `testing::baseline_diff` (baseline vs history equivalence).
- `mod-auth`: `Auth::with_permission_descriptions`, `Auth::with_not_delegable`, `DefaultRole`,
  `apply_default_roles`.
- `mod-settings`: `SettingsCatalog`, `GroupDoc(s)`, `PublicView`, `read_group`, `SavedLists`.

**Breaking — what consumers change:**

- `kit_db::ModuleMigrations` has a new field `baseline`: add `baseline: None,` to each
  struct literal, or use `ModuleMigrations::new(schema, items)`.
- `mod_settings::Settings` is now `Settings<C: SettingsCatalog>`: `Settings::new(db, catalog,
  lists)`, `routes::<State, C>()`. The shop group types (`SiteGroup`, `SiteBrand`, …), their
  validation, the typed accessors and `SettingsService` move to the app; implement
  `SettingsPort` / `MailSenderPort` with `read_group`.
- Saved-filter lists are a registry: pass `SavedLists` to `Settings::new` and call
  `Api::key_component(&lists)` to keep the `SavedList` enum.
- `mod_auth::NOT_DELEGABLE` → `AUTH_NOT_DELEGABLE` (`admin.access` only); add app scopes with
  `Auth::with_not_delegable`.
- `reseller.access` is no longer in `mod_auth::PERMISSIONS`; the app lists it.
- Fresh databases: auth seeds only `owner` and `customer` (call `apply_default_roles` for the
  rest, also in test setup); settings has no group-key CHECKs and no seeded group rows (reads
  fall back to defaults; rows are created on first save). Existing databases are unchanged.
- `/me` OpenAPI example uses `Example App`; restore yours with `Api::example_text`.

`scripts/check` applies a consumer's pending switch patch from `.dev/consumer-patches/` and
rewires git dependencies on platform crates to the checkout.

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
