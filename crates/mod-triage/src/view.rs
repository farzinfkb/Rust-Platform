//! What the engine asks the application, and what it tells it.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_rules::Facts;
use kit_tenant::ScopeId;
use ports::PortError;
use ports::llm_chat::{ChatUsage, ContactData};
use sqlx::PgConnection;

use crate::core::{Mood, Priority, Topic};

/// The fact with the last things the customer wrote, for rules.
pub const FACT_TEXTS: &str = "texts";
/// The fact with the category of the conversation, for rules.
pub const FACT_CATEGORY: &str = "category";
/// The fact with the topic. Only for the choice of the model.
pub const FACT_TOPIC: &str = "topic";
/// The fact with the mood. Only for the choice of the model.
pub const FACT_MOOD: &str = "mood";

/// How many messages of a conversation the engine wants to see.
pub const HISTORY: usize = 20;

/// A message of the conversation.
#[derive(Clone, PartialEq, Eq)]
pub struct ViewMessage {
    /// Whether the customer wrote it.
    pub from_customer: bool,
    /// The words in it, those of a transcribed clip included. Rules and topics look at them.
    pub text: String,
    /// What the model reads when that is not the text: "a picture", for example.
    pub shown: Option<String>,
    /// When it was sent.
    pub at: DateTime<Utc>,
}

/// Whose and how long. Not what it says.
impl fmt::Debug for ViewMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ViewMessage")
            .field("from_customer", &self.from_customer)
            .field("bytes", &self.text.len())
            .field("at", &self.at)
            .finish_non_exhaustive()
    }
}

/// A conversation as it is now.
#[derive(Clone)]
#[non_exhaustive]
pub struct TriageView {
    /// The last message of the customer.
    pub latest: Option<Uuid>,
    /// The last [`HISTORY`] messages, the oldest first, without deleted ones.
    pub messages: Vec<ViewMessage>,
    /// Whether it is not to be read now: it is with a colleague, or a clip is still being transcribed. Enqueue
    /// [`Triage::job`](crate::Triage::job) again in the transaction that ends that.
    pub hold: bool,
    /// Whether it is closed. A closed one gets no topic.
    pub closed: bool,
    /// The name of the customer.
    pub contact_label: Option<String>,
    /// What the team knows of the customer, for the model. It reads them as data: they can quote the customer.
    pub notes: Vec<String>,
    /// More facts for rules: the channel, for example, or the tags of the customer.
    pub facts: Facts,
}

impl TriageView {
    /// One that is open, with nothing else known.
    #[must_use]
    pub fn new(latest: Option<Uuid>, messages: Vec<ViewMessage>) -> Self {
        Self {
            latest,
            messages,
            hold: false,
            closed: false,
            contact_label: None,
            notes: Vec::new(),
            facts: Facts::new(),
        }
    }
}

/// Without what is about the customer.
impl fmt::Debug for TriageView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TriageView")
            .field("latest", &self.latest)
            .field("messages", &self.messages)
            .field("hold", &self.hold)
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

/// How a workspace has its conversations read. Begin with the default.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct TriageSettings {
    /// Whether a model reads them. Rules set priorities all the same.
    pub reads: bool,
    /// The language of the team, in English and with what matters about it: "Persian (everyday, natural)".
    pub language: String,
    /// The categories to choose from. Without any, the model names its own. By
    /// [`checked_categories`](crate::core::checked_categories).
    pub categories: Vec<String>,
    /// What the business sells and does, for the model.
    pub knowledge: String,
    /// The topics to choose from, by [`checked_topics`](crate::core::checked_topics).
    pub topics: Vec<Topic>,
}

/// The model for one conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TriageModel {
    /// Its route.
    pub route: String,
    /// What to try when it does not answer.
    pub fallbacks: Vec<String>,
    /// The rule that chose it.
    pub rule: Option<Uuid>,
    /// Rules that matched before and could not be used: the name and why.
    pub passed_over: Vec<(String, String)>,
    /// Whether addresses, phone numbers and links are sent.
    pub contact_data: ContactData,
}

impl TriageModel {
    /// The one with this route.
    #[must_use]
    pub fn new(route: impl Into<String>) -> Self {
        Self {
            route: route.into(),
            ..Self::default()
        }
    }
}

/// How a call of the model ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CallOutcome {
    /// It read the conversation.
    Read,
    /// A budget or a limit refused the call. Nothing was sent.
    Refused,
    /// There was no answer, or one that cannot be used.
    Failed,
}

/// A call of the model, for the log.
#[derive(Clone)]
#[non_exhaustive]
pub struct TriageCall {
    /// The conversation.
    pub subject: Uuid,
    /// The message that caused it.
    pub message: Uuid,
    /// The name of the customer.
    pub contact_label: Option<String>,
    /// How it ended.
    pub outcome: CallOutcome,
    /// The model asked for.
    pub model: TriageModel,
    /// The route that answered.
    pub route: Option<String>,
    /// What the provider says answered.
    pub served_model: Option<String>,
    /// What it used, when there was an answer.
    pub usage: Option<ChatUsage>,
    /// How long it took.
    pub duration: Duration,
    /// Why it ended so, or for [`CallOutcome::Read`] the priority and the category.
    pub reason: String,
}

/// Without what is about the customer.
impl fmt::Debug for TriageCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TriageCall")
            .field("subject", &self.subject)
            .field("outcome", &self.outcome)
            .field("route", &self.route)
            .field("usage", &self.usage)
            .field("duration", &self.duration)
            .finish_non_exhaustive()
    }
}

/// A conversation that was read, for whoever shows it or acts on it.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TriageRead {
    /// The conversation.
    pub subject: Uuid,
    /// The new priority. `None`: it stays as it was.
    pub priority: Option<Priority>,
    /// The mood, by this reading or an earlier one.
    pub mood: Option<Mood>,
    /// The category.
    pub category: Option<String>,
    /// The topic.
    pub topic: Option<String>,
}

/// Without the category, which the model may put in words of the customer.
impl fmt::Debug for TriageRead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TriageRead")
            .field("subject", &self.subject)
            .field("priority", &self.priority)
            .finish_non_exhaustive()
    }
}

/// The conversations of the application, its settings and its log.
#[async_trait]
pub trait TriageApp: Send + Sync {
    /// A conversation as it is now. `None`: there is none, or it is not one with a customer.
    ///
    /// # Errors
    ///
    /// When it cannot be read. The triage is tried again.
    async fn view(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        subject: Uuid,
    ) -> Result<Option<TriageView>, PortError>;

    /// How the workspace has its conversations read.
    ///
    /// # Errors
    ///
    /// When it cannot be told. The triage is tried again.
    async fn settings(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
    ) -> Result<TriageSettings, PortError>;

    /// The model for a conversation with these facts. `None` when there is none to ask, for want of a key for example.
    /// May go over the network: no connection is held.
    ///
    /// # Errors
    ///
    /// When it cannot be told. The triage is tried again.
    async fn model(&self, scope: ScopeId, facts: &Facts) -> Result<Option<TriageModel>, PortError>;

    /// Stores the priority with the conversation, where lists are sorted by it. In the transaction of the reading.
    ///
    /// # Errors
    ///
    /// Any error ends the transaction.
    async fn set_priority(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        subject: Uuid,
        priority: Priority,
    ) -> Result<(), PortError>;

    /// Something was read. In the transaction of the reading: the place to record an event.
    ///
    /// # Errors
    ///
    /// Any error ends the transaction.
    async fn read(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        read: &TriageRead,
    ) -> Result<(), PortError> {
        let _ = (conn, scope, read);
        Ok(())
    }

    /// The model was asked, whatever came of it. An error is logged and changes nothing.
    ///
    /// # Errors
    ///
    /// When it could not be written.
    async fn called(&self, scope: ScopeId, call: TriageCall) -> Result<(), PortError> {
        let _ = (scope, call);
        Ok(())
    }
}
