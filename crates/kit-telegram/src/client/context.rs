//! Where a message goes besides its chat.

use serde::Serialize;

/// Which message is answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ReplyParameters {
    /// A message of the same chat.
    pub message_id: i64,
    /// Send it also when that message has been deleted, then without the quote.
    pub allow_sending_without_reply: bool,
}

/// What a message answers, the topic it belongs to and the account it is sent for. Empty at first: an
/// ordinary message of the bot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct SendContext {
    /// The answered message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_parameters: Option<ReplyParameters>,
    /// The topic of a group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_thread_id: Option<i64>,
    /// The connection of an account the bot writes for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub business_connection_id: Option<String>,
}

impl SendContext {
    /// An ordinary message of the bot.
    pub fn new() -> Self {
        Self::default()
    }

    /// Answers a message of the chat. When it is deleted meanwhile, the answer is sent all the same.
    #[must_use]
    pub fn reply_to(mut self, message_id: i64) -> Self {
        self.reply_parameters = Some(ReplyParameters {
            message_id,
            allow_sending_without_reply: true,
        });
        self
    }

    /// Puts the message in a topic of a group.
    #[must_use]
    pub fn topic(mut self, message_thread_id: i64) -> Self {
        self.message_thread_id = Some(message_thread_id);
        self
    }

    /// Writes for the owner of a connected account. It needs their right `can_reply`, and the other person must
    /// have written in the last 24 hours.
    #[must_use]
    pub fn business(mut self, connection_id: impl Into<String>) -> Self {
        self.business_connection_id = Some(connection_id.into());
        self
    }
}
