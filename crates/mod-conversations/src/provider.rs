//! What the application tells about its channels, and what the adapter of a platform does.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_tenant::ScopeId;

use crate::core::{ActionRules, AfterUnclear, Button, Direction, Draft, ReplyWindow, TextLimits};

/// A channel as one provider delivers it, with its rules.
#[derive(Clone)]
pub struct Channel {
    pub(crate) channel: String,
    pub(crate) provider: String,
    pub(crate) window: ReplyWindow,
    pub(crate) limits: TextLimits,
    pub(crate) numbers: bool,
    pub(crate) adapter: Option<Arc<dyn ChannelProvider>>,
}

impl Channel {
    /// One that only receives until it gets an [`adapter`](Self::adapter).
    #[must_use]
    pub fn new(
        channel: impl Into<String>,
        provider: impl Into<String>,
        window: ReplyWindow,
        limits: TextLimits,
    ) -> Self {
        Self {
            channel: channel.into(),
            provider: provider.into(),
            window,
            limits,
            numbers: false,
            adapter: None,
        }
    }

    /// The ids of people on it are their phone numbers: digits with the country code, with or without a plus. This is
    /// how somebody is found who has the same number elsewhere. A new sender joins the contact with the number only if
    /// the event has it in [`Participant::phone`](crate::Participant::phone), too.
    #[must_use]
    pub fn phone_numbers(mut self) -> Self {
        self.numbers = true;
        self
    }

    /// Who sends for it.
    #[must_use]
    pub fn adapter(mut self, adapter: Arc<dyn ChannelProvider>) -> Self {
        self.adapter = Some(adapter);
        self
    }
}

impl fmt::Debug for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Channel")
            .field("channel", &self.channel)
            .field("provider", &self.provider)
            .field("sends", &self.adapter.is_some())
            .finish_non_exhaustive()
    }
}

/// Where a message goes.
#[derive(Clone)]
pub struct Target {
    /// The workspace.
    pub scope: ScopeId,
    /// The account, by its id here: the application finds the credentials with it.
    pub account: Uuid,
    /// The id of the account on the platform.
    pub external_account: String,
    /// The channel of the account.
    pub channel: String,
    /// Who delivers for it.
    pub provider: String,
    /// The id of the conversation on the platform.
    pub conversation: String,
    /// Only a person may write now, and one did. Some platforms want to be told.
    pub person_only: bool,
    /// The contact wrote to us before.
    pub answered: bool,
}

/// Without the ids of the platform, which can be a phone number.
impl fmt::Debug for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Target")
            .field("scope", &self.scope)
            .field("account", &self.account)
            .field("channel", &self.channel)
            .finish_non_exhaustive()
    }
}

/// A message that is answered.
#[derive(Clone, PartialEq, Eq)]
pub struct Quoted {
    /// Its id on the platform.
    pub external_id: String,
    /// From whom it is.
    pub direction: Direction,
    /// Its text.
    pub text: Option<String>,
}

/// Redacted.
impl fmt::Debug for Quoted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Quoted")
            .field("direction", &self.direction)
            .finish_non_exhaustive()
    }
}

/// What goes out.
#[derive(Debug, Clone)]
pub struct Outgoing {
    /// The same for every attempt of one message, for a platform that drops a second copy by it.
    pub key: Uuid,
    /// The message.
    pub draft: Draft,
    /// What it answers.
    pub reply_to: Option<Quoted>,
}

/// What a sent message is to become.
#[derive(Clone, PartialEq, Eq)]
pub struct Revision {
    /// The id of the message on the platform.
    pub external_id: String,
    /// Its new text, or the new words under its file.
    pub text: String,
    /// It has a file. Many platforms have another call for the words under one.
    pub has_files: bool,
    /// The buttons it has and keeps, as far as they were written here. Some platforms drop those that an edit leaves
    /// out.
    pub buttons: Vec<Button>,
}

/// Redacted.
impl fmt::Debug for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Revision")
            .field("text_bytes", &self.text.len())
            .field("has_files", &self.has_files)
            .field("buttons", &self.buttons.len())
            .finish_non_exhaustive()
    }
}

/// Why something did not work. The texts are for the people who wrote the message, so they hold no secrets.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SendError {
    /// The platform does not want it, and will not later either.
    Refused(String),
    /// It certainly did not happen, and may work later.
    Later {
        /// What went wrong.
        reason: String,
        /// How long the platform asked to wait. Such an attempt does not count.
        after: Option<Duration>,
    },
    /// Nobody knows whether it happened: the connection broke, or the platform answered with a failure of its own.
    Unclear(String),
}

/// The kind only: the text can quote the message or its receiver.
impl fmt::Debug for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(_) => f.write_str("Refused"),
            Self::Later { after, .. } => write!(f, "Later({after:?})"),
            Self::Unclear(_) => f.write_str("Unclear"),
        }
    }
}

/// The adapter of a platform. No call runs inside a transaction, and each is stopped after a time.
#[async_trait]
pub trait ChannelProvider: Send + Sync {
    /// What can be done after a send that ended [unclear](SendError::Unclear). This decides whether a contact can get a
    /// message twice, so when in doubt it is [`AfterUnclear::GiveUp`].
    fn after_unclear(&self) -> AfterUnclear;

    /// For how long sent messages can be changed. Default: never.
    fn action_rules(&self) -> ActionRules {
        ActionRules::default()
    }

    /// Sends a message and returns its id, if the platform gives one. Without an id nothing tells that an event about
    /// one of our own messages is about this one: such an adapter leaves those events out, or each message is here
    /// twice.
    async fn send(&self, to: &Target, message: &Outgoing) -> Result<Option<String>, SendError>;

    /// The ids of messages from us in the conversation that say the same as `message` and are not older than `since`,
    /// the oldest first. Only asked with [`AfterUnclear::LookUp`], 20 seconds after the send at the earliest. Not
    /// finding out is an error, and not an empty list: after that the message is sent again. So a platform whose list
    /// can lack a message for longer than that has [`AfterUnclear::GiveUp`].
    async fn find_sent(
        &self,
        _to: &Target,
        _message: &Outgoing,
        _since: DateTime<Utc>,
    ) -> Result<Vec<String>, SendError> {
        Err(SendError::Refused("cannot look for messages".to_owned()))
    }

    /// Changes the text of a sent message, or of the words under a file. A text that is there already is a success.
    async fn edit(&self, _to: &Target, _message: &Revision) -> Result<(), SendError> {
        Err(SendError::Refused("cannot edit messages".to_owned()))
    }

    /// Takes a sent message back. One that is gone already is a success.
    async fn delete(&self, _to: &Target, _external_id: &str) -> Result<(), SendError> {
        Err(SendError::Refused("cannot delete messages".to_owned()))
    }

    /// When the contact last wrote, by the platform. Asked before a message is kept back because of the reply window,
    /// as an event can have been lost. Default: `None`, not known.
    async fn last_inbound(&self, _to: &Target) -> Result<Option<DateTime<Utc>>, SendError> {
        Ok(None)
    }
}
