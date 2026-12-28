# Rust-Platform — architecture decisions

Status: **locked** (owner approval 2026-12-20). Append-only: new decisions go at the end;
the text of an older one stays, and the later entry names what it supersedes (§16 on §6, §18 on §1 and §15,
§19 on §17, §28 on §2).

Technical names (crates, schemas, tables, routes, env vars) never contain a brand.

---

## 1. Purpose and consumers

Shared Rust kits and generic domain modules for several projects. Consumers today:

| Consumer | State |
|---|---|
| Web shop | source of the first crates; switches stage by stage |
| Bot shop (Telegram) | phase 0; first consumer of the new modules |
| Social CRM | rewrite after the platform matures |

Conventions are inherited from the web shop `docs/rebuild/decisions.md` §3–§7 (stack, module
architecture, API contract = the document of its front end, data rules).

## 2. Ownership

- This repo owns `kit-*`, generic `mod-*`, `ports`, `kit-tsgen`, the starter template and
  `scripts/check`. Consumers own their `app-*` crates and project-only modules.
- Consumers request changes with issues labelled `platform`; urgent-fix PRs are welcome.
  Shared kit contracts and security-critical code (auth, ledger, payments, crypto signer) are
  reviewed by the platform maintainer before merge.

## 3. Repository layout

```
Cargo.toml          # workspace; one shared version for every crate
crates/kit-*        # infrastructure, no domain logic
crates/ports        # traits + DTOs, one file per domain
crates/mod-*        # generic domain modules
template/           # starter app (own workspace, depends on the platform by path)
scripts/check       # quality gate; also builds and tests every consumer
docs/decisions.md   # this file
CHANGELOG.md
```

## 4. Releases

- One workspace version and one git tag `vX.Y.Z` for all crates. Consumers use cargo git
  dependencies pinned to that tag.
- Before 1.0, a minor bump (`0.2` → `0.3`) may contain breaking changes; patch bumps never do.
  Every breaking change is listed in `CHANGELOG.md` and announced to every consumer.
- Code moved from a consumer is copied without history; the source commit is recorded in
  `CHANGELOG.md`.
- `kit-api` changes reach the front ends' generated types through consumers, so they are additive only.

## 5. Core and adapters

- For now the web shop layout stays: pure logic in a `core` module inside each crate,
  building for `wasm32-unknown-unknown` with `--no-default-features`. The wasm32 check grows to
  more crates over time; separate core crates only if a real need appears.
- Each module keeps its own Postgres schema and forward-only migrations in its crate, registered
  through `kit_db::ModuleMigrations`; consumers run them through the shared runner.

## 6. Quality gate

`scripts/check`: migrations registered, fmt, clippy `-D warnings`, tests on real Postgres, wasm32
check, template build, and building/testing every consumer against the local checkout (a copy in
a temp dir with `[patch]` to this checkout) before a tag. No CI for now.

## 7. Release plan

| Release | Content | Consumer need |
|---|---|---|
| v0.1.0 | kit-api, kit-db, kit-egress, kit-http, kit-jobs, kit-llm, kit-metrics, kit-money, kit-tsgen, ports; template skeleton (health, OpenAPI, TS types, migrations) | all |
| v0.2.0 | mod-auth, mod-audit, mod-settings, mod-media, mod-notify, mod-inbox, mod-backup; full template (auth, roles, audit, settings) | the bot shop phase 0 |
| v0.3.0 | kit-telegram (new), mod-fx, mod-wallet, mod-payments, top-up matcher port | the bot shop 1a |
| v0.4.0 | mod-catalog, mod-pricing, mod-inventory, mod-orders, mod-vouchers (+ gift top-up codes), mod-provisioning (new, gateway-panel adapter + HMAC webhook intake) | the bot shop 1b |
| v0.5.0 | mod-subscriptions (new) | the bot shop 1c |
| v0.6.0 | mod-referral (configurable rules), mod-cms + mod-proposals, mod-tickets, mod-reviews, Telegram broadcast | the bot shop 1d |
| v0.7.0 | support conversations (social-CRM-aligned model), AI Suggest pipeline on kit-llm | the bot shop 1e |

- Stay in the web shop: app-server, tool-import, mod-reseller, mod-hr, mod-training, mod-seo,
  mod-kyc. Not moved for now: mod-cryptopay, mod-social (only when a second consumer needs them).
- mod-audit's cross-module dev tests stay in the web shop.
- Freeze rule: a stage's crates are frozen in the web shop from the platform copy until its
  switch PR merges (target ≤ 2 days); kits any time, other stages with a day's notice.
- Referral reversal on refund is a configurable rule in the generic module: on for the bot shop,
  off for the web shop until the owner sets that policy.

## 8. v0.1.0 notes (2026-12-20)

- Source: the web shop `7865fe45613e3a5129878c3e9a76a428bacb1b4e`.
- `kit_db::DEFAULT_DATABASE_URL` is now `postgres://app:app_dev@127.0.0.1:5432/app_dev`
  (`scripts/dev-db` creates it). Consumers that relied on the old branded default set
  `DATABASE_URL`.

## 9. Generic base modules: registries (owner approval 2026-12-20)

- Shop concepts compiled into the base modules move out through **registries that each app fills
  at startup**: media purposes (rules, rendition widths), notification kinds (placeholders,
  default texts per locale, preference category), settings sections (key, schema, validator,
  defaults), inbox kinds, permissions and default roles (each module declares its own), audit
  kinds and labels. Shop lists move to the consumer's app.
- Stored keys stay the same strings, so existing rows stay valid. Constraints that list shop keys
  (mod-media purpose CHECK) are dropped by a forward migration; validation moves to the registry.
- Account deletion and contact-change checks that depend on other domains go through a guard port
  the app implements.
- **API types stay closed:** each registry emits a closed JSON Schema enum of its registered keys
  when the OpenAPI document is built. Acceptance test for a consumer's switch: its generated
  `schema.ts` is byte-identical.
- Split: **v0.2.0** = mod-auth, mod-audit, mod-settings, mod-backup (the bot shop phase 0);
  **v0.2.x** = mod-media, mod-notify, mod-inbox. Registry APIs are sent to the web shop for
  review before each copy; the freeze starts at the copy.

## 10. v0.2.0 notes (2026-12-20)

- Source: the web shop `1c760d3` (mod-auth, mod-audit, mod-settings, mod-backup).
- Byte identity beats neutral docs: doc texts of moved modules stay verbatim; only examples are
  overridable (`Api::example_text`). The `/me` example default is neutral.
- No new ports: the existing `SettingsPort`, `MailSenderPort` and `KycPort` cover the needs rev 2
  wanted new ports for. A full permission registry is deferred; v0.2.0 ships descriptions and
  non-delegable scopes as app input.
- Fresh-database equivalence is checked on catalog snapshots and row counts
  (`kit_db::testing::baseline_diff`), not `pg_dump` text.
- A breaking release is gated on consumers as they will be: `scripts/check` applies each
  consumer's switch patch (kept in `.dev/consumer-patches/`, never in the consumer's repo).
- The bot shop uses the web shop's `mod-wallet` (pinned at `7865fe4`), whose `ModuleMigrations`
  literal cannot build against v0.2.0 kits. The bot shop moves to v0.2.0 once the web shop's
  switch is merged (pin `mod-wallet` at that commit) or once `mod-wallet` moves here; until then
  the v0.2.0 gate runs without the bot shop (`PLATFORM_CONSUMERS`), and the bot shop stays on its pins.

## 11. mod-provisioning and mod-subscriptions (owner decision 2026-12-20)

- Built in the bot shop first, then moved here as generic modules (same path as the v0.2.0 modules:
  contract, copy, freeze in the bot shop, switch patch). The bot shop keeps them brand-free and inside
  the module rules (own crate and schema, ports and IDs only, forward-only migrations) so the
  move needs no rewrite.

## 12. v0.2.2–v0.2.5 notes (2026-12-20)

- App input is a `static` value the app builds (purposes, inbox catalog, notify catalog), not a
  trait with associated items; each module ships a `check_*` function the app runs in a test.
- A consumer's urgent fix to a module that already moved goes out first as its own patch release
  from a branch off the last tag; the planned module takes the next number (v0.2.4 was the
  mod-media rendition fix, mod-notify became v0.2.5).
- A job dedupe key that encodes output rules carries a policy version (`:v2`); changing the rules
  bumps it together with a migration that re-queues the affected rows.
- Shared secrets' domain-separation labels belong to the app (they name it); the module pins the
  construction with a hand-built test and the app pins its old tokens with a fixture test.
- Test suites of moved modules run against a test copy of the source app's catalog, checked
  against the source text string by string; brand-bearing samples become neutral (`Acme`).

## 13. Consumer priority (owner decision 2026-12-20)

- Work for the bot shop, the web shop and, once it becomes a consumer, the gateway panel always comes before
  the social CRM's. Its requests (reviews, freezes, copies, releases) are taken only when
  nothing from those three is pending; a ready contract for the social CRM waits behind their work.
- So the bot shop's v0.3.0 goes before any Social module; the first modules for the social CRM land in later releases.

## 14. Shared crypto and rate limits (2026-12-22, the web shop audit)

- One construction for secrets at rest: ChaCha20-Poly1305 with a random 96-bit nonce, stored as
  `nonce || ciphertext || tag`, with `aad` naming the row. Modules use `kit-crypto` instead of
  their own `crypto.rs`. New purpose keys come from `Key::derive` (HKDF); `derive_hmac` exists only
  so keys already derived as `HMAC(master, label)` stay the same.
- Known-answer tests for crypto come from an independent implementation (RFC vectors plus values
  computed outside the crate), never from the crate's own output.
- Rate-limit counters stay in the calling module's own schema (`schema.rate_limits`); the kit holds
  the SQL. Table names reach SQL text only after `check_table` (lower-case `schema.table`).


## 15. Database limits and request spans (2026-12-22, the web shop audit)

- Pool session limits (`statement_timeout`, `lock_timeout`,
  `idle_in_transaction_session_timeout`) are the app's choice: `Db::connect_with` with
  `SessionTimeouts`, off by default so existing pools keep their behaviour. Long work raises them
  for its own transaction with `SessionTimeouts::set_local`.
- Migrations ignore the pool's limits: the migration connection lifts them while it holds the
  migration lock and puts them back afterwards. Each transactional migration runs with
  `SET LOCAL lock_timeout` (default 5 s) so a blocked migration fails instead of queueing every
  query on the table behind it; `statement_timeout` stays off unless `migrate_with` sets it.
- A file whose first line is `-- kit:no-transaction` runs outside a transaction (for
  `CREATE INDEX CONCURRENTLY`), one statement per file, written to be re-runnable.
- `kit-http` owns no request layer, so the request span (request id, method, matched route) stays
  in the app's own observer layer.

## 16. Public repository hygiene (owner decision 2026-12-22)

- The tracked files name no private project: consumers are "the web shop", "the bot shop" and
  "the social CRM". This rewording is the one exception to the append-only rule. The gate's
  consumer list, interim sources and brand words are machine-local (`.dev/gate.env`).
- §6 is superseded where it says "No CI for now": CI runs the gate without consumers, plus
  `cargo deny`. The consumer gate stays local and is still required before a tag.
- An API token is refused on `Access::Authenticated` routes, so the OpenAPI document no longer
  lists `bearer` there; the kit's own codes `session_required` and `payload_too_large` are declared.

## 17. Quality standard and license (owner decision 2026-12-22)

- [`quality.md`](quality.md) is the bar for all code, present and future. The gate enforces the
  measurable part; its limits only get stricter.
- License: proprietary, all rights reserved, source available for viewing only (`LICENSE`). The
  repository stays private until the owner opens it.
- Commit messages, pull requests and files carry no tool signatures.
- `kit-jobs` has a second migration constant (`MIGRATION_2_SQL`): a host that registers
  `MIGRATION_SQL` with its own runner registers the second one after it. The first never changes.
- Requests to URLs a user or a third party chose use `EgressRequest::public_only`.

## 18. API contract and checks (2026-12-22)

- The API contract §1 refers to is now [`contracts/http-api.md`](contracts/http-api.md) in this
  repository; the web shop's document is no longer the source.
- §5 holds for `kit-tsgen`, `kit-money` and `kit-crypto`, which the gate builds for wasm32. In the
  other crates `core` modules are free of I/O by review only.
- Error codes of the kits have one list, `kit_http::i18n::KIT_MESSAGES`; `ErrorCode` in every OpenAPI
  document is made from it. Codes of single fields are in `KIT_FIELD_MESSAGES`.
- The gate proves with `cargo metadata` that a consumer copy builds against this checkout
  (`scripts/consumer-sources`).
- §15 is superseded where it says that the migration connection gets its limits back: the runner works on
  a connection of its own, which it closes at the end.

## 19. Open source under the AGPL (owner decision 2026-12-23)

- The repository is public. The license is `AGPL-3.0-only` with an attribution term under its section 7(b)
  (`LICENSE`, `NOTICE`); this supersedes the license in §17. It is the strictest widely used open-source
  license: copies name their source, and an app built on the crates opens its own source to its users, also when
  it only runs as a service.
- The copyright holder's own products are not bound by it. For that to stay so, contributions come with the
  right to license them under other terms (`CONTRIBUTING.md`).

## 20. Performance is measured (2026-12-23)

- A review of the code alone had passed work that every request paid for nothing. What a request costs before
  its handler is now counted in tests (allocations of the kits, statements of the sign-in check), and a change
  made for speed states a number from before and after.
- `Db` pools check a connection before use only after a second of idleness. The check cost every single
  statement a second round trip before its own: `SELECT 1` through the pool takes 80 µs instead of 103 over a
  local connection, and one network round trip less elsewhere. The price is that a restart of the database fails the statements that take a
  connection in that second, as it fails those already running.
- `Principal::permissions` stays a plain set that `Caller` copies. Sharing it would change a public field; it
  waits for a release that breaks `kit-api` anyway.

## 21. What grows, and what work costs in the background (2026-12-23)

- §7 stands: request logs and finished jobs are kept, also `audit.http_log` and `kit_jobs.jobs_archive`. They
  are part of every full dump, so a busy app reaches the time limit of its backup first. `mod-backup` warns
  at half of it and does not repeat a dump that exceeds it.
- `NOTIFY` stays out of the transactions of requests: Postgres lets those that notify commit only one after
  another. Jobs and staff actions still notify inside theirs, where a lost signal would touch many users.
- Images are resized in 8 bits per channel by `fast_image_resize`. The filter of `image` needs 16 bytes for
  each pixel of an intermediate picture as wide as the source.

## 22. kit-telegram (2026-12-24)

- The Telegram kit of the bot shop becomes a shared kit; its contract is
  [`contracts/kit-telegram.md`](contracts/kit-telegram.md). It keeps the schema `tg` and its three migrations byte
  for byte, so the existing database moves over without a step.
- Number and calendar formats stay out: they are not about Telegram, and `kit-money` writes amounts in its own way.
- The updates of one sender are handled in turn inside the router, not in each app. The turns hold in one
  process, which is where the webhook of one bot is served. `FlowStore::advance` covers the rest.
- §5 also holds for this crate: the gate builds its `core` for wasm32.

## 23. kit-tenant and kit-kv (2026-12-24)

- Both come from an app that serves many tenants from one database, and became kits because nothing in them is
  about that app. Whoever has no tenants does not depend on `kit-tenant`.
- The database keeps tenants apart, not a condition in every query: a forgotten condition returns the rows
  of the tenant that asks, not those of another. The conditions stay, for the indexes, and a test finds queries without one.
- `kit-kv` has no Redis behind it. An `UNLOGGED` table does for caches, flags and locks, and it is one server
  less to run; an app that outgrows it implements the same trait over something else. Its rows may be lost at any time, so backups leave them out.
- Rate limits stay in `kit_db::ratelimit`; there is no second one in `kit-kv`.

## 24. A first factor of the host for staff (2026-12-27)

- A host may check another first factor than the password, such as a linked Telegram account, and then calls
  `mod_auth::open_staff_sign_in`. It replaces the password only: every staff sign-in still ends with TOTP or a passkey,
  and the function has no variant that skips it.
- `mod-auth` does not know the factor or the link: they stay in the host, which answers for them. The method is
  a constant of the host's code and goes into the audit log, never something a person typed.
- The e-mail of a staff account changes in one place for the panel and the CLI. Nobody changes their own in the
  panel: a stolen session could shut its owner out. An only owner uses the CLI.
- Whoever changes a colleague's e-mail to a mailbox of their own can sign in to the customer side of that account,
  not to its staff side. Accepted, because the caller must hold every permission of the colleague, the old address gets a
  notice, the change is audited, and it counts towards the hourly limit on customers' contacts.

## 25. A forgotten staff password (2026-12-27)

- The mail replaces the password only. The next sign-in asks for TOTP or a passkey, and the limits on second factors
  stay, so a mailbox alone never opens a staff account. Setting the password does not sign in.
- `mod-auth` writes no mail: it queues the request, and the host's handler asks for the token with
  `send_staff_password_reset`. So the token exists only in the mail, its hash only in the database, and neither is in the
  queue or a log.
- An account has one open reset at a time, held in `staff_credentials`. Whatever ends the sessions of the account
  ends it too, as does signing out everywhere else.
- An unknown address gets the answer of a known one. The hourly ceiling per address does not hold up a network the
  account was used from before: strangers can fill it. Accepted: whoever fills it and then asks from such a network
  learns that the account exists, and an owner on a new network is kept out for as long as it stays filled; the CLI
  sets a password at any time.
- The events after a new password or authenticator are queued aside: a broken queue is logged and does not
  stop the recovery of an account.

## 26. Staff sessions opened by the host (2026-12-27)

- The owner's decision; it replaces the first point of §24 for a host that asks for it. With
  `Auth::with_host_staff_sessions` the host may also open a full staff session after its own check, without a password and
  without a second factor. `open_staff_sign_in` stays as it was, and so does the sign-in with a password.
- Accepted: whoever takes over the host's factor, such as a linked Telegram account, has the staff account and everything
  its roles allow. So it is off by default, and the host tells the person about every such sign-in elsewhere.
- A session and a waiting sign-in keep the method of the host. When the link behind it is gone, `end_staff_sessions` ends
  what it opened and nothing else. Both ways of the host share one hourly limit.
- A new authenticator or e-mail takes an account back. The host removes its link when it handles the event, which may be
  late, so `open_staff_session` asks when the link was made and refuses one from before that. A new password
  leaves links alone: it says nothing about them.

## 27. mod-wallet and mod-cms (2026-12-27)

- The owner agreed to publish both here; until now they lived in the web shop. They move on the schedule of this repo, not
  on that of a consumer: an app keeps its own copy until it takes the tag.
- The migrations moved byte for byte, with the same versions and names, so an app that ran them has nothing to run again.
  `cms` 6 was added here. References in the comments of `wallet` 4 and 5 point to earlier documents that are not public.
  The public API is the same. What both took from the web shop's helper crate comes from `kit-api` and `kit-http`.
- `mod-wallet` moves money only through `ledger::post` and `post_on_credit`, inside the caller's transaction: a payment and what it
  pays for commit together. The integrity check reports and never repairs; a person decides about a difference.
- `mod-cms` implements `ports::proposals`, so a host may let an assistant propose texts that a person approves. The module that
  stores proposals stays in the host.
- `mod-cms` returns Markdown and never renders it. The site that shows it renders and sanitizes.
- An address that has been public belongs to the site, not to the draft: `mod-cms` lets only `cms.publish` move it, leaves a
  redirect, and writes both to the trail. A page that is public wins over a redirect from its path; until then the
  redirect stays. A redirect to an entry that is not public answers 404, so it never tells the address of a draft.
- A queued `cms.published` is never taken back. Each version of a scheduled entry queues its own, and the handler asks
  `Cms::is_public` when it runs.

## 28. Requests of private projects stay private (2026-12-27)

- Replaces the point of §2 about issues labelled `platform`. A project that is not public asks the maintainer directly;
  its names, code and internals never go into an issue, a pull request or a comment here.
- Issues are for what anyone may read: a defect or a wish that is described in terms of this repo alone.

## 29. kit-telegram beyond the router (2026-12-27)

- The kit reads and sends what the Bot API has for groups, media and connected accounts; what it means for a product stays
  in the host. So the router keeps its kinds, and the host reads the others from the `Update`.
- The kit has no table for the secret of a webhook: hosts keep it with their channel, encrypted or hashed, and lock it in their
  own way. `heal_webhook` asks for it through a trait and holds the order of the steps, which is what is easy to get wrong.
- The content of a contact or a place is now kept in the types, because hosts need it. `Debug` still shows none of it.

## 30. Addresses that others choose (2026-12-28)

- `kit_egress::Guard` stands beside `Egress` and always connects directly. A relay resolves names itself, so a guard behind one
  would promise a check it cannot make. A host that must use a relay keeps `public_only`, and the relay refuses private addresses.
- The guard refuses a name if one of its addresses is not public; `public_only` drops that address and uses the others.
  Changing `public_only` would refuse hosts that work today.
- What a caller sends belongs to the first origin. A redirect to another one gets no header and no body, and the way back
  does not bring them back. A host that needs a key on the second origin asks for it itself.
- An error status is an answer. What counts as media, or as a delivered webhook, is a question for the host.

## 31. The time of a new staff password (2026-12-28)

- §26 stays: a new password leaves the links of a host alone. A host that wants it otherwise compares the time of its link with
  `staff_credentials_changed_at`, which counts a new password too.
- The events stay aside (§25). A host that must not miss a change reads the time, which commits with the change.

## 32. What a job can do besides succeed and fail (2026-12-28)

- `JobError` gets no variant and `JobCtx` no field: hosts match the one and build the other in tests. Putting off and saving a
  state are methods of `JobCtx`, and only the handlers that use them pay for a statement.
- Putting off takes effect when the handler ends. Had it released the job at once, a second worker could run it beside the
  rest of the handler.
- The count of attempts never goes back, because an attempt that lost its job is told apart by it. The limit grows instead.
- There is no setting for a limit per queue or kind: a worker of its own is that limit, and several run in one process.
- A claim visits each priority that waiting jobs have. That is cheap for a few fixed numbers, and it never reads through
  jobs that wait for a later time.
- The price of priorities is about 0.1 to 0.2 ms for each claim, which takes up to a batch of jobs. With one job per claim
  and 900,000 waiting, three of four paired runs had 23 to 27 % fewer jobs per second than before, and one had 9 % more.
- The index by time alone is dropped, not kept beside the new one: with both, the planner took the wrong one and a claim
  read thousands of jobs. `run_next` therefore looks at the first job of each priority too.
- `hand_over` marks the job with `-infinity` in `put_off_until`, so that a job with a successor cannot be put off as well.

## 33. Jobs that share a key are one row (2026-12-28)

- A coalesced job that is asked for again while it runs is not a second row that waits behind it, but a mark (`rerun_at`) on
  the one that runs. Two rows would need a claim that looks for the running one, and a job that fails would collide with the
  one that waits.
- An enqueue that joins a waiting job locks its row until the caller commits. The job can thus not start between the change
  and its commit and miss it. For a running job the same lock holds back its end, hence the advice on short transactions.
- A join drops the saved state, of a waiting job at once and of a running one when its attempt ends. Otherwise the next
  attempt could go on behind the place that has just changed.
- A joined job whose attempts are exhausted runs again instead of dying: the change that came last has not been handled.
- The attempts of the runs before count as `put_offs`. The number of the attempt never goes back (§32), and the backoff
  starts afresh with the limit of the job that joined.
- A job has one key. Two of different kinds would need two rules for one conflict.

## 34. Sweeps, batches and work once per interval (2026-12-28)

- The loop over batches is in `kit-db`, not `kit-jobs`: modules without jobs delete old rows too, and three crates had a loop
  of their own.
- `once_per` is in `kit-kv`, because it needs only the store. It is a saving, not a lock: the entry is as disposable as the rest.
- A source of `DueSweep` is a function, like the handler of a worker, and no trait. It gets no time: due is what the clock of
  the database says.
- The sources run side by side, each within a time limit. One that hangs would otherwise keep the later ones, or the next
  sweep, from ever running.
- The job of a sweep succeeds also when a source fails. The next tick is the retry, and a source that is broken for a day
  must not leave thousands of dead jobs.

## 35. Schedules stay in the code (2026-12-28)

- There is no table of schedules and nothing that installs or repairs them. A scheduler computes its ticks from the clock, so a
  database that is restored or emptied has them again at once, and a changed interval holds from the next start.
- A module offers its tasks as a function that takes the `Scheduler` and returns it, so there is no trait for that.
- `catch_up` looks into the archive as well, since archiving a job frees its key. Only a start pays for that.
- A tick that becomes due while the one before is enqueued is no longer skipped; of several, the latest is enqueued.

## 36. Files that pass through the server are a kit (2026-12-28)

- `kit-files` is a crate of its own and not a part of `mod-media`. That module gives browsers presigned URLs to an object
  storage and keeps rows on it; a host that takes files itself needs neither.
- The crate has no table. Owners, quotas, retention and references need rows, so they belong to a module.
- A store never overwrites. A key names the same bytes for as long as it exists, so that a stored size or hash stays true.
- On disk a directory ends in `~`, which no key has, so that `a` and `a/b` can both be files as in every other store.
- The disk store gives a file its name with a hard link, because that fails if the name is taken; a rename would replace.
- There is no store on S3 yet: nothing asks for one, and the trait leaves room for it.
- Only types known as passive keep their type in a download; a list of the dangerous ones would miss some. PDFs are saved, not shown.
- What a browser shows is sandboxed, except audio and video: tried in Chromium, it does not play them in a sandbox. Only the
  usual types of them are shown, and no playlist, which names other addresses.

## 37. Joined jobs, late ticks and `run_next` once more (2026-12-28)

- A change that joins a job (§33) has at least the attempts it asks for, also if the job has a retry left. Otherwise the last
  attempt could die of a short failure and take the change with it. Of several that join, the most attempts count. The backoff
  goes on, since the failures are real.
- A task that catches up looks into the archive for each tick that is over a minute late, not only at the start (§35). A
  process that was cut off or asleep could otherwise run a tick again that another one had run and archived. After the clock
  was set back it does so for every tick up to the time the clock had come to.
- `run_next` looks at the first job alone and at up to 32 only if that one is locked. With 20 jobs of the kind before 200,000
  others that took 0.9 ms instead of 10. It compares with the clock and not with the start of the transaction.

## 38. Server files in the media library (2026-12-28)

- They are rows of `media.media` with another `backend`, not a table of their own: the library, erasure, export, deletion
  and clean-up hold for them without a second version of each.
- Only private purposes. A public file needs a permanent URL, and the module does not know the routes of the host.
- A file is counted against the quota when its size is known, in the transaction that makes it ready, and given back in the
  one that records its removal. `quota_owner` says that it is counted, so the sum can be checked at any time.
- The caller names the quota owner with the file. Who uploads and whose space it takes are often not the same, and only the
  host knows.
- Presigned uploads are not counted. Their `complete` would need a new error, which changes the API of every host.
- The module makes the keys. An import stores its files anew instead of bringing keys along.

## 39. Deleting files that nothing needs (2026-12-28)

- The records themselves are asked, through a port, in the transaction that deletes. A table of references in the library
  would be a copy that can be wrong, and a wrong one loses a file.
- A record locks its files before it is written (`claim`), a deletion locks them before it asks. Whoever comes second sees
  what the first one did.
- With nothing registered to ask, a deletion is refused instead of finding every file free.
- Rules such as "delete after 90 days" stay in the app: they select by its own data (channel, conversation, tags). It runs
  them as a schedule of `kit-jobs` and passes the files it found to `delete_unused`.

## 40. Audio and video (2026-12-28)

- `kit-av` is a crate of its own. It has no rows and no owners, and an app that converts recordings does not need the media
  library for it. The library does not probe on its own: the app looks at a file when it needs to know, usually in a job.
- `ffmpeg` runs as a process and is not linked. A crash or an endless decode then costs one conversion and not the server,
  and the host updates it with its system.
- What a channel accepts is a named profile and not a list of arguments from the caller, so nothing from outside gets into a
  command line.
- Photos in HEIC and AVIF are refused. The versions of `ffprobe` in use give the size of one tile for that of the photo, and
  no size is better than a wrong one.
- The memory of the programs is limited from outside with `prlimit`, as `ffmpeg` does not count what the libraries it uses
  take. The limit of pixels comes first and gives the clearer error.

## 41. Workspaces (2026-12-28)

- `mod-tenancy` has services and no routes. What a client sees of a team differs per app, while who may do what does not.
  Every method takes the caller's connection, so that the app's own rows and its audit entry share the transaction.
- The app names the permissions and the roles in code (`PermissionCatalog`). Only `owner` and `custom` are reserved. A changed
  preset applies to everybody who has it at once, because the database stores the role and not what it holds.
- Changes to one team take the lock of the workspace's row and not those of the members. They are rare, and with one lock no
  order of members has to be kept. An account is locked before the workspace, as its deletion does it.
- An invitation is accepted in one transaction, together with the account an app may create for it. Nothing has to be
  undone by hand: a rollback leaves the invitation open.
- Whoever sent an invitation answers for it. It ends when they may no longer give what it offers, and that is checked again when
  it is accepted. It rests while their account is not active.
- Facts about accounts come from the existing `UserDirectoryPort`, which gained `find_by_email`. A port of its own would have said
  the same twice.
- A suspended workspace takes nobody in and changes nobody's access. Leaving, removing and revoking still work.
- Owning a workspace blocks the deletion of an account. The owner hands it over or the app deletes it.
- Events for other modules are off until the app asks for them, as a job of a kind without a handler waits for ever.

## 42. Passwords of members (2026-12-28)

- They are part of `mod-auth` and not a module of their own. A session, the end of all sessions and the deletion of an account
  have to know them, in the same transaction.
- Methods and no routes, as for workspaces: the paths and bodies of a sign-in differ per app. The rules do not.
- The address is the confirmed identity of the account and not a second copy next to the password.
- A code of the authenticator guards the password only. Who signs in by a code to the phone or through another provider has shown
  something else already, and the app decides whether to offer both.
- Wrong passwords never lock an account for everybody: a network it has signed in from before is held to its own limit only.
  Wrong codes do lock the second step for the day, as whoever enters them has the password.
- Whatever ends the other sessions of an account ends its trust in browsers too. The token of a reset keeps the end it was
  made with, whatever is asked for later.
- A reset by mail does not turn the authenticator off. That takes the support of the app (`reset_second_step`).
- Data of another system comes in as plain values, a hash in a known format and a secret in the clear. Reading the tables of that
  system and opening its encryption is the job of the import and not of the library.
- The address of the client comes from the connection back to the first proxy that is not trusted. The first entry of
  `X-Forwarded-For` is what the client wrote.

## 43. Access keys of workspaces (2026-12-28)

- `mod-access-keys` is a crate of its own and not a part of `mod-auth`. Keys belong to a workspace and borrow the rights of
  a member, which `mod-auth` knows nothing of. The tokens of staff there stay as they are.
- What a key may do is worked out at each call from what its creator holds then (`WorkspaceAccessPort`). A copy on the key
  would outlive the right.
- A key of somebody who may no longer manage keys rests and works again when they may. One of somebody who left is ended for
  good: the app calls `revoke_of` in the hook, as no trigger crosses schemas.
- The log of calls is in this module and not in `mod-audit`. It is deleted after 90 days, while an audit trail only grows.
  The staff viewer reads it as one more source.
- The line is written before the answer leaves, so that a program that was told of a change finds it in the log. This costs one
  write per call.
- A key counts against its own limit before anything else about it is looked at, and against the limit of the workspace
  only when it may make the call: keys that do not work take nothing from those that do.
- The deletion of an account marks its keys. From then on the log keeps no address for them, not even that of a call that
  was under way.
- Unknown tokens count against the network they come from, and only they: a key that works is never refused for what others
  at its address do.
- The surface comes from the router and never from the URL, which can be spelled in many ways.

## 44. Conversations with language models (2026-12-28)

- A second port next to `LlmPort` and not a larger one. Modules that need a text keep five fields to fill in, and `TextOnly`
  serves them from the same router.
- `kit-llm` has all providers and no trait for more of them. Eight speak one format with differences that fit in a table, three
  have their own. An application that needs another one implements `LlmChatPort`.
- A route says both where a call goes and which model it asks for, so one text field in a settings page is enough.
- The key is found by the application for every call. A key that is missing is an error and never replaced by the key of
  the application or of another provider: who pays must not depend on a gap in the settings.
- The address of a provider comes from the deployment. If a tenant could set it, the keys of others could be sent there.
- Nothing is repeated on the same route, and going on to another provider is an option. Both cost money that the caller may
  not have counted. A refusal of the request itself (4xx except 429) ends the call, as the next model would get the same request.
- What a provider wants back unchanged is a part of the message with its name on it. Other adapters drop it. A field per provider
  would have to grow with each of them.
- Structured answers use the way of the provider where it has one. Where it takes no schema next to tools, that is an error
  and not a silent choice of one of the two.
- Contact details are withheld by default, with the setting of the router as the ceiling and that of the call below it.
  Files, schemas and the opaque state of a provider are sent as they are. Reasoning that is signed over a text which
  changed is left out, because the provider would refuse it.
- Costs are integers and rounded up, read from the digits of the provider and not through floating point numbers.
- No streaming. No module shows an answer while it is written, and half an answer cannot be checked.
- A model is looked up in the catalog under the name at the gateway, without the date of a release. When several fit, none is
  taken.

## 45. Conversations of all channels (2026-12-28)

- `mod-conversations` knows no platform. The application turns webhooks into events and gives a provider per channel. An
  account whose channel has none is still read; it only cannot be written to.
- An event that comes too early is an error (`NotReady`) and not stored aside. The application has the event and a queue
  already, and a second store would need rules of its own for how long to keep it.
- Methods run in the transaction of the caller and return what changed. The delivery has no caller, so it tells a `ChangeSink`
  inside its own transaction. An outbox works with both.
- The row of a message is the truth and the job only a reminder. A sweep finds rows whose job is lost.
- An attempt writes down that it begins before it talks to the platform. A beginning without an end therefore means that the
  message may have arrived. Sending twice is worse than not sending: a customer sees the first and nobody can undo it. So
  each provider says what can be done then, and the default is to stop and let a person look.
- A retry uses the same key while it is open whether the first one arrived, and a new one when it certainly did not. The same
  key would be dropped as a copy, a new one would hide a real copy.
- That a message was sent is written down whoever holds the claim by then; that it failed, only by who holds it.
- When a provider cannot look for a message, a copy that an event told of can still settle the doubt: it has the same words
  and kinds of files and was sent while the attempt ran. Without words there is nothing to compare, so a person decides.
- A message that came back keeps the ids of its earlier copies. News of those copies count no more, and none becomes ours again.
- Two people can edit one message, one of them in the app of the platform. The later one stays, by the time of the platform.
  Many keep whole seconds, so ours counts from the beginning of its second. More room for clocks that are behind would let
  an earlier edit win whose event is late, and events are late more often than clocks.
- The platform reports our own messages too, sometimes before it answers. That copy is removed when the answer comes, and
  what it knew by then, such as `read`, is carried over.
- The messages of a conversation go out one after the other, one with an open end first. That keeps the order, and only one
  message at a time can have an unknown copy. A failed one lets the next go: what was written after it can still be right.
- Before a closed window refuses a message, the platform is asked once when the contact last wrote: we may have missed it.
- A wait that the platform asks for costs no attempt during the first day, or a busy platform would fail every message.
- An answer to a comment that is not here is too early as well. Only the application knows when a comment will never come, so
  it applies the event again without its parent then.
- What a platform sends is cut to a limit and not refused: a refused event would come again for ever.
- An account with years of messages is deleted in batches over several runs, from the leaves up.
- Contacts are another module behind `ContactsPort`. The locks of senders have public names and an order, so that contacts can
  be merged and split while messages come in.
- Answers to comments through this module come later. They need rules of their own per platform.

## 46. Contacts that can be merged and split (2026-12-28)

- `mod-contacts` never merges on its own. It joins a new sender to a contact by a number for which the channel vouches, and
  all else is a suggestion for a person. A wrong merge shows one customer the messages of another.
- The contact that goes is deleted and not marked. A marked one would have to be left out of every query of every module.
- A merge moves rows by a list of followers, each in the transaction of the merge. The module does not know the tables of
  others, and one that forgets to register leaves rows without a contact, so the list is a part of building the module.
- An undo gives back the rows that the merge moved and that are still where it put them. What somebody moved or changed
  since then stays, and the undo says how many. Rows that came later go along only by the identity they came from.
- A field goes back only if it still has the value from the merge. Later merges into the same contact are played again
  without the one that is undone, so merges can be undone in any order and no value outlives the contact it came from.
- The snapshot of a merge holds personal data. It is deleted after 180 days and the entry in the history stays. Its shape has
  a version and a stored example in the tests, because an undo reads what an earlier release wrote.
- The locks of the senders are taken before the rows of the contacts, in the order of `mod-conversations`. If an identity
  joined between reading and locking, the merge answers `contact_changed` and does not take more locks out of order.
- "These are two people" outlives a merge: what was said about the one that goes holds for the one that stays. So do open
  suggestions. The open one about the two is accepted by the merge even when nobody names it.
  An undo leaves what another merge into the same contact says as well. If the other contact was merged itself in the
  meantime, the word about it is not followed there: at worst a suggestion is made once more, or one of the same strength
  is not made for the two that stayed.
- The snapshot of a merge goes with its undo, for it can hold values of others that were merged before.
- The history names the people and contacts of the suggestions it keeps in a column of its own, so that the deletion of an
  account or a contact takes them out of there as well.
- Names compare weakly and only with two words or more, and a name that more than five have says nothing. A number that
  somebody writes is of medium strength: it may be that of a friend.
- The application protects contacts by a code of its own, such as one for people of the team. The module knows no reason.
- An address that a program read from a chat is marked as such and never becomes the word of the team by a merge.

## 47. Events of a workspace and webhooks (2026-12-28)

- `mod-events` records what happens; it is not the outbox of `kit-db`. The outbox tells other modules what to do and is
  empty afterwards. Events are for receivers that the workspace chose, and are kept for programs that ask.
- Consumers are asked in the transaction of the change whether they want an event. A setting that is changed at the same
  time counts for the next event; nothing is cached.
- The feed gives an event its place when it is read first, not when it is written. A number from the insert is committed
  in another order than it is given, and a reader would skip what comes later with a smaller one.
- The data of an event is what a receiver outside may see. There is no second, inner form of it. It has at most 256 KB,
  since every receiver gets all of it with every attempt.
- A change that nobody wanted to hear of still makes the last event about the subject out of date, so the next one is not
  taken for a repetition.
- `mod-webhooks-out` finds the endpoints in a job, not in the transaction of the change: the jobs of the endpoints have
  keys, for which the changes of a workspace would wait for each other.
- One job at a time sends to an endpoint, so a receiver that hangs takes one place of the worker. After three failures in a
  row the endpoint gets a pause that grows to ten minutes, and then one request decides. Jobs of endpoints that failed or
  took five seconds to answer wait behind the others, and the job that finds the endpoints of an event goes before all.
- An answer from 400 to 499 is about one message, except 408, 410 and 429: it is tried again as any other failure but
  brings no pause, for a receiver that does not want some messages has to get the rest.
- A job that others join takes the best priority of them (`Job::coalesce`). Otherwise an endpoint that works again would
  stay behind.
- The attempt counts before the request leaves: a process that dies makes it again later, so an event can come twice. It is
  lost only when all attempts fail, when the endpoint is switched off, or after the 30 days of the log.
- An endpoint is switched off after three days without a success, once one delivery has used all its attempts or after
  a hundred failures: where much waits, no delivery comes to its last attempt.
- The status decides whether an event arrived. A receiver that answers 200 has it, whatever its body does afterwards. Two
  seconds are enough for the start of the body.
- Order is not promised. A failed delivery does not hold up the ones after it.
- What waits for an endpoint that is switched off is given up, also when it is on again before a job ran: each delivery
  has the number of the period it belongs to. Switching it on starts with new events, also when the job of an older one
  runs only then; what is in the log can be sent again.
- Deliveries are deleted with their event by whoever forgets a person. The jobs that give up or delete many skip what such
  a deletion holds, instead of waiting in the other direction.
- The deliveries have no foreign key to the endpoint. A job deletes them after it, in parts.
- Tests and repeats are limited by workspace, for an endpoint is quickly deleted and made anew.
- The body is stored as it is signed. Every attempt sends the same bytes with the same id.
- The answer of a receiver is kept only as a short excerpt, for the team that set the endpoint up.

## 48. Live events (2026-12-28)

- `kit-realtime` tells a page that something changed; the page reads it again. Nothing is stored or replayed, so there are no
  ids to continue from and no table. After a loss the client hears `resync`.
- The rooms of a client come from the application's `Gate`. A client never names one, so there is nothing to check later.
- A message goes out with `NOTIFY` in the transaction of the change. One that is too long for a notification travels in
  several of them, instead of through a table that would need cleaning.
- A stream whose rights changed ends, and the client connects again. Changing the rooms of an open stream would leave it
  unclear which events it missed.
- The rights are checked again by a task of their own, so a slow answer holds up no event. If they cannot be told for ten
  minutes, the stream ends.
- A client that does not read keeps its connection, but not its place: a stream that has to end leaves its rooms at once.
- The order to end the streams of a user or a session is a message like any other, so it belongs into the transaction that
  takes the right away.
- The limit of streams for a user holds for each process.
- It has a handler that the application mounts, and no route of `kit-api`, whose routes answer once and are documented so.

## 49. Webhooks of other services (2026-12-28)

- `kit-webhook-in` stores an event before the service hears 200, and handles it in a job. Whatever the handler writes is in
  the transaction that marks the event as done.
- The application says what to do in each state of a subject: store, drop or refuse. The kit does not know the states.
- The limits are counted in the process, without a query. So they hold for each process and not for all together, but a
  flood of forged requests costs the database nothing.
- Names that nobody has are counted for each network before the application is asked, and four at a time are looked for. A
  name that somebody has, or that was asked for before, does not count: a service sends for all accounts from few addresses.
- The question who somebody is runs on a task of its own. It goes on when the client hangs up, so hanging up is no way
  around these limits.
- The limit for signatures that do not match never refuses one that does. Otherwise whoever knows an address could shut out
  its service.
- The limit for genuine requests is counted after the check, for the same reason. Where a service signs no time, a request
  that was recorded can use this limit up. Only the service could change that.
- The ways to sign are a closed list in the kit. A service with another one is an addition here, not a hook for the
  application, where a mistake would let anybody in.
- A subject is remembered for ten seconds. After a signature that does not match it is asked for again once it is a second
  old, so that a new secret counts at once.
- Events are handled in any order and at the same time. A handler that needs another event first says so and is asked again,
  for ten minutes at most.
- An event that is due and whose job is lost is found by a sweep, which moves its time on. A long queue therefore hides
  nobody.
- What a subject was is known for ten seconds, so an event can still arrive after its removal. Deleting the events is
  repeated a little later, instead of a query for each request.
- The content of an event is deleted when it is done; its id stays for 30 days, to know it again.
- The content is `json` and not `jsonb`, which refuses a NUL in a text that people can send.

## 50. AI in a workspace (2026-12-28)

**All of them**

- Each module has the parts of the application that it needs in one trait of its own and depends on no other module. An
  application that uses only the log, or answers customers of a store that is not `mod-conversations`, takes no more.
- Nothing holds a connection during a call of a model. What was read before is looked at again in the transaction that acts.
- Words of customers go to a model as the user, never as instructions, and what is put in a frame loses the signs with which
  it could end the frame.

**`kit-ai-agent`**

- An answer with a call that cannot be used, or one that was cut off, runs none of its calls. Half of what a model meant is
  not what it meant.
- A tool says of its failure whether something was changed. After a change that was cut short the run ends at once, and
  no other model takes it. A tool that has not ended five seconds after the deadline counts as one that changed something.
- A model that cannot do what the request needs is passed over like one that refuses the input.

**`mod-ai-usage`**

- A call is reserved before it is made, at twice the mean cost of the last ones, under one lock for each workspace. Many
  calls at once cannot pass a limit together.
- The first call of a period always goes. Otherwise an estimate above a small budget would lock the workspace out for good.
- Each request to a provider is a call of its own, so the gate asks the next provider and not the router behind it. A model
  that the gateway may fall back to is held against its own limits as well, for nobody knows yet who will answer.
- A call that ran out of time or came back unreadable was perhaps paid for. It counts at its estimate.
- A call that has left is waited for in a task of its own. Who asked may stop waiting, and the provider is paid all the same.
- A refusal warns, too, when no warning was given in that period. An expensive call can be refused long before the limit warns.
- A key that changed after the check stops the call. The limits it was checked against were those of the other payer.
- What is settled is added up per quarter of an hour and model, and a check reads these sums and the open calls, not the ledger.
  With 300,000 calls in the month and three limits, a check took about 60 ms instead of 250.
- A key of a workspace that cannot be opened is an error. Falling back to the shared key would charge somebody else.

**`mod-ai-runs`, `mod-knowledge`**

- Reasons are stored as the texts that reports count. Changing one is a breaking change.
- Suggestions change nothing until a person accepts them.

**`mod-triage`**

- One job reads a burst of messages, that of the last one. A job that finds the conversation being read is put off and does
  not wait on a worker.
- The priority of a person outranks that of a rule, and that the score. A topic stays once it is set.
- The event and the priority are written by the application in the transaction of the reading.

**`mod-ai-reply`**

- The order of the checks is part of the contract: the first that applies is the reason that people read.
- The answer, the draft, the log and the event are one transaction, so sending means to queue. A message has at most one
  answer because the conversation is locked and remembers which message it has answered, not because of a key alone.
- A hand-over of the model counts even when a person was faster. The customer is not told again then.
- What fails after the call is not asked again, for the model was paid for. Only storing the answer is tried again, for
  about a minute. After that it is a failure in the log, and the team knows.
- `Suggest` sends nothing at all, not even that a person will answer.
- Comments under posts and groups are left out. They need checks of their own.

## 51. Operations, tools for agents and safe repeats (2026-12-28)

- An operation is one function with everything that belongs to it: permission, limit, key for repeats, texts, errors. A route
  and a tool are two ways to the same steps, so neither can ask for less than the other.
- All of it is optional and off by default. Without the features and the new methods, the document and the catalogue of an
  `Api` are the same byte for byte, which a test holds.
- A tool sends a request to the handler of its route, behind the same access check. It has a router with this one route,
  because a value of a parameter could otherwise lead to another one. Layers of the application are given to it by name.
- What a tool takes away needs a confirm. A tool that does so at once has to say that it is meant.
- What cannot be undone is shown first. The token of a preview belongs to the caller and to the arguments and counts once.
  A preview counts for no limit. A call that a limit refuses before the work keeps its token. After any
  other error it is spent, a 429 of the work included: that can come from a service that was asked after the change.

**`kit-idempotency`**

- That a change is made is written in the transaction of the change. A mark before it would lose changes, and one after it
  would make them twice.
- Each attempt has an id of its own. One that took too long and lost its key to another can no longer commit.
- When the change is made and its answer is lost, the client hears `idempotency_result_unknown` and not a guess.
- The work runs in a task of its own, so a client that hangs up does not stop it halfway.
- Answers are `json` and not `jsonb`: a repeated request gets the same bytes, in the same order.

**`kit-mcp`**

- No sessions and no streams. Any process can answer any request, and a restart loses nothing.
- A tool that is not there is an error of the protocol. One that the caller may not use answers as a tool, so that the model
  can say which right is missing.
- No clock stops a tool that changes something. The agent would try again what is still being done.

**Names of an existing contract**

- `schema_names` gives types the names that clients already have, instead of new names in Rust. In strict mode a type without
  a name fails the test of the application.
- `direction_split` is a choice of the application because it changes the names in its document.
- `compare_defs` compares what a client sees and not the text, for two generators word the same type differently.

## 52. Exact decimal numbers (2026-12-29)

- `kit-decimal` is a crate of its own and not a part of `kit-money`. An amount there has a currency, which says how many
  decimals it has. A price or a quantity has as many as whoever sells it likes.
- The arithmetic is our own, on an `i128`. The common library rounds without a word when a product or a stored number has
  too many digits. Here that is an error, so an amount is never a little off.
- With 36 digits ten times a number still fits in the `i128`, so a division needs nothing wider.
- A column with fewer decimals rounds what is written to it, and Postgres says nothing. The crate cannot see the column, so
  its documentation says to round before.
- There are no operators `+`, `-` and `*`: they could only panic where the methods give an error.
- No exponents are read, and no JSON numbers. A service that sends either is dealt with where its answers are read.
- Postgres judges the arithmetic in the tests, with thousands of numbers of all sizes.

## 53. A code by e-mail as the first step of staff (2026-12-29)

- It replaces the password only. With TOTP or a passkey after it, a mailbox alone never opens a staff account, as with
  a forgotten password (§25). The host chooses it; the password goes on beside it.
- The code is made when the mail is, as with §25, and the queue holds only the id of the request.
- Every address gets a stored request, also one without an account. So wrong codes are counted and answered in the same
  way for both, and what is wrong with a code is never said.
- A request counts towards the limits of all one-time codes to the address: they protect the mailbox, whatever the code is for.
- A used code still counts wrong guesses until it expires. So the limits do not show when somebody has signed in.
- One code is open for each network that asks, because a code is good for 10 minutes. A single network then never uses up
  the limit on wrong codes for all. Several can, for a day, as they can for customers. Staff then use their password, or a
  network they signed in from before.
- Sign-ins by code and those the host opens share the limit of 30 an hour: each writes to the audit log.
- Whatever ends the sessions of the account ends its open codes too.

## 54. Reading Telegram channels with a user account (2026-12-29)

- `kit-telegram-reader` is not a part of `kit-telegram`. That one speaks the HTTP interface for bots, and a bot reads only
  channels whose owner adds it. This one speaks Telegram's own protocol through the library `grammers`.
- The history of a channel is the truth, and what Telegram pushes only makes it faster. A push that leaves a hole in the
  numbers starts a look at the history, and each channel gets one every minute. The library can keep track of missed updates
  as well, but when too many were missed it goes on without a word about it.
- Message numbers have holes of their own, from deleted posts. So a hole is a `Gap` only when the history does not reach
  back to the last known post, never because a number is missing.
- The position holds a message number and the time of the last edit. A crash can make an edit come twice.
- Edits that were not pushed, such as those made during a pause, are found for the newest 100 messages. Finding all would mean
  reading the whole channel.
- An error that comes for one channel makes only that channel wait. One that comes for the connection makes all wait.
- The library notices neither a dead connection nor one that hangs while it opens. A call without an answer in 30 seconds
  replaces all connections of the account.
- The stored session has the address of the server and the key, and none of the names and hashes that the library collects.
  It is only ever given out sealed.
- Nothing sends, so an application that reads cannot write by accident.
- The connection is plain TCP and does not go through `kit-egress`, whose relays carry HTTP.

## 55. A WebSocket client (2026-12-29)

- `kit-websocket` opens the connection with a request of `kit-egress`, so it has the relays, circuit breakers and connect
  timeouts of every other call. `tokio-tungstenite` speaks the protocol after that.
- A stream has no position to go on from. So each connection after a loss starts with `Resync`, and the application reads the
  present state from elsewhere. Nothing tries to guess what was missed.
- A queue that is full and is not brought down to half in time ends the connection. Dropping single messages would leave the
  application with a wrong picture and no word about it.
- What the application sends belongs to the connection it last heard of, and is dropped with it. An order meant for one
  connection must not reach the next one. What every connection needs goes into its `Opening`.
- The waits start small again only after a connection that lasted a minute. A server that accepts and closes at once would
  otherwise be called every second.
- No compression is offered. It would cost memory for each connection, and a small message could grow without a limit.

## 56. Tokens of AI calls, and backups to other places (2026-12-29)

- The tokens of a call are in the ledger and the report, and in no limit. A limit is about money or calls: a token of one
  model costs many times that of another.
- They are missing where the provider said neither, and not zero. The report adds up what is known.
- `DropboxBackup` never overwrites. A file that is there with other contents is a refusal, because parts of two runs under one
  name would make a file that nobody can open.
- `EncryptedExport` has no table, lock or schedule. The application knows which data is whose, and a second record of it here
  would have to be kept right as well.
- It takes a stream and still writes a temp file: a source that fails half-way must not leave parts behind, and each part names
  the checksum of the whole. On Unix the file loses its name as soon as it is open, so a crash leaves nothing after that.
  Elsewhere a crash leaves an encrypted file.
- `DropboxBackup` asks for its token before every part. A `Backup` lives as long as the server, and a token about four hours.
