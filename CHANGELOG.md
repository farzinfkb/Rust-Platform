# Changelog

All crates share one version and one tag. Before 1.0 a minor bump may break; see
`docs/decisions.md` §4.

## Unreleased

**`mod-knowledge` and `mod-triage`: the times of an entry and of a rule:**

- `FaqItem`, `Playbook` and `PriorityRule` have `created_at` and `updated_at`, also in their JSON. Another place in
  the order does not count as a change.
- Breaking for code that builds one of the three itself, or takes one apart without `..`. No migration.

## v0.11.0 — 2026-12-29

**New crate `kit-decimal`:**

- `Decimal`: exact numbers of up to 36 digits for prices, quantities and rates. Sums and products are exact or
  an error, and what has to round says how. There is no conversion from or to a float.
- Rounding to a number of decimals or to a multiple of a step, such as the tick of a price.
- One form of each value: `1.50` and `1.5` are equal and print as `1.5`. JSON has it as a string.
- With the feature `sqlx` it is a `NUMERIC` column. Without it the crate builds for wasm32.

**New crate `kit-telegram-reader`:**

- Reads Telegram channels with a user account: `ChannelFeed` tells posts in their order, edits, and a `Gap` with its range
  where something is missing. It goes on from a stored `Position`.
- `Reader`: sign-in with code and password, a sealed session, search by public name, the joined channels. Nothing sends.
- `fake::FakeFeed` with the feature `testing`. The contract builds for wasm32.

**New crate `kit-websocket`:**

- `connect` keeps a WebSocket open along the routes of `kit-egress`: it comes back by itself with growing random waits, sends
  signs of life, and gives up a connection that went silent.
- After each interruption `SocketEvent::Resync` comes before the first new message. An application that reads too slowly loses
  the connection and is told, instead of filling the memory.
- An `Endpoint` is asked before each attempt where to connect and what to send first, such as a fresh token.
- `fake::FakeSocket` with the feature `testing`. The contract builds for wasm32.

**New in `kit-egress`:** `EgressRequest::http1_only`, for a request that upgrades its connection.

**`mod-auth`: a staff sign-in with a code by e-mail:**

- `POST /auth/staff/code/request` and `POST /auth/staff/code/verify` take the place of the password. TOTP or a passkey
  finishes the sign-in as always. Off until the host calls `with_staff_email_code`.
- The host handles the event `auth.staff_code_requested` with `send_staff_code`, which hands the code to its
  `StaffCodeMailer`. The code is in the mail only, never in the queue.
- Migration 37 replaces a check on `auth.otp_challenges`, which locks that table for a moment. Update all instances before
  turning it on.
- `confirm_staff_totp` checks a code of the authenticator app before a dangerous action of a signed-in staff member, beside
  `confirm_staff_password`. Each code works once, here or at the sign-in.

**`mod-ai-usage`: tokens in the ledger and the report:**

- A settled call has the tokens of its prompt and its answer, as the provider says; `NULL` where it says neither. The report adds
  them up as `tokens` of a period and of each task, model and key. Calls before the update add nothing.
- Breaking for code that builds `UsageLine` or `PeriodReport` itself: both have the new field `tokens`.
- Migrations 2 to 5 add the columns and replace the index of the report. Only the first locks the ledger, for a moment;
  calls go on during the others.

**`mod-backup`: Dropbox, and exports of other data:**

- `DropboxBackup` is a `DocumentSink` for a folder of a Dropbox account. It overwrites nothing, and tells a token that is not
  valid from an account without space. It asks an `AccessToken` of the application for the token of each part, because
  Dropbox's tokens last a few hours only.
- `EncryptedExport` compresses, encrypts, splits and sends whatever the application gives it to read, with the public key and
  to the storage of the receiver. Nothing leaves before the source is read to its end.
- The file names of a backup have the seconds of its start: `db-<instance>-<YYYYMMDDTHHMMSSZ>…`.

## v0.10.0 — 2026-12-28

**New crate `mod-tenancy`:**

- Workspaces that people belong to, for the tenants of `kit-tenant`. The application names its permissions and roles in a
  `PermissionCatalog`; `owner` and `custom` are built in. A workspace has exactly one owner.
- Nobody gives a permission they do not hold, or changes a member who holds more than they do.
- Invitations by one-time link, sent again or revoked, to join or to take the workspace over. A person with an account and
  one without accept in one transaction with whatever else the application does.
- Hand-over of a workspace, limits on how many somebody makes, suspension, and deletion.
- `ScopeGuard` turns a signed-in person into the `ScopeGrant` of a tenant transaction.
- It has services and no routes, and works for the deletion and export of accounts through `AccountDataPort`. Events for other
  modules are off until `with_events`.
- Its `core` module builds for wasm32.

**New crate `mod-conversations`:**

- Conversations with one person at a time, and comments under posts, on any channel. An application turns what a platform
  tells it into events; each counts once, in whatever order they come.
- What the team writes is stored and then sent by a job, once and in order. When nobody knows whether a message arrived,
  the platform is asked, or drops the second copy, or the message ends as `unconfirmed` for somebody to look at.
- A key of the caller makes repeated requests one message. Failed messages are sent again on request, and sent ones changed
  or taken back within the limits of the platform.
- Reply windows, limits of texts and a provider per channel (`Channel`, `ChannelProvider`).
- Lists in pages by time or priority, with filters and search; assignment, status and priority of a conversation.
- It has methods and no routes, and works for the deletion and export of accounts through `AccountDataPort`.
- Its `core` module builds for wasm32.
- `ports::contacts::ContactsPort` finds or makes the contact of a new sender.

**New crate `mod-contacts`:**

- The people of a workspace, each once, however many channels they use. Fields of the application sit beside the own ones.
- Two contacts are merged with everything that belongs to them, and a merge can be undone for 180 days. What changed since
  then stays as it is. An identity on a channel can be split off again, with its conversations.
- Suggestions for contacts that may be the same person: by number, address, name, a shared contact card, or because somebody
  of the team says so. One that was dismissed comes back only for a stronger reason. Nothing is merged without a person.
- A new sender joins the contact with the same number if the channel vouches for it.
- Tags, notes, search, and a history of every merge and split.
- It has methods and no routes, and works for the deletion and export of accounts through `AccountDataPort`.
- Its `core` module builds for wasm32.
- `ports::contacts` has the contracts: `ContactChannels`, which `mod-conversations` serves, and `FollowsContact` for every
  other module whose rows belong to a contact. `FollowTable` is one for a plain table.

**New crate `mod-events`:**

- Events of a workspace, recorded in the transaction of the change. An event that nobody wants is not kept.
- Consumers get an event in the same transaction. `ports::events` has the contract, `EventConsumer`.
- A feed of public events after a cursor, for programs. It skips none, however long a transaction took.
- `record_change` leaves out what says the same as the last event about its subject.
- The data of an event has at most 256 KiB.
- It has methods and no routes. Its `core` module builds for wasm32.

**New crate `mod-webhooks-out`:**

- Endpoints that a workspace sets up, with the kinds of events they want. It is an `EventConsumer`.
- Requests signed as Standard Webhooks, or with a hex signature over the time and the body under header names of the
  application. After a change of the secret both sign for 24 hours.
- Nine attempts over almost two days. An endpoint that fails several times in a row gets a pause of up to ten minutes. One
  that says it is gone is switched off, and so is one where nothing arrived for three days, once a message has used all its
  attempts or a hundred failed.
- A log of deliveries for 30 days, sending again on request, and a test request: 60 and 10 a minute for a workspace.
- Addresses are checked and called through `kit-egress`, or another `Transport`.
- Secrets are sealed by a `SecretVault`, such as a `kit_crypto::Key`, and `reseal` moves them to another key.
- It has methods and no routes, and works for the deletion and export of accounts through `AccountDataPort`.
- Its `core` module builds for wasm32.

**New crate `kit-realtime`:**

- Live events for the pages of an application, as server-sent events. A message is sent in the transaction of the change and
  reaches the streams of every process.
- The application's `Gate` says who a client is and which rooms they hear. It is asked again while a stream is open, and the
  streams of a user or a session can be ended at once.
- A client that lost events is told so with `resync`.
- Its `core` module builds for wasm32.

**New crate `kit-webhook-in`:**

- Takes in the webhooks of other services: signed by an HMAC of the body, by a signature with a time, as Standard Webhooks,
  or with a secret token.
- An event is stored once, by the id its service gave it, before the service hears 200. A job hands it to the application's
  `Handler` in the transaction that marks it as done.
- An event that fails is tried again, eight attempts in all. An event can wait for something that is not there yet, or for a workspace that
  is suspended. Those that failed are listed, and can be tried again or dismissed.
- Its `core` module builds for wasm32.

**New crates for AI in a workspace:**

- `kit-rules`: rules that people write, as named conditions over facts; the first that matches counts. Words are compared as
  Persian and Arabic writers vary them.
- `kit-ai-agent`: runs a turn of a model with tools of the application, in steps and with a deadline. Another model takes the
  turn only when nothing was changed. The log says what each tool did, also when the run failed.
- `mod-ai-usage`: an `LlmChatPort` in front of another one. It checks the limits of a workspace before each call, writes the
  cost down, uses the own keys of the workspace, and chooses the model by rules.
- `mod-ai-runs`: what AI did, for the team: outcome, model, tokens, cost and actions of each run, and a report over days.
- `mod-knowledge`: common questions, playbooks with keywords, and suggestions for both that a person accepts.
- `mod-triage`: reads a conversation for the team: summary, mood, intent, category, topic and priority. A word of a person
  is never overwritten.
- `mod-ai-reply`: answers customers, or drafts an answer for a person. What can keep the model from answering is checked
  before and after the call; keywords hand over or apply a playbook without a model.
- They have methods and no routes. Their `core` modules, and all of `kit-rules`, build for wasm32.

**New crate `kit-idempotency`:**

- Requests that a client may repeat: each `Idempotency-Key` makes its change once, and a repeated request gets the stored
  answer. A key with another request is refused, and so is a second request while the first one runs.
- `Claim::mark_in` writes in the transaction of the change that it is made.
- Its `core` module builds for wasm32.

**New crate `kit-mcp`:**

- A server for the Model Context Protocol over HTTP, without sessions: tools, prompts and resources, with permissions, limits
  and a record of each call.
- A tool with a `Confirm` shows first what it would do and runs only with the token of that preview.
- `core::untrusted` marks texts from outside. `check_tool_routes` compares the rights of tools with those of the routes.
- Its `core` module builds for wasm32.

**New in `kit-api`, all of it optional:**

- Feature `operations`: `OperationBuilder` declares a route together with its work, its limit, its key for repeats and its
  record. `Api::operations` mounts them.
- Feature `mcp`: an operation is a tool as well (`McpBinding`), and so can be the routes of a table
  (`Api::catalog_tools`). An `ETag` of the answer is given to the agent as the field `etag`.
- Feature `testing`: `probe_router` asks a finished router for every route of the table, `undocumented_errors` finds codes
  without a word in the documentation, and `compare_defs` and `compare_operations` compare with an older contract.
- `Api::schema_names`, `Api::direction_split` and `Api::json_schema_defs` for the names of an existing contract.
- `Api::openapi_external`, the document of an API that programs call with a key.
- `Api::inventory` lists the routes with their access.

**New in `kit-tsgen`:** `generate_from_defs` makes the types of a JSON Schema document. `Error` has the variant `NoDefs`; code
that matches every variant needs another arm.

**New in `kit-http`:** `i18n::with_locale` runs a task of its own in the language of the request.

**New in `kit-crypto`:** `webhook::sign_body` and `webhook::verify_body`, a hex HMAC of the body alone.

**New in `kit-db`:** `listen::Listener`, which hears `NOTIFY` and notices a lost connection.

**New in `kit-egress`:** `GuardRequest::start_of_body`, for whoever needs the status and at most a sample of the body. One
that is too long, slow or broken is cut there instead of an error, two seconds after the headers at the latest.

**Changed in `kit-telegram`:** what a call needs while it waits for the network is on the heap. A handler with many calls needs
less of the stack: in one test it was under 1.4 MB instead of over 2 MB. The types that `call` takes and returns must be
`Sync` and `Send` now, as every one of the crate is.

**Changed in `kit-jobs`:** a job that `Job::coalesce` joins takes the better priority of the two. While it runs, its next run
gets the best priority of those that joined.

**New in `ports` and `mod-auth`:**

- `ports::tenancy`: `WorkspaceReadPort` and `MembershipHooks`.
- `UserDirectoryPort::find_by_email` finds an account by its confirmed address. The default answers with an error.
- `DeletionBlocker::OwnsWorkspace` with the code `deletion_owns_workspace` (409). Code that matches every blocker needs
  another arm.

**New in `mod-auth`:** `MemberAuth`, sign-in with an e-mail address and a password for people without a staff account.

- It has methods and no routes, and opens the same customer sessions as the other ways to sign in.
- An authenticator with ten backup codes, and browsers that are not asked for a code for 30 days.
- A forgotten password by mail: the request is an outbox event, and its handler makes the link and sends the mail.
- `set_password` for the support of an application, `change_password` for the member. Both end the other sessions.
- Accounts of another system bring their scrypt hash (`MemberPassword::from_scrypt_hex`), which the first sign-in replaces,
  and their authenticator (`import_totp`).
- Wrong passwords and codes are limited per client, per address and per account.
- `Pruned` has three more fields. Code that builds the struct itself has to name them.

**New in `ports` and `kit-llm`:** conversations with tools, files and structured answers.

- `ports::llm_chat::LlmChatPort` stands beside `LlmPort`, which stays as it is. A request names its model by a route:
  `<maker>/<model>` at OpenRouter, or `direct/<provider>/<model>` for Anthropic, OpenAI, Google, Mistral, xAI, DeepSeek,
  Groq, Together, Fireworks and Cohere.
- `kit_llm::LlmRouter` implements it. The application finds the key of each call by tenant, provider and task
  (`KeyResolver`). Fallbacks at the gateway travel in one request; asking another provider is off until
  `client_fallbacks(true)`. Then it follows a failure that another provider may not have, an unreadable answer included.
- A structured answer comes from the provider's own way, and from a forced tool call where there is none.
- What a provider wants back, like signed reasoning, is `ContentPart::ProviderState`. Keep it in the history in its place.
- E-mail addresses, phone numbers and links are taken out of a request, unless the router and the call both allow them.
- Costs are whole millionths of a US dollar. Answers come as a whole and not as a stream.
- `LlmRouter::check_key` and `list_models` for settings pages.
- `ports::llm_catalog::ModelCatalogPort` with `OpenRouterCatalog`: what models can do and what they cost.
- `TextOnly` puts a router behind `LlmPort`.
- `kit_llm::core` has the rules about routes and text and builds for wasm32. `kit-llm` has a feature `client`, on by
  default.

**New in `kit-http`:**

- `TrustedProxies` finds the address of the client behind reverse proxies, and `set_client_address` puts it into the
  header that the modules read.
- `reshape_error` gives error answers the body that the clients of an older API expect.
- `register_owned` takes messages whose texts are made at run time.

**New crate `mod-access-keys`:**

- Keys with which programs work in a workspace, for the HTTP API, for tools of language models, or for both. A key does
  what it was made for, as far as its creator may still do that, and ends after a year at the latest.
- `key_layer` guards the routes for programs: limits per key, per workspace and for unknown tokens, headers that tell
  what is left, and errors that say why a key does not work. `refuse_keys` turns keys away from all other routes.
- One line per call in a log of 90 days, without secrets. A handler adds what it did with `CallNote`.
- It works for the deletion and export of accounts and is a source of the audit trail.
- Its `core` module builds for wasm32.

**For it, in other crates:**

- `ports::tenancy::WorkspaceAccessPort`: what members may do at this moment, for modules that act in their name.
  `mod-tenancy` implements it.
- `kit_http::client_network`: the address by which a limit counts a client.

## v0.9.0 — 2026-12-28

**New in `kit-jobs`:**

- `Job::priority`: among the jobs that are due, the lowest number runs first. The default is 100.
- `JobCtx::put_off` has the job run again later without spending an attempt, for a handler that finds something busy or
  was asked to wait. It returns `false` for a job that was handed over.
- `JobCtx::save_state` and `JobCtx::state` keep what the next attempt must know, such as that a message is already sent.
- `Job::dedupe_while_active`: a key that is free again as soon as the job is done or dead.
- `Job::coalesce`: many enqueues under one key become few runs. What comes while the job runs makes it run once more, so
  no change is missed. Use it once all workers are of this version.
- `cancel_waiting` takes back the job that waits under such a key and keeps it in the archive.
- The documentation of `Worker` shows how several workers in one process give a queue or a kind a limit of its own.
- `DueSweep` asks functions of the application for rows that are due, in batches and side by side, on a tick of the
  scheduler. A source that fails or panics does not stop the others, and one that hangs is stopped after a time limit.
- `Scheduler::queue` and `Scheduler::priority` for the ticks of a task. `Scheduler::catch_up` makes up for the last tick
  when no process was there to enqueue it.
- A scheduler no longer skips a tick that becomes due while the one before is still being enqueued.

**New in `kit-db`:** `Batches` repeats a statement in small transactions until nothing is left or its rounds are used up;
`delete_older_than` deletes the old rows of a table that way.

**New in `kit-kv`:** `once_per` runs housekeeping once per interval, however many processes ask for it, and sooner after a
failure.

**New crate `kit-files`:** files that pass through the server instead of an object storage.

- `FileStore` takes and gives files as streams, with a limit on their size and the SHA-256 computed on the way. A file is
  stored whole or not at all, and never overwritten. `DiskStore` keeps them in a directory, `MemoryStore` is for tests.
- `download` decides how a file is sent to a browser: status, headers and the part that a `Range` header asks for.

**New crate `kit-av`:** audio and video that people send, with the programs `ffmpeg` and `ffprobe` of the host.

- `probe` tells what there is to hear and to see, the size of a picture and the length of a recording.
  `convert` makes voice messages, round video messages and speech for a model, without the metadata of the original.
- A file cannot make the programs open another one. Every run has a limit of time, of pixels and, on Linux, of memory, and
  only a few run at once.
- An error tells whether the file is bad (`Unreadable`) or the host lacks something (`Failed`), which a job tries again.
- Its tests need `ffmpeg`.

**New in `mod-media`:** files that the server receives itself, beside the presigned uploads, which are unchanged.

- `Media::with_files` gives the module a store of `kit-files`. `put_file` stores a file from a stream, `file` and `read_file`
  give it back, whole or in part. It is in the same library, with the same deletion and clean-up. Only for private purposes.
- `set_quota` and `usage`: how many bytes an owner may store this way. Of two files at once that do not both fit, one is
  refused. A deleted file counts until it is removed from the store.
- Turn it on once all processes of the app are of this version.
- `delete_unused` deletes only files that no record needs. Modules tell which they hold through the new
  `ports::media::MediaReferencePort`, which `UserDirectoryService` of `mod-auth` has for the pictures of accounts; `claim`
  keeps a file for a record that is being written.
- `MediaLookupPort::attachable` now locks the files it returns until the end of the transaction, so that none is deleted
  before the record is written. It cannot run in a read-only transaction any more.
- `preview_deletion` and `take_preview`: a person sees what would go and confirms it once, within ten minutes.

**Migrations:** `mod-media` has two, `0014_server_files` and `0015_delete_previews`, and `mod-auth` has one,
`0035_users_avatar`. They run by themselves. The first reads the whole table `media.media` and locks it meanwhile; the one
of `mod-auth` builds an index without blocking reads or writes.

`kit-jobs` has two, `MIGRATION_4_SQL` and `MIGRATION_5_SQL`. **A host that registers the files of `kit-jobs` with its own
runner adds them**; `kit_jobs::migrate` runs them. The fourth replaces the index `jobs_due_idx` with `jobs_next_idx`, the
fifth adds `jobs_active_key_uq`, and each locks the job table, also for reading, while it builds its index. Workers of
earlier versions go on beside them, but their claims are slower with many jobs waiting.

## v0.8.0 — 2026-12-28

**New in `kit-egress`:**

- `Guard` asks for a URL that a user or a third party chose: `https` only, a list of hosts or any public one, every address of
  the name public, redirects checked one by one, one limit for the time and one for the body. `Guard::check` tells whether an
  address may be stored. `Egress` is unchanged.

**New in `mod-auth`:**

- `staff_credentials_changed_at` tells when the password, the authenticator or the e-mail of a staff account last changed, for a
  host whose links must not outlive a new password. What makes a link too old for `open_staff_session` is the same as before.

**Better:**

- `mod-wallet`: the export of every wallet bounds the transactions by the range too, and its count does not read them. For one
  day out of a thousand in a ledger of a million movements, the rows take 3.6 ms instead of 15 and the count 1.2 ms instead of 7.4.
- `mod-wallet`: the integrity check has one more code, `entry_time_mismatch`: an entry without the time of its transaction.

**Migrations:** `auth` 34; it takes the time of earlier new passwords from the audit log.

## v0.7.0 — 2026-12-28

**New in `kit-telegram`:**

- Sending: videos, round videos, animations, music, stickers and albums; answers, topics and messages for a connected
  account (`SendContext`); `edit_message_caption`.
- Receiving: `Update` reads edited messages and the updates of connected accounts, `Message` has the usual kinds of media
  (`attachment()`) and the service messages of groups. `ALL_UPDATES` asks for all of it; the router is unchanged.
- `download` fetches a file by its id, within a limit.
- `heal_webhook` sets a webhook again that was lost or that asks for an old list of updates. `Webhook::set_secret` and
  `Webhook::handle_verified` let a running host follow the new secret.
- `BotIdentity` tells whether a group message speaks to the bot and what changed in the group.
- Connected accounts: `get_business_connection`, `delete_business_messages`, `post_story`, `delete_story`.
- `get_me`, `get_chat`, `get_profile_photo`, `get_webhook_info`, `delete_webhook`, admin rights in `ChatMember`, and time limits for
  calls and uploads.

**Changed in `kit-telegram`:**

- A call that could not connect is `TelegramError::NotSent` instead of `Unreachable`; `code()` is the same.
- Deleting a message that is gone is `TelegramError::MessageGone` instead of `BadRequest`.
- `Message::{video, video_note, animation, audio, sticker, contact, location}` have types of their own, boxed; `Present` is gone.
- The router routes an update on the heap, before its handler starts, so that handlers have more of the stack.
- `Message::has_unread_content` is also true for a poll.
- `get_file` answers `TooLarge` for a file Telegram does not give to bots, instead of `BadRequest`.
- A stored `Update` or `Message`: one with such media from an earlier version cannot be read back, and a new one holds the
  phone number or the place that was shared.

## v0.6.0 — 2026-12-27

**New:**

- `mod-wallet`: customer balances in rials and dollars on a double-entry ledger. A movement locks the wallet, is
  idempotent by key and never changes afterwards; staff adjustments, credit lines, reports, CSV exports and an integrity
  check come with it. It implements `WalletPort` and `CreditLinePort`.
- `mod-cms`: articles, pages and FAQ groups with revisions, translations and scheduling, plus authors, banners,
  redirects and sitemap data. Its public answers are cacheable.
- `mod-auth`: `confirm_staff_password` checks the password of a signed-in staff member again, and `lock_open_staff_session`
  locks the account, checks the session and gives the time of a new link. A host uses both before it links a sign-in
  method for `open_staff_session`.
- `kit-api`: `Caller::require` checks a permission that only the request body makes necessary.
- `kit-http`: `cached_json` answers with an `ETag` and honours `If-None-Match`; `created` answers 201 with a `Location`.

**For an app that already runs these two modules:** the public API and the earlier migrations are the same, `cms` 6 is new,
and these answers differ:

- `mod-wallet`: at most three CSV exports of the staff and three of account owners run at a time, the next one is 429. A
  currency the wallet does not know is 422 `currency_unsupported`. Freezing works before the first movement, and an entry carries the time it was booked.
- `mod-cms`: a new slug for an entry that has been public, and a change to an author of live entries, need `cms.publish`.
  A redirect gives way to a page when the page goes public, not when its draft is saved, and one that leads to an entry
  that is not public answers 404. The paths of redirects are stored decoded.
- `mod-cms`: authors, status changes and automatic redirects are in the audit trail, as object kinds `cms_author` and
  `cms_entry` besides the known ones. Revisions say whether they were only `proposed`.
- `mod-cms`: the payload of `cms.published` has `version`, and `previous_slug` when a public entry moved. A scheduled entry
  queues the event again after every change, so a handler asks `Cms::is_public` first.

**Migrations:** `wallet` 1 to 10 and `cms` 1 to 6.

## v0.5.1 — 2026-12-27

**New:**

- `mod-auth`: staff who forgot their password set a new one through a mail. `POST /api/v1/auth/staff/password/forgot`
  (`staffPasswordForgot`) answers 204 for known and unknown addresses alike, and `POST /api/v1/auth/staff/password/reset`
  (`staffPasswordReset`) takes the token of the mail. Off until the host calls `Auth::with_staff_password_reset` with
  its `StaffPasswordMailer` and handles the event `auth.staff_password_reset_requested` with
  `send_staff_password_reset`, passing on both values of its payload. The new password ends every session of the account; the authenticator stays.
- `mod-auth`: the events `auth.staff_password_changed` and `auth.staff_totp_reset`, each with the `user_id`: the
  first after a reset by mail or the CLI, the second after one in the panel or the CLI. They wait in the queue until the host handles them, so register a handler for both.
- `mod-auth`: a host that calls `Auth::with_host_staff_sessions` may open a full staff session after a check of its own, without
  a second factor: `open_staff_session(auth, conn, staff, method, linked_at, headers)` returns the cookies. Off by default. Read its documentation
  first, and turn it on after every instance runs this version. `end_staff_sessions(conn, staff, method)` ends what one method of the host opened,
  except sign-ins from before this version, which carry no method.
- `mod-notify`: `Smtp::send_transactional` sends a mail that the host has rendered, with the same failover, statistics and
  sender names as login codes.

**Changed:**

- `mod-auth`: `locked` in the staff list also shows an account that has reached the limit on sign-ins opened by the host.

**Migrations:** `auth` 32 adds an open password reset to `staff_credentials`; `auth` 33 adds the host's method to `sessions`
and `staff_challenges`, and the time of the last recovery to `staff_credentials`.

## v0.5.0 — 2026-12-27

**New:**

- `mod-auth`: `open_staff_sign_in(auth, conn, staff, method)` opens a staff sign-in after a first factor that the host
  has checked, such as a linked Telegram account. It takes the place of the password only; TOTP or a passkey
  finishes the sign-in. Audited as `staff.first_factor` with the method.
- `mod-auth`: `PATCH /api/v1/admin/staff/{id}` (`adminUpdateStaff`, `staff.manage`) changes the name and the e-mail of
  another staff member. A new e-mail ends the member's sessions, API tokens and open sign-ins, and the old address gets
  a notice through `auth.contact_changed_by_staff`, which so far told of customers only; the hourly limit on changing
  contacts applies. `change_staff_email` does
  the same for a CLI, also for an only owner.
- `kit-telegram`: `BotClient` reads and sets the bot's name, description and short description per language
  (`get_my_name`, `set_my_name` and so on), and sets or removes its picture (`set_my_profile_photo`,
  `remove_my_profile_photo`).
- `kit-telegram`: `MessageEntity::custom_emoji_id`, and `icon` on both kinds of buttons.

**Breaking:**

- `kit-telegram`: `InlineKeyboardButton` and `KeyboardButton` are `#[non_exhaustive]`: a literal becomes a constructor with
  setters, and a pattern that names every field ends in `..`.
- `kit-telegram`: `InlineKeyboardButton::disabled` is an `Option<DisabledButton>`, no longer an `Option<bool>`.

**Fixed:**

- `kit-telegram`: a disabled button reaches Telegram as one. It was sent with its action and shown as an ordinary button.
  `disabled()` now removes the action, and `Keyboard::build` accepts a button without one.

**Changed:**

- `mod-auth`: a new staff account's name may not hold invisible characters or ones that change the direction of the
  text, as in every other name.

**Migrations:** none.

## v0.4.2 — 2026-12-24

**New:**

- `kit-tenant`: tenants in one database. Code that serves a tenant works in a transaction that Postgres limits
  to its rows with row-level security. Its checks, for the tests of an app, find tables that are not classified,
  foreign keys that cross tenants and queries without a condition on the tenant. Needs PostgreSQL 15. Source commit a5af6826.
- `kit-kv`: values with a time to live that may be lost, counters and a distributed lock, on an `UNLOGGED` table
  (schema `kit_kv`) or in memory. Builds for wasm32. Source commit a5af6826.
- `kit-db`: module `reseal` for key rotation. A module describes its tables (`Table`), and `run` opens every sealed
  value with the old key and seals it with the new one, in batches that can be repeated and tried dry. Source
  commit f5c1b5c3. Here a row plan is a list of `Blob`, `Blob::decide` takes a sealer that can fail, reports
  add up with `+=`, and an `update` that does not write exactly one row stops the run.

**Changed:**

- `mod-backup`: a dump leaves out the rows of `UNLOGGED` tables.

**Migrations:** only `kit-kv` 1, in its own schema `kit_kv`. `kit-tenant` has none: `Tenant::install` creates a role and
the schema `kit`.

## v0.4.1 — 2026-12-24

**New:**

- `kit-telegram`: Telegram bots. Bot API client with its limits, webhook intake that handles each update once,
  a router with flows stored in Postgres that takes one person's updates in turn, texts the staff can edit, and
  broadcasts that resume. Schema `tg`. `core` builds for wasm32. The contract, with what differs from the
  crate it comes from (source commit 59ad431b), is `docs/contracts/kit-telegram.md`.
- `kit-jobs`: `hand_over(ctx, job)` replaces the running job `ctx` by one with the same dedupe key, for a handler
  that got somewhere and wants the rest done by a job with all its attempts. `requeue_dead_key(key, attempts)`
  is `requeue_dead` by dedupe key.
- `kit-db`: `describe(error)` is the text of any error for a log, with a database or JSON error below it redacted.

**Changed:**

- `kit-jobs`: the `last_error` of a job is redacted also when another error shows a database error as its own. Of a JSON
  error it holds the kind and the place, not the message.

**Migrations:** only `kit-telegram` 1 to 3, in its own schema `tg`. A host that does not register it has none.

## v0.4.0 — 2026-12-24

**New:**

- `mod-auth`: outbox event `auth.second_factor_locked` (`SECOND_FACTOR_LOCKED`, payload `{user_id}`), once
  each time a staff account reaches its limit of failed second factors. **Register a handler for it**; as
  with every event, a job of a kind nobody handles stays in the queue.
- `kit-http`: module `etag` for optimistic locking (`require_if_match`, `optional_if_match`, `check`,
  `stale`, `with_etag`, `tag`). The required form refuses `*`, the optional one takes it for any version.
  `Query::from_uri(uri, code)` for a module that reports a bad query with a code of its own.
  `ApiError::logged(what, error)` logs a fault and answers 500.
- `kit-api`: extractor `Caller` with the caller's `user()` as a UUID and `has(permission)`.
- `kit-jobs`: `run_next(kind)` makes the first waiting job of a kind due now. `MIGRATION_3_SQL`: **a host that
  registers the migrations with its own runner registers it after the second.**
- `kit-db`: module `like` (`escape`, `contains`, `starts_with`) for search text in `LIKE` and `ILIKE`.

**Changed:**

- The database errors that `mod-auth`, `mod-inbox`, `mod-media`, `mod-notify` and `mod-settings` log, and the
  port errors of `mod-media`, have the target `kit_http`; the message still names the module. Check log filters that go by target.
- Database errors in logs and in `last_error` of a job are redacted: the SQLSTATE, the constraint and the
  table instead of the message of the server (`kit_db::Redacted`, also for hosts). So are the texts of
  `PortError::from(sqlx::Error)`, `create_staff`, the `emergency` functions, `Audit::http_rows` and the import
  of media: do not match on them.
- `kit-db`: the pool asks the server whether a connection still works only when it was idle for over a
  second, not before every use. A single statement then waits for one round trip instead of two. A connection
  that broke within its last second fails the statement it is taken for.
- `mod-auth`: a signed-in request finds its session, or its API token, and the permissions with one statement
  on one connection; it was two of each. The limits on codes, second factors, passkeys and the Google
  callback count per client and, for IPv6, per network, like the other sign-in limits. An erased account
  loses the passkeys it kept from a time as staff. The list of users looks up roles and contacts only for the
  page it shows: a page after 200,000 accounts takes 30 ms instead of 1,160. Schedule `prune` every hour if the app counts more than 500,000 rate-limit keys a day.
- `kit-http`, `kit-metrics`: `JsonBody` copies neither the headers nor the body, `localize` allocates nothing
  and `Metrics::layer` does not copy the route. Bounds in `crates/kit-api/tests/allocations.rs`.
- `kit-jobs`: expired leases are reclaimed in batches of 1,000, and two workers do not wait for each other's.
  The job table is vacuumed after about 1% of dead rows instead of 20%, because the claim passes over them:
  with a million it takes 18 to 140 ms, after a vacuum 0.13. An index nobody read is dropped (migration 3). `migrate`
  applies only what is missing: called at every start, it takes no lock on the table any more.
- `kit-egress`: `Secret` is wiped from memory when dropped. `BodyError::Read` holds no URL.
- `mod-inbox`: reads of a broadcast are counted per connection instead of in one row, so its readers do not wait
  for each other (migration 6). SQL of your own that reads `inbox.broadcasts.read_count` adds the sum of
  `inbox.broadcast_read_counts.reads`. While the previous release still runs, it shows too few reads. Marking
  something read twice writes and announces nothing; the first time takes one statement more. The staff list adds
  up at most 1,024 counters for each broadcast of the page, 73 ms for a page of 100 with all of them in use.
  A signal for everyone makes the open streams count in turn, with at most a quarter of the pool. What a user
  marks as read is announced after the commit: with 32 connections on one disk 11,000 commits a second instead
  of 600. If the process stops right between the two, other tabs show the old count until the next change.
- `mod-notify`: account erasures do not wait while the audience of a campaign is read and stored. Messages that
  a stopped run had handed over are settled when the next run starts, not after an hour. `per_second` counts
  from the start of a message to the start of the next: at 200 ms a message, 10 per second was 3.3 and is 5. A
  `MailSink` that has not answered after 150 seconds is given up: the recipient counts as `failed`, because the
  message may have arrived. Delivery claims past 180 days are deleted for up to five seconds a run, not 1,000 of them. Preferences are
  saved with one statement. `Kavenegar::lookup` answers `Unreachable` for a 429 that is not JSON of the API.
- `mod-media`: renditions are made from the widest down, each from the one before; the job of a large
  image took 32.0 s where it took 64.3, that of a smaller one 29.5 s instead of 36.4. No lock or connection is
  held while files are removed from storage. When a process stops in the middle of a removal, `variants_sweep`
  has the renditions made again an hour later; a file that storage refused to remove goes with the next run for
  the image or with its purge (migrations 12 and 13). Images waiting for the
  encoder of a process follow each other without a pause. Resizing works in 8 bits per channel: an
  image of 5,000 by 8,000 pixels takes 251 MB at the peak instead of 461 (16-bit: 462 instead of 703). An ISO media file is accepted as an image only if it names an
  image brand.
- `mod-backup`: a dump that exceeds its time limit is not repeated (`dump_timeout` is final: the job is dead at
  once), and one that takes more than half of it logs a warning. The next run can start as soon as one
  ends. A part is in memory once while it is sent, not twice. A run that is dropped is recorded as
  `interrupted` at once. An empty `BACKUP_PG_DUMP` or `BACKUP_TMP_DIR` means the default; the latter used to
  mean the working directory.
- `mod-audit`: the CSV export reads each row of a source once; six sources of 1,000 rows take 18 reads, it was
  72. Records that `HttpLog::shutdown` could not write in time count in `HttpLog::failed`. The `status`
  filter takes a class in capitals too (`5XX`).
- `mod-settings`: `GET /settings/public` reads every `If-None-Match` line, and a weak tag matches on either
  side. On read routes a `UserDirectoryPort` is called outside a transaction.
- `kit-tsgen`: a `$ref` is percent-decoded before it is split (RFC 6901): `%2F` separates, and a slash in the
  name of a component is written `~1`.
- `kit-llm`: the prompt and the answer are moved, not copied.
- Cryptography libraries: `argon2` 0.6, `sha2` 0.11, `sha1` 0.11, `hmac` 0.13, `hkdf` 0.13,
  `chacha20poly1305` 0.11, `getrandom` 0.4. Stored password hashes, sealed values and signatures stay
  valid, and new ones have the same form.
- `kit-db`: `TestDb` waits only briefly for its database to go when it is dropped; `cleanup` waits until it is
  gone. The end of a test no longer stalls for a minute while a task of the test signs in to the server.

**Migrations:** none reads or rewrites a large table under a lock.

| Migration | Lock |
|---|---|
| `kit-jobs` 3 | the job table for a moment, twice |
| `mod-inbox` 6 | writes to `inbox.broadcasts` for a moment |
| `mod-media` 12 | `media.media` for a moment (two columns without a default) |
| `mod-media` 13 | stops no reads or writes (`CREATE INDEX CONCURRENTLY`), but waits for the transactions that are open |

There is no way back: once they have run, a process of v0.3.0 does not start any more. Those already running go on.

## v0.3.0 — 2026-12-23

Security and reliability release.

**Before upgrading (hosts of `mod-auth`):**

- **Telegram webhook:** call `setWebhook` again with `allowed_updates: ["message", "callback_query"]`.
  Sign-in now needs a press of a button in the bot. Without `callback_query` the presses never
  arrive: every Telegram sign-in stays `pending` and expires after five minutes, and nobody gets in.
- **Telegram sign-in page:** show the new `match_code` (two digits) of `POST /auth/telegram/start` next
  to the link. The bot offers three numbers and asks which one the page shows; a wrong one ends the
  sign-in. **A page that does not show the number makes people guess.**
- **Daily job:** schedule `mod_auth::prune` once a day. It deletes dead codes, sign-ins, sessions and
  counters. Do not schedule it if a window of your own `rate_limit_hit` is longer than 7 days.
- **Contact notices:** `auth.contact_changed` now carries a `notice_id`. Mail the notice to the address
  `ContactNoticePort::pending` gives, then call `complete`; the text must not say that staff made the
  change. `kind` can also be `google` (a Google account was linked; the e-mail on file is told).
  Until the host does this, the old contact is not told.
- **No way back for staff sign-in:** a TOTP secret is sealed in a new form at its next use, which older
  versions cannot read. New staff accounts have the new form from the start. Nobody has to enrol again.
- **No way back after the first migration:** an older build does not start on a database that has
  migrations it does not know, not even an old instance that restarts during a rolling deploy. Take a
  backup before the upgrade; going back means restoring it.
- **Account deletion (hosts of `mod-notify`):** register the new `mod_notify::AccountDataService` with
  `Auth::with_account_data`. Without it a deleted account keeps its notification choices, its marketing
  consent and its id in campaigns. Run `anonymise` for the accounts deleted before. The export gains the
  sections `notification_preferences` and `campaigns`; remove your own sections of these names, if any.
- There is no new environment variable and no new `AuthConfig` field. New optional
  `Auth::with_session_limits(SessionLimits)`: 90 days for customers and 7 for staff by default.

**What users and the panel see (`mod-auth`):**

- Telegram: `status` stays `pending` until the right number is pressed. It answers 410
  `telegram_login_expired` after a wrong number, after «It was not me», and for a confirmed sign-in
  nobody collected in time.
- Staff: 20 failed second factors in 24 hours answer 429 `rate_limited` with `Retry-After`; wrong
  passwords no longer lock the account (10 per e-mail and network and 100 per e-mail in 15 minutes).
- One-time codes: an earlier code stays valid until it expires; a sign-in uses them all up. The wait
  between two requests, the hourly limit and the wrong guesses count per phone or e-mail **and
  network** (IPv4 `/24`, IPv6 `/48`); over all networks three times `per_identifier_per_hour` requests
  are allowed, so up to 18 messages an hour (was 6) can reach one phone with the default policy.
  10 wrong codes in 24 hours from one network, or 100 comparisons with an open code from all networks
  (a guess at three open codes counts three times), answer 429, the right code included. One IPv6
  `/48` gets 20 times `per_ip_per_hour`. A network that a stored session of the account was last used
  from has its own counts and is not held up by the limits over all networks.
- Staff sign-in: as many passwords are checked at once as there are processor cores; who waits longer
  than five seconds gets 429.
- `GET /auth/telegram/status` answers 410 for up to an hour after a sign-in expired (it was 404 when the
  browser had dropped the cookie).
- Google: a customer at KYC level 2 can no longer link an account: the page gets
  `google_error=kyc_locked` (or `kyc_unavailable`).
- Changing a phone or e-mail ends the user's other sessions. A staff account gets 403
  `customer_session_required` whatever its session, and a session revoked meanwhile 401.
- Sessions older than the limit above end with the upgrade.
- Panel: `locked` of a staff account now says that a limit over all networks refuses its sign-in (20
  failed second factors, or 100 wrong passwords); it only showed a timed lock that is no longer set.
  "Enable" lifts these limits, for an active account too (audited as `staff.unlock`).
- Admin writes look at the caller again once they hold their locks: somebody disabled, demoted or signed
  out while their request was under way gets 401 or 403, and nothing is changed. Taking permissions out of
  a role needs every permission of its members (403 `escalation_denied`). Session lists and counts
  leave out sessions that have passed their longest life.
- **Creating an API token needs a fresh authenticator code** (`code` in `POST /me/api-tokens`; 422
  `totp_invalid`, 429 `rate_limited`). The panel has to ask for the code.
- A first Google sign-in adds the e-mail to the new account only when Google hosts the address (Gmail, or
  the `hd` claim).
- API tokens cannot carry `staff.manage`,
  `roles.manage` or `users.contact.manage` (422 on creation, 403 with an older token).
- Search finds the start of words of a name or e-mail and the first or last digits of a phone (from
  three digits on, the country code not counted), not the middle of a word.
- A malformed query on `/auth/telegram/status` and `/auth/google/callback` answers 422
  `validation_failed` (was a plain-text 400).
- A Google sign-in that is open during the upgrade fails once: its secret is sealed in a new form.
- Codes for a contact change or a deletion requested before the upgrade must be requested again, and
  rate-limit counters start over once.

**Locks taken by the migrations.** No table is rewritten. `mod-inbox` 5 and `mod-media` 10
update existing rows of `broadcasts` and `media`. "Fully" means
that reads wait too. Nothing here was timed on production data.

| Migration | Blocks |
|---|---|
| `mod-auth` 16 | `telegram_logins` fully until its commit (two index builds; never pruned before, so perhaps seconds); writes to `staff_challenges`, `webauthn_challenges` and `admin_audit` briefly; `contact_notices` and `otp_challenges` fully, for an instant |
| `mod-auth` 15, 17 to 31, `mod-audit` 3 to 5, `mod-notify` 5 | nothing: built `CONCURRENTLY`; they wait for older open transactions |
| `mod-inbox` 5 | `broadcasts` fully (it counts `broadcast_reads`, then builds the indexes of `notifications`); writes to `notifications`, and its reads for an instant at the end; writes to `broadcast_reads`, `broadcast_audit` and `targeted_sends`. A "mark as read" at the same moment can fail, or make the migration fail: then start again |
| `mod-media` 10 | `media` fully until its commit (two index builds and an update; one more build blocks writes only) |
| `mod-media` 11 | `media` fully, for an instant (one column) |
| `mod-notify` 4 | `campaign_recipients` and `campaigns` fully until its commit; writes to `notification_preferences` and the two audit tables |
| `mod-settings` 3, `mod-audit` 2, `kit-jobs` 2 | writes to `audit`, `http_log` and `jobs` while an index or trigger is made |

**What consumers may notice:**

- The OpenAPI output changes: routes with `Access::Authenticated` no longer list `bearer` (the
  access layer always answered 403 `session_required` there), and `ErrorCode` gains
  `session_required`, `payload_too_large`, `ambiguous_credentials`, `method_not_allowed` and
  `account_deleted`. Regenerate `openapi.json` and `schema.ts`. Tagged unions become more precise in
  `schema.ts`, so the front end may show new type errors.
- Field errors with a common code (`field_required`, `field_invalid`, `field_too_long`) are translated
  even when no module registered it. A test that expects the bare code in `error.fields` must change.
- `mod-settings`: with a stored document that no longer fits its type the staff view answers with
  defaults for that group and names it in the new `broken_groups` (was 500). **Show that field in the
  panel**, or the defaults look like the real values. `SettingsCatalog::normalize` must fail wherever
  `typed` fails. Editing a saved filter of a list that no longer exists answers 404 (was 500).
- `kit-metrics`: requests the client gave up count with `status="cancelled"`, panics as 5xx.
- `Api::validate` reports paths that axum would refuse at startup; `LLM_BASE_URL` with a `#` is refused.
- The log line `audit exported` is now `audit export ended`, with an `outcome`.
- `kit-api`: new `Access::AnyOf` for routes that accept one of several permissions, documented as
  `x-permissions-any`. `GET /admin/roles`, `/admin/roles/{id}`, `/admin/permissions` and
  `/admin/audit/auth` use it.
- `kit-api`: types that only occur in answers now list as required every field the server always sends; a
  nullable field was documented as one that may be missing. In `schema.ts` such fields lose their `?`:
  code that reads them still compiles, **test data and mocks that leave them out do not**. Types that a
  request also uses stay as they were.
- `kit-api`: `Api::validate_components` refuses a type named `Error` or `ErrorCode`, whose component the
  error envelope replaced in silence. New `Api::validate_examples` for a test that every example fits
  its schema. New `Route::html_page`, for routes that answer with a page.
- `kit-http`: `ErrorCode::is_feature_off` is false for `kyc_unavailable`, a failed lookup that log filters
  took for a switched-off feature.
- `kit-api`: new `Route::no_csrf` (public field `csrf`): the OpenAPI output of the Telegram webhook and
  the unsubscribe route no longer lists the CSRF header. Routes with a query document 422.
- `kit-llm`: the default `anthropic` model is `claude-sonnet-5-6`. The temperature is no longer sent to
  that provider: its current models refuse it, so every such call failed. New optional `LLM_EFFORT`
  (`low` to `max`; field `LlmConfig::effort`). Thinking counts towards `max_tokens`: **check low
  limits**, the answer may come back empty. New optional `LLM_TOKEN_FIELD=max_completion_tokens` (field
  `LlmConfig::token_field`) for `openai_compatible` servers that refuse `max_tokens`. An answer in parts is
  joined; one of another shape is `BadResponse` instead of an empty text. With `max_completion_tokens` no
  temperature is sent, which those models refuse. The last message must be from the user, as the first
  one (`InvalidRequest`): current models refuse to continue an answer.
- `kit-tsgen`: a `$ref` into the inside of a schema is an error (`Error::InnerRef`); it generated types
  that did not compile. A map with integer keys (`patternProperties`) has its value type; it was `unknown`.
  One to anything but an existing component is an error too (`Error::UnknownRef`),
  also under a property named like a keyword (`default`, `example`).
- `mod_notify::iran_mobile_local` refuses a number with letters or other characters in it instead of
  dropping them.
- `JsonBody` answers 413 `payload_too_large` for a body over the limit (was 422). For a body it cannot read,
  the `body` field holds a translated message instead of a fixed English one.
- `audit::run_all` and `SqlSource::run` return at most 1,000 rows a call, whatever the limit asked for.
- New migrations: `mod-auth` 15 to 31 (sign-in columns, search functions, indexes, append-only
  trigger), `mod-audit` 2 to 5 (trigger, indexes), `mod-media` 10 and 11 (columns, indexes), `mod-inbox` 5 (`read_count`, indexes, append-only
  trigger), `mod-notify` 4 and 5 (campaign delivery columns, indexes), `mod-settings` 3 (index, append-only
  trigger).
- `kit-jobs` has a second migration, `MIGRATION_2_SQL` (two indexes). A host that registers
  `MIGRATION_SQL` with its own runner registers this one after it; `kit_jobs::migrate` runs both.
- Documented enum values turn some OpenAPI enums into `oneOf` of constants; the TypeScript types stay
  the same. Invalid `query` and `ordering` parameters answer `field_invalid` in `mod-notify` and
  `mod-settings`. The audit export can answer 429.
- New enum variants for code that matches on every one: `VariantsOutcome::Deferred`, `TranscodeError::Encode`, `BackupError::Running`,
  `kit_db::Error::InvalidIndex`. `mod_backup::DbTarget` has more fields and is `#[non_exhaustive]`:
  build it with `DbTarget::from_url`.
- With backups on, startup refuses a `DATABASE_URL` whose query parameters the dump cannot honour
  (`channel_binding`, `connect_timeout` and others sqlx ignores), an unknown `sslmode` and certificates
  given as PEM text, in the URL or in `PGSSLROOTCERT`, `PGSSLCERT` and `PGSSLKEY`. The error names the parameter, or its position when the name is unknown, and
  never shows the URL. `sslmode=verify-ca` and `verify-full` need `sslrootcert` (or libpq's default file)
  there: the app trusts public roots without it, `pg_dump` does not. **Check the URL before upgrading.** A backup run can end with the new
  `error_code` `interrupted`.
- New public fields for code that builds the structs by hand: `MediaConfig::conditional_put`,
  `mod_notify::RunConfig::retry_delay`.
- Port defaults that hid a missing implementation now fail: `InvoicePort::record_wallet_part` and
  `UserDirectoryPort::has_staff_role` return an error, and `lock_status` reads the status from
  `summaries`. Test doubles may need them.
- `Money::parse` refuses surrounding whitespace, as the JSON Schema does.
- `kit-egress`: a breaker cooldown above one day is refused (`ConfigError::CooldownTooLong`), and the
  scope of a `RouteHealth` can be `relay@host`: a destination that fails behind a working relay no longer
  disables the relay.
- An audit export cut at its row limit ends with a warning row. Audit summaries leave out texts with
  seven or more digits and long numbers whose key names no quantity.
- OpenAPI: signed-in-only routes document 403 (`session_required`, for API tokens), more routes document 413 and 422, `{*rest}` is written `{rest}`, tuples have their real type.
- Path ids that are not UUIDs answer 404 `not_found` in the error envelope in every module.
- `GoogleConfig::validate` checks the provider endpoints as well.
- Startup now refuses an empty Telegram webhook secret (`mod-auth`), a malformed
  `BACKUP_TELEGRAM_BOT_TOKEN` (`mod-backup`) and a module schema named `public` or
  `information_schema` (`kit-db`). `check_purposes` also refuses XML and script types.
- `Debug` of types that hold credentials or contact data no longer prints them.

- `mod-inbox`: creating or editing a broadcast refuses unknown fields (they were ignored), for example
  `starts_at` in a `PATCH`. An edit that changes nothing leaves no audit row; the audit row names only the
  fields that changed.
- `mod-media`: `GET /media/{id}` of a public file shows `filename` and `owner_id` to its owner and to
  `media.manage` only; others get an empty name and the nil UUID.
- `mod-auth`: `adminBlockUser` and `adminDisableStaff` are marked dangerous: an MCP agent must pass
  `confirm: true`. New `Auth::without_telegram_sign_in` keeps a bot for the support channel only.
- `mod-notify`: sending a campaign takes only an `Idempotency-Key` of visible ASCII characters, like every
  other route, and the OpenAPI document marks it as required.
- `mod-media`: images with a wrong extension get renditions. Those already marked `failed` need
  `POST /admin/media/{id}/variants`.

**Security:**

- Security fixes in most crates. Upgrading is recommended.

**New settings and APIs that came with them:**

- **Hosts with the inbox:** register the new `mod_inbox::AccountDataService` with `Auth::with_account_data`, and
  run `anonymise` once for the accounts deleted before.
- **A database on another machine:** use `sslmode=verify-full`. A server that offers TLS is now spoken to
  encrypted by default, without a check of its certificate.
- The panel's audit log is append-only and holds the reasons staff type for good: tell staff not to write
  personal data there. The change history of `mod-settings` and the broadcast history are append-only too.
- `mod-auth`: `with_account_data` on a cloned state panics at startup. `Auth::new` refuses codes of fewer than
  four digits and `session_days` below 1.
- `mod-auth`: `csrf_layer` lets `/api/v1/public/unsubscribe/` through, where the signed token is the permission.
- `kit-egress`: use the new `EgressRequest::public_only` for URLs that users or third parties choose.
  Breakers count per host and port; `RouteHealth::scope` has the port unless it is 443.
- `ports`: new `InvoicePort::settle_exact`, with the payer and the amount to compare. `settle` stays; the
  default of the new method is an error.
- `mod-media`: optional one-time upload URLs (`MEDIA_S3_CONDITIONAL_PUT=1`, off by default); the store and its
  CORS rule must allow `If-None-Match`. New `ObjectStore::first_bytes` (default: no check).
- `mod-backup`: `pg_dump` gets only the `PG*` variables that sqlx reads too. `PGSERVICE`, `PGCONNECT_TIMEOUT`,
  `PGSSLCRL` and `PGCLUSTER` no longer reach it.
- `kit-http`: a NUL character in a path is 404, in a query or a JSON text 422 `field_invalid`. New
  `From<BytesRejection> for ApiError`. `localize` adds `Vary: accept-language`.

**Reliability and other fixes:**

- Account export: `mod-media` adds a section `uploads` (without identity documents) and `mod-inbox` a
  section `notifications`, once their `AccountDataService` is registered. **Remove your own sections of
  these names**, if any.
- `mod-inbox`: broadcasts of an audience the catalog no longer lists are left out of the staff list (one
  of them made the whole page fail); editing one needs a new `audience`. `starts_at` and `ends_at`
  outside the years 1 to 9999 answer 422.
- `kit-jobs`: `Scheduler::cron` and `every` refuse a schedule that never fires (30 February) instead of
  dropping it in silence.
- `kit-db`: `schema_snapshot` also covers materialized views as such, stored and virtual columns, disabled triggers, identity columns, aggregates, window
  functions and the names of constraints, so a stored snapshot or an expected line of `baseline_diff` may
  differ. New `testing::SilentProxy` for tests of connections that die without a word.
  New `TestDb::wait_for_locks`, which tells a test of a race when the others have arrived.
- New `kit_http::client_ip` (the proxy's address header, or one shared `"unknown"`) and
  `kit_db::is_unique_violation`, which modules kept copies of.
- `ports`: new `vouchers::VoucherGuessPort`, the lock-out for guessing voucher codes, so that checkout
  and FX need not depend on the vouchers module.
- `mod-media`: renditions are converted to sRGB when the original carries another RGB profile; they
  looked pale before. An animated WebP or PNG gets no renditions, which showed only its first frame.
  Images made before keep theirs until `POST /admin/media/{id}/variants` is called for them.
- `mod-audit`: the HTTP log keeps its records and tries again while the server is read-only (a standby not
  promoted yet) or the TLS handshake fails; it dropped them.
- `mod-media`: an image that waits for the encoder has one job, which looks again after 20 seconds to 5
  minutes; the sweep added more every hour. An image of a purpose this version does not know is left to the
  version that does. A `complete` that fails no longer deletes a file that a `complete` at the same time
  accepted. A deleted account's unfinished uploads are removed whatever their purpose, with their names.
- `kit-jobs`: the scheduler plans its ticks again when the clock is set back; they stopped for as long as
  the step.
- `mod-notify`: a numbered list with blank lines between the items keeps its numbers. A full mailbox
  (`4.2.x`) no longer counts against the mail server. Sending a campaign with a body over the limit answers
  413 in the usual shape.
- `mod-notify`: repeating a scheduled send after its time answers the campaign instead of 422. A line of
  spaces in a campaign text is a blank line. An account erased while its batch is being sent no longer
  holds up the other recipients. Telegram messages are cut at 4,096 UTF-16 units, so a long one full of
  emoji is not refused.
- `mod-media`: `complete` on a finished file also lists its renditions. `MEDIA_PUBLIC_BASE_URL` with a query
  or a fragment is refused at start; it made broken URLs.
- `mod-audit`: the actor list says with `truncated` that there are more than 500. The route filter of the
  HTTP log takes every route the log holds (`{*rest}`, up to 200 characters).
- `kit-http`: `ErrorCode::is_feature_off` no longer covers `mail_unavailable` and `audience_unavailable`,
  which say that something failed.
- `mod-auth`: a phone is also found by last digits that begin with a zero. The numbers of ended sessions leave
  out those that signed nobody in any more.
- `mod-inbox`: a broadcast that ends in the microsecond it starts in is 422, no longer a 500.
- `mod-notify`: when the fallback cannot check an address (450), the caller sees that, not the error of the
  primary, so a campaign goes on.
- `kit-api`: `validate_examples` also looks into maps and tuples. `kit-tsgen`: a path given by a reference
  to `pathItems` is an error; it had no operations. `ports`: `SqlSource::literal_kinds` gives only the
  values a `CASE` results in.
- `mod-media`: a blank `MEDIA_*` variable counts as not set. With all of them blank, media is off.
- `mod-notify`: invented addresses that a server refuses (501, 5.1.x, 4.1.x) no longer open the breaker of
  the primary mail server or stop a campaign run.
- `kit-http`: `ErrorCode::is_feature_off` no longer covers `deletion_unavailable` either, a failed erasure.
- `kit-egress`: looking whether a relay is down no longer adds up to a second to a request whose time is up.
- `mod-media`: renditions of a file deleted while they were made are removed even when the storage fails at
  that moment.
- `kit-api`: the optional fields of a query type stay optional in its component. `kit-tsgen`: the query alias
  of an operation that overrides a parameter of its path is no longer wrong about `undefined`.
- `mod-auth`: `prune` keeps the latest staff session beside the latest customer session, so the staff list
  still knows the last sign-in of somebody who also uses the shop.
- `ports`: `ExpiryReminder::days_between` rounds up fractions of a second too.
- `kit-jobs`: new `Scheduler::max_attempts` for the task added last. `mod-backup`: new `BACKUP_ATTEMPTS`; **give
  the daily job that many** (`.cron(BACKUP_JOB, &hour)?.max_attempts(BACKUP_ATTEMPTS)`), otherwise three minutes
  without Telegram cost the day's backup.
- `mod-auth`: the session cookie lasts as long as the session can (`SessionLimits`, 90 or 7 days by default), not
  `session_days` from the sign-in: somebody who used the site every day was signed out after that time. An
  unused session still ends after `session_days`, on the server. Names of invisible characters only, and
  the marks that change the direction of the text, are refused. A first Google sign-in on two devices at the
  same moment works on both, and one beside a link of the same Google account adds no second e-mail. The OpenAPI document names the 404 of `revokeMySession` and `deleteMySession`, and
  the 401 and 404 of `telegramWebhook`.
- `kit-jobs`: after a slow claim the lease is renewed in time; a healthy job was stopped. `mod-inbox`: a stream that
  waits for the database ends at a shutdown too.
- `scripts/dev-db` refuses a `PGHOST` that is not this machine. The template's `/readyz` answers within two
  seconds when the database does not.
- `mod-notify` campaigns: an error, a deploy or a crash in the middle of a batch no longer loses the
  rest of the batch; only the one message under way is given up, and not even that one when the host
  calls the new `run_campaigns_until(&ctx.shutdown)` (**recommended**; `run_campaigns` still works, but a
  deploy then pauses sending for up to three minutes). A refused login, a TLS error or a provider that
  refuses the sender no longer marks the whole audience as failed: refused addresses are believed only
  when the provider accepted other mail in the same run and fewer than five were refused after it;
  otherwise they are tried again, `max_attempts` times in all. Trouble that hits everyone costs no attempt;
  after three days of it without one accepted message the campaign is given up (time in which the job did
  not run does not count). A message that ends without an answer is never repeated, so nobody gets a
  campaign twice; the campaign then pauses, longer each time in a row and an hour at most, so that a
  provider that never answers does not cost one recipient per run. A greylisted address waits
  (`RunConfig::retry_delay`, 10 minutes) and no longer holds up the others; one campaign that cannot
  start no longer holds back later ones.
- `mod-notify`: every mail carries a `Message-ID` on the domain of its sender, the same one when it moves to
  the second server.
- `mod-notify`: one run sends at a time, on all servers together, so `per_second` is the rate the
  provider sees. While a process of the old version is still running it can be twice that.
- `mod-notify`: every step of an SMTP exchange has a time limit; a silent server could hold a login code
  for minutes. A campaign mail that fails before its text goes out moves to the second server too.
- `mod-notify`: `decide` and `is_enabled` return an error for a category the catalog does not have (it
  read as "not wanted"), and a phone number with a country code other than 98 is refused instead of
  being cut to an Iranian one.
- `mod-notify`: a 550 to 553 whose enhanced code is about the sender (policy, quota) is reported as
  `Provider(554)`, so login codes fail over to the second transport and callers do not give up on
  the address. New `NotifyError::Uncertain`, from marketing mails only. A gateway error page of the
  SMS provider can be retried.
- `mod-notify`: failed test mails count towards the hourly limit, and parallel requests cannot pass
  it.
- `mod-inbox`: a listener connection that died without a word (failover, a firewall) is noticed after about
  a minute; the badge stood still until a restart. After any reconnect every open stream counts again, so
  nothing that happened meanwhile is missed. **The listener opens a connection of its own** and no longer
  takes one from the pool: count one more per process towards `max_connections`.
- `mod-media`: a job that finds the encoder busy is queued again for later instead of holding a place of
  the worker.
- `kit-egress`: with a total timeout not longer than the connect timeout a dead route counted as a slow
  server and its breaker never opened.
- `mod-inbox`: two `insert_plans` calls with the same keys no longer deadlock.
- `kit-jobs`: the grace period of a worker covers all of its shutdown; a database that did not answer could hold it
  up. A job stops when its lease ends, counted from before the claim: after a slow claim two workers
  could run it.
- `kit-metrics`: a collector that hangs no longer takes the HTTP metrics with it. After two seconds the
  scrape goes on without it; the new gauge `app_metrics_collector_up` is then 0.
- `mod-auth`: the user list filtered by status or by staff, and the member lists of roles, use indexes;
  `prune` skips sessions that are in use at that moment instead of waiting for them.
- `kit-jobs`: the scheduler looks at the clock at least every 30 seconds, so a clock step or a paused
  machine no longer delays a tick for long. Two `enqueue_many` calls with the same keys no longer
  deadlock. `archive_done` no longer reads the whole table per batch with a generic plan.
- `kit-db`: Jalali dates at both ends of the supported years convert correctly.
- `mod-inbox`: a stream counts again soon after a failed count; open streams now follow the schedule of
  a broadcast; notifications of a kind this
  build does not list in `InboxCatalog::kinds` are neither shown nor counted.
- `mod-settings`: a stored document that no longer fits its type can be replaced; a NUL character
  answers 422, not 500; a save no longer answers 500 after it succeeded; public settings are cached
  for one minute at most, as documented (they could be six minutes old).
- `kit-db`: a restart no longer waits for a running `pg_dump` (the version table was locked at every
  start); a concurrent index build that left an invalid index is an error and not recorded as done;
  report dates outside the years 1 to 9999 are refused instead of failing in the database.
- `kit-jobs`: a scheduled tick that could not be enqueued is tried again until the next one is due; a
  NUL character in an error text no longer loses the retry delay. New `requeue_dead` and `discard_dead`
  for dead jobs, which hold their dedupe key until then, and `enqueue_many`.
- `mod-backup`: a run that loses its lock, or whose lock connection goes silent, stops within seconds
  (`db_failed`) instead of going on beside the next one. A `pg_dump` that closes its output but does not
  end is stopped at the time limit too.
- `mod-auth`: proving a contact the account already has, but never proved (an import), verifies it.
- `mod-notify`: links in campaigns may contain paired brackets, as in `/wiki/Rust_(language)`; the body is
  rendered once per batch, in linear time.
- `mod-backup`: a cancelled run stops `pg_dump`; a run that was cut off is marked as failed and its
  temporary file deleted; the dump reads every connection setting of `DATABASE_URL` the way the app
  does. The restore procedure is in `crates/mod-backup/README.md`.
- `kit-db`: processes that start at the same time no longer break a `CREATE INDEX CONCURRENTLY`
  migration (a deadlock with the waiting process left an invalid index). A process of an older version
  still waits the old way: **start one process first when upgrading to this version.**
- `mod-backup`: only one run goes at a time, on all servers together. A scheduled job that finds another
  run going fails with `backup_running` and is retried for about a minute, then ends as `dead`; it is not
  counted as a backup. New `Backup::run_now` for a run started by hand: it answers
  `BackupError::Running` at once. A server that died holding the lock blocks others for about 35 seconds.
- `mod-media`: `complete` no longer holds a database connection while storage answers, so slow storage
  cannot stop the whole app; real `.ico` files are accepted; images whose job is stuck no longer keep
  newer ones from getting renditions and get a new job an hour later; an aborted job keeps its encode slot until the encode ends; runs
  with different widths (a rolling deploy) no longer list removed files; a failed encoder marks the image as failed instead of leaving a
  format out. A failed import no longer leaves its object behind. Erasing an account blanks
  the names of its deleted files.
- `mod-auth`: a permission the app no longer declares stays in stored roles without effect; it made
  those roles and their members untouchable (`escalation_denied`), for an owner too. NUL characters in
  panel input answer 422, not 500. A role given away while it is deleted answers 409 `role_in_use`.
  Two passkey sign-ins of one account no longer cancel each other.
- `mod-auth`: authenticator codes typed with Persian or Arabic digits are accepted.
- `kit-db`: a timeout below one millisecond was rounded to 0, which means no limit.
- `mod-notify`: a campaign could retry forever with an unreachable provider. Starting a campaign and `mod-settings` saves took a second pool connection inside
  a transaction and could deadlock a busy pool. A test mail no longer holds a connection.
- `mod-notify`: campaign mails carry the sender name of their own locale
  (`MailSink::send_mail_in`, `send_marketing_in`; the defaults ignore the locale).
- `mod-auth`: a failed fetch of the Google keys is tried again after 3 seconds, and sign-ins that arrive
  during the first fetch wait for it instead of failing.
- `kit-jobs`: a handler whose lease was taken over, or cannot be renewed in time, is stopped; a shutdown no
  longer waits for a database that does not answer the scheduler; reclaimed jobs are logged; two scheduled tasks of one kind both
  run; expired leases are reclaimed at full capacity too; `archive_done` works in batches;
  `last_error` is cut at 4,000 characters; very short leases and huge intervals no longer panic.
- `kit-db`: a cancelled migration no longer returns its connection to the pool with the lock held.
- `kit-http`: a CSV download nobody reads for 60 seconds is dropped. New `Query` and `Path` extractors
  that answer with the error envelope.
- `kit-api`, `mod-audit`: a cursor or a date outside the years 1 to 9999 is refused instead of failing in
  the database. `mod-audit` tries a failed log write again up to four times.
- `kit-llm`: a refusal in the answer is reported as a refusal.
- `kit-metrics`: the in-flight gauge survives cancelled requests; NaN and negative samples count as 0.
- `kit-http`: a CSV export whose producer stops early fails instead of looking complete;
  `Accept-Language` honours `q=0`.
- `kit-money`: `i64::MIN` parses; new `checked_neg`; `-` panics on overflow in release builds too.
- `mod-audit`: one refused record no longer loses its batch. `mod-settings`: concurrent partial
  edits of a saved filter no longer undo each other.
- `mod-backup`: a read error, a refusal inside a 200 answer or an answer that is not Telegram's no longer
  counts as success, nor does a dump that is not one.

**Performance:**

- `kit-jobs`: claiming reads the due jobs in order from a new index instead of sorting the backlog (962
  buffers before, about 20 after, with 50,000 jobs waiting).
- `ports`: the actor list of an audit source steps from one actor to the next instead of reading every
  row. **Every table behind a `SqlSource` needs an index that starts with its actor column**, best
  `(actor, at DESC, id DESC)`, which also serves the rows of one actor; without it each step scans the
  table. Rows without an actor are skipped, so a plain index and one with `WHERE actor IS NOT NULL` both work.
- `mod-inbox`: the staff list reads a stored `read_count` (it does not fall when a reader's account is
  deleted); lists and totals are read from new covering indexes. Migration 5 blocks writes to
  `inbox.notifications` while it builds them.
- `mod-notify`: SMTP connections are reused; closed campaigns keep their counts instead of counting
  every recipient per list request; at most two audience counts run at once (429 otherwise); delivery
  claims older than 180 days are deleted.
- `mod-media`: renditions are at most 2,560 pixels wide. `mod-inbox::insert_plans` and rendition rows
  are written in one statement. `mod-backup` hashes while writing. `mod-audit` allows two exports at a
  time and looks each name up once.
- `mod-inbox`: the unread count uses indexes instead of reading the whole history; a burst for some
  users no longer wakes every stream; a broadcast spreads its recounts over two seconds. Streams
  end after about 20 minutes, so a reconnect picks up changed permissions.

**Repository:** the license is `AGPL-3.0-only` with an attribution term (`LICENSE`, `NOTICE`). CI, `cargo deny`, security policy, contribution guide, new README. The gate builds the docs with
warnings as errors and reads machine-local settings from `.dev/gate.env`.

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
