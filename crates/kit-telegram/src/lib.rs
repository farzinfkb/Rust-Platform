//! Telegram bots.
//!
//! * [`core`] (always built, pure, builds for wasm32): Bot API types, keyboard builder, label rule, callback
//!   codec, text templates, registry of editable texts.
//! * Feature `server` (default): [`BotClient`] over `kit-egress`, [`Webhook`] with dedupe by `update_id`,
//!   [`Router`] with stored flows, editable [`Texts`] with their staff API, resumable [`broadcast`]s.
//!
//! Schema `tg`. Logs and `Debug` output carry ids, kinds and error codes only: never the bot token or what
//! somebody wrote. The contract is `docs/contracts/kit-telegram.md`.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "a failed test should panic"
    )
)]

pub mod core;

pub use core::{
    business::{BusinessConnection, BusinessMessagesDeleted, BusinessRights},
    callback::{Callback, CallbackError},
    groups::{BotIdentity, GroupChange},
    keyboard::{Keyboard, KeyboardError, MAX_CALLBACK_DATA_BYTES},
    label::{LabelError, LabelWidth, check_label, label_len, take_graphemes},
    media::*,
    template::{TemplateError, escape_html, placeholders, render, validate_template},
    texts::{Lang, TextDef, TextError, TextKey, TextRegistry, validate_html},
    types::*,
};

#[cfg(feature = "server")]
pub mod broadcast;
#[cfg(feature = "server")]
pub mod client;
#[cfg(feature = "server")]
pub mod flow;
#[cfg(feature = "server")]
mod messages;
#[cfg(feature = "server")]
mod multipart;
#[cfg(feature = "server")]
pub mod router;
#[cfg(feature = "server")]
mod stale_cache;
#[cfg(feature = "server")]
pub mod text_routes;
#[cfg(feature = "server")]
pub mod text_store;
#[cfg(feature = "server")]
pub mod webhook;
#[cfg(feature = "server")]
mod webhook_heal;

#[cfg(feature = "server")]
pub use {
    broadcast::{BroadcastSpec, BroadcastStatus, Broadcasts, RateLimiter},
    client::{
        ALL_UPDATES, ALLOWED_UPDATES, AlbumError, AlbumItem, AlbumKind, BotClient, BotInfo,
        CallGate, CallPass, ChatRef, DEFAULT_BASE_URL, EditMessageCaption, EditMessageText, Health,
        InputFile, PostStory, ReplyParameters, SendAlbum, SendContext, SendMedia, SendMessage,
        StoryContent, StoryPeriod, TelegramError, TgFile, WebhookInfo,
    },
    flow::{FlowState, FlowStore},
    messages::MESSAGES,
    router::{
        Dispatched, Event, Handler, HandlerError, Incoming, Router, Unhandled, handler,
        parse_command_target,
    },
    stale_cache::StaleCache,
    text_routes::{PERMISSIONS, routes as text_routes},
    text_store::{Texts, TextsError},
    webhook::{Intake, Webhook, WebhookError},
    webhook_heal::{HealError, HealOutcome, WebhookSecretStore, heal_webhook},
};

#[cfg(feature = "server")]
use kit_db::{Migration, ModuleMigrations};

/// The forward-only migrations of schema `tg`; the host registers them with those of the modules, before `kit_jobs::migrate` or after.
#[cfg(feature = "server")]
pub static MIGRATIONS: ModuleMigrations = ModuleMigrations {
    schema: "tg",
    baseline: None,
    items: &[
        Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        },
        Migration {
            version: 2,
            name: "broadcast_stopped",
            sql: include_str!("../migrations/0002_broadcast_stopped.sql"),
        },
        Migration {
            version: 3,
            name: "old_labels",
            sql: include_str!("../migrations/0003_old_labels.sql"),
        },
    ],
};
