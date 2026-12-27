# kit-telegram contract

Status: **agreed with the bot shop, released with v0.4.1** (2026-12-24). The crate moves here from
the bot shop, which keeps its schema, its stored data and its HTTP API unchanged.

## What it is

- `core` (always built, no I/O, builds for wasm32 without default features): Bot API types, keyboards, the
  label rule, the callback codec, `{name}` templates, Telegram HTML, the registry of editable texts.
- Feature `server` (default): `BotClient` over `kit-egress`, `Webhook`, `Router` with flows, `Texts` with a
  staff API, `Broadcasts` on `kit-jobs`.
- Schema `tg`, migrations 1 to 3. An existing database of the bot shop passes the checksums.
- Permission `bot_texts.manage`; routes `adminListBotTexts`, `adminPutBotText`, `adminResetBotText`; field
  codes `bot_text_*` (`MESSAGES`).

## Behaviour a host relies on

1. **At most once.** An `update_id` is stored before its update is handled. An update whose handler fails, or
   whose process dies, is not handled again.
2. **`Webhook::handle(header, body, run)`** checks the secret, stores the id and runs `run(update)` on a task
   of its own: a delivery whose connection closes half-way is still handled to the end. It returns `Ok` also
   when `run` fails or panics, which is logged; Telegram would send the update again for any other answer.
   `WebhookError::status()` gives the answer to a refused delivery: 401, 400, 500, or 503 while
   `max_running` updates (1,000) are being handled. `finish()` waits at the end of the process for updates
   whose delivery is gone; call it with a time limit after the server has stopped. `intake` stays for a host
   with an order of its own.
3. **One update at a time per sender.** `Router::dispatch` handles the updates of one person in turn, across
   chats: a press in a group may write the flow of that person's private chat. Without a sender the chat
   counts. `Router::turn_by` replaces the key; `None` means no turn. The turns hold in one process. A handler
   must not dispatch another update and wait for it, whoever that is from: senders share 256 turns. A flow
   that several people of a group share needs `advance`, or turns by chat.
4. **`FlowStore::advance(chat_id, from, step, data, ttl)`** moves a flow on only if it is still at the flow and step
   `from`, in one statement. It covers several processes, as long as the step changes.
5. **Broadcasts** send up to 8 calls at once at the pace of one `RateLimiter`, claim a recipient before the
   call, record `interrupted` instead of sending twice after a crash and `bad_response` after an answer that
   cannot be read, wait out a 429 (a job that takes over does too) and stop within 500 ms. `start` revives a job that gave up.
   The job runs on the queue `bulk`, which the host must give a worker.
6. **Texts** never fail for the database: the last copy is served, else the default in the code.
7. **What people see of the bot** (since v0.5.0): name, description and short description are read and set per
   language, the picture is a new JPEG upload. Telegram limits these changes strictly and may ask for a wait
   of hours: `RateLimited { retry_after }` arrives at once unless the wait is within `with_max_retry_wait`.

## More than the router needs (since v0.7.0)

1. **More incoming kinds.** `Update` also reads edited messages and the four kinds of connected
   accounts (Telegram Business). The router leaves them `Unhandled`; a host that wants them reads the `Update`
   inside `Webhook::handle` and asks for them with `ALL_UPDATES`. Posts of channels, reactions and the like are not read. `ALLOWED_UPDATES` stays what the router knows.
2. **`Message::attachment()`** gives the one thing a message carries, with the `file_id` to download.
   `BotClient::download(file_id, max_bytes)` returns the bytes. The address of a file holds the bot token, so no
   method returns it.
3. **`SendContext`** makes a message an answer, puts it in a topic or sends it for a connected account. The
   answer is sent also when the answered message is gone.
4. **Sending twice.** `NotSent`: no connection, so nothing went out. `TelegramError::may_have_arrived()`: no
   answer, or none that can be read. `code()` of both is still `unreachable`. `MessageGone`: the message to
   delete is not there any more.
5. **Groups.** `BotIdentity` (from `get_me`) tells what a service message changed, whether a message speaks to the
   bot, and whether the bot evidently gets every message of the group.
6. **Connected accounts.** Messages of both sides arrive as `business_message`;
   `Message::is_from_business_owner()` tells them apart, also for what the bot itself sent. Anybody can connect a
   bot, so the host checks the owner. The bot may write only within 24 hours of the other person's last message.
7. **`heal_webhook(client, url, updates, store)`** sets a webhook again that is lost or asks for other updates. The host
   stores the secret (`WebhookSecretStore`), because Telegram never tells it. The new secret is stored before Telegram
   gets it, goes back after a clear refusal, unless another was set meanwhile, and stays when Telegram may have taken it. A webhook that leads elsewhere is
   left alone. The check of deliveries must follow the new secret: `Webhook::set_secret` in one process,
   `Webhook::handle_verified` for a host that reads the secret or its hash from its own store.
8. **Time limits.** `with_timeout` for calls, `with_upload_timeout` for uploads and downloads. Without them the
   limits of `kit-egress` hold, as before.

## Different from the bot shop's crate

| Change | What an app does |
|---|---|
| `Debug` of updates, messages, users, flows and outgoing messages shows ids and kinds only | nothing |
| Database errors are redacted in logs and in `last_error` of a broadcast | do not match on their text |
| Incoming types (`Update`, `Message`, `User` and those in them), `TelegramError`, `Event`, `Dispatched`, `SendMessage`, `EditMessageText`, `SendMedia`, `InputFile`, `BroadcastSpec` and, since v0.5.0, both kinds of buttons are `#[non_exhaustive]` | a `match` gets a `_` arm; literals become `new`, then fields or setters |
| `dispatch_keeping_unhandled` gives back an `Unhandled`: the message or the button press | match on it |
| `Lang::from_telegram(code, default)` takes the default language | pass it |
| Since v0.5.0 `InlineKeyboardButton::disabled` replaces the button's action, as Telegram wants it; the field holds a `DisabledButton` | ask `is_some()` instead of comparing with `Some(true)` |
| `client::ALLOWED_UPDATES`: the kinds of updates the router knows | use it with `set_webhook` |
| A broadcast is handed over with `kit_jobs::hand_over` | nothing |
| Not in the kit, because it is not about Telegram: `persian_digits`, `group_thousands`, `format_toman`, `format_toman_from_rials`, `format_gb`, module `jalali` (`JalaliDate`, `from_unix`, `TEHRAN_OFFSET_SECS`) | keep them in a crate of the app |

## Limits

- One bot per database: `update_id` and `chat_id` are not unique across bots.
- A `RateLimiter` holds in one process: run one process with a worker for `bulk`.
- `Broadcasts::status` counts the recipients on every call.
- Two people who edit the same text overwrite each other. `If-Match`, as for settings and templates, changes
  the API and comes as a step of its own.
- Telegram knows one webhook address per bot, and `mod-auth` has a webhook for signing in. One bot for both
  needs a door between the two, which is built when an app asks for it.

## Acceptance

1. The `openapi.json` and `schema.ts` of the bot shop stay byte-identical.
2. Its existing database migrates without a checksum error.
3. Its own checks pass on this crate with the changes of the table above.
4. The tests of the crate move with it; points 2 to 5 and the first two rows of the table get a test.
