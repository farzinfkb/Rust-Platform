//! Support channels that reach the ticket module from outside the website.
//! Implemented by tickets; the Telegram webhook of auth calls it. Personal data: never log the
//! text or the Telegram ids.

use async_trait::async_trait;

use crate::{PgConnection, PortError};

/// One private text message a Telegram user sent to the bot.
#[derive(Clone, PartialEq, Eq)]
pub struct TelegramInbound {
    /// Telegram's `update_id`: a replay of the same update must not add a second message.
    pub update_id: i64,
    /// The private chat to answer in (equals the user id for private chats).
    pub chat_id: i64,
    /// Telegram's id of the sender. Personal data.
    pub telegram_user_id: i64,
    /// The message text as typed (not trimmed, not length-checked).
    pub text: String,
}

// A stray `{:?}` must not put the text or the ids in a log.
impl std::fmt::Debug for TelegramInbound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramInbound")
            .field("text_chars", &self.text.chars().count())
            .finish_non_exhaustive()
    }
}

/// What the support channel did with a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramSupportOutcome {
    /// A new ticket was opened. `verified` = the Telegram user is linked to an account.
    Opened {
        /// Human-readable ticket number.
        number: String,
        /// Whether the Telegram user is linked to an account.
        verified: bool,
    },
    /// The message was added to the sender's latest open Telegram ticket.
    Appended {
        /// Human-readable ticket number.
        number: String,
        /// Whether the Telegram user is linked to an account.
        verified: bool,
    },
    /// The same `update_id` was handled before; nothing changed.
    Duplicate,
    /// The sender is over the per-user limit; nothing was stored.
    RateLimited,
    /// Longer than the cap (4000 characters); nothing was stored.
    TooLong,
    /// Nothing but whitespace; nothing was stored.
    Empty,
}

/// Intake of support messages from external channels.
#[async_trait]
pub trait SupportChannelPort: Send + Sync {
    /// Records a private Telegram message as a support conversation: opens a ticket with channel
    /// `telegram` or appends to the sender's latest open one. Runs in the caller's transaction.
    async fn telegram_message(
        &self,
        conn: &mut PgConnection,
        msg: TelegramInbound,
    ) -> Result<TelegramSupportOutcome, PortError>;
}
