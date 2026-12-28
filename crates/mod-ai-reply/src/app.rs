//! What the engine asks the application, and what it tells it.

use std::fmt;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kit_ai_agent::{ActionRecord, AgentError, AgentRun, AgentSpec};
use kit_db::Uuid;
use kit_tenant::ScopeId;
use ports::PortError;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;

use crate::core::{Mode, ReplySettings, ReplyView};

/// A message that came in, and with it the conversation to answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReplyJob {
    /// The workspace.
    pub scope: ScopeId,
    /// The conversation.
    pub subject: Uuid,
    /// The message. The job does nothing once there is a later one, which has its own.
    pub message: Uuid,
}

/// The model for one message, and what it is told.
#[derive(Clone)]
#[non_exhaustive]
pub struct ReplyTurn<C> {
    /// The call. The instructions have to say that the text goes to the customer as it is.
    pub spec: AgentSpec,
    /// The call without files, for when the first one had some and the model or its provider does not take them.
    pub without_files: Option<AgentSpec>,
    /// What the tools of the application need.
    pub context: C,
    /// The rule that chose the model.
    pub rule: Option<Uuid>,
    /// Rules that matched before and could not be used: the name and why.
    pub passed_over: Vec<(String, String)>,
    /// What was done to prepare the call, for the log.
    pub notes: Vec<ActionRecord>,
    /// Other conversations that the prompt has something from, for the log.
    pub context_ids: Vec<Uuid>,
}

impl<C> ReplyTurn<C> {
    /// A call and what the tools need. Set the other fields afterwards.
    #[must_use]
    pub fn new(spec: AgentSpec, context: C) -> Self {
        Self {
            spec,
            without_files: None,
            context,
            rule: None,
            passed_over: Vec::new(),
            notes: Vec::new(),
            context_ids: Vec::new(),
        }
    }
}

/// Without what the application knows.
impl<C> fmt::Debug for ReplyTurn<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplyTurn")
            .field("spec", &self.spec)
            .field("without_files", &self.without_files)
            .field("rule", &self.rule)
            .field("context_ids", &self.context_ids)
            .finish_non_exhaustive()
    }
}

/// What to do with what the model wrote.
#[derive(Clone, PartialEq, Eq)]
pub struct Answer {
    /// What the customer reads.
    pub text: String,
    /// The most that may be done, with a playbook that the model chose too: [`Mode::Suggest`] leaves it to a person, and
    /// with [`Mode::Off`] nobody gets it.
    pub most: Mode,
}

/// Without the text.
impl fmt::Debug for Answer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Answer")
            .field("bytes", &self.text.len())
            .field("most", &self.most)
            .finish()
    }
}

/// What came of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileSent {
    /// It is on its way.
    Yes,
    /// The channel does not take it. Its name, for the team.
    NotTaken(String),
}

/// What came of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Outcome {
    /// Nothing was to be done, or a later message will be answered.
    Ignored,
    /// No answer, for a [reason](crate::core::reason).
    Skipped,
    /// The customer got an answer.
    Replied,
    /// There is a draft.
    Suggested,
    /// A person has to answer, and the team was told.
    HandedOff,
    /// It went wrong, and the team was told.
    Failed,
}

/// How the model ended.
#[derive(Debug, Clone)]
pub enum AgentEnd {
    /// With an answer.
    Answered(AgentRun),
    /// Without one.
    Failed(Box<AgentError>),
}

/// What was done about a message, for the log.
#[derive(Clone)]
#[non_exhaustive]
pub struct ReplyRun {
    /// The conversation.
    pub subject: Uuid,
    /// The message.
    pub message: Uuid,
    /// The name of the customer.
    pub contact_label: Option<String>,
    /// What came of it. Never [`Outcome::Ignored`].
    pub outcome: Outcome,
    /// Why.
    pub reason: Option<String>,
    /// The model asked for. `None`: none was asked.
    pub model: Option<String>,
    /// The models that could have answered in its place.
    pub fallbacks: Vec<String>,
    /// The rule that chose the model.
    pub rule: Option<Uuid>,
    /// Rules that matched before and could not be used.
    pub passed_over: Vec<(String, String)>,
    /// What the model did and used.
    pub agent: Option<AgentEnd>,
    /// What was done around it: first by the application, then a playbook.
    pub notes: Vec<ActionRecord>,
    /// Other conversations that the prompt had something from.
    pub context_ids: Vec<Uuid>,
}

/// Without the name.
impl fmt::Debug for ReplyRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplyRun")
            .field("subject", &self.subject)
            .field("message", &self.message)
            .field("outcome", &self.outcome)
            .field("model", &self.model)
            .field("agent", &self.agent)
            .field("notes", &self.notes)
            .finish_non_exhaustive()
    }
}

/// Something that people and other modules want to hear of.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReplyEvent {
    /// The conversation.
    pub subject: Uuid,
    /// The message.
    pub message: Uuid,
    /// The customer.
    pub contact: Option<Uuid>,
    /// What happened.
    pub news: News,
}

/// What a [`ReplyEvent`] tells.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum News {
    /// There is a draft. A person sends it, and the files with it.
    Suggested {
        /// The draft. Empty: only the files.
        text: String,
        /// The files that go with it.
        files: Vec<Uuid>,
    },
    /// Something did not work.
    Failed {
        /// What, for people.
        reason: String,
    },
    /// A person has to answer.
    HandedOff {
        /// Why, for people.
        reason: String,
    },
}

impl ReplyEvent {
    /// The name of the event for other modules.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self.news {
            News::Suggested { .. } => "ai_reply.suggested",
            News::Failed { .. } => "ai_reply.failed",
            News::HandedOff { .. } => "ai_reply.handed_off",
        }
    }
}

/// Without texts.
impl fmt::Debug for ReplyEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplyEvent")
            .field("name", &self.name())
            .field("subject", &self.subject)
            .field("message", &self.message)
            .finish_non_exhaustive()
    }
}

/// The conversations of the application, its settings, its channels and its log.
///
/// Everything with a connection is part of one transaction: either the answer is sent, the draft is stored, the run is
/// written down and the event is recorded, or none of it. So **sending means to queue**: store the message as one to be
/// sent, with a job that delivers it.
#[async_trait]
pub trait ReplyApp: Send + Sync + 'static {
    /// What the tools of the application need to know in one turn.
    type Context: Send + Sync;

    /// How the workspace has its customers answered.
    ///
    /// Read them `FOR SHARE` if nothing may go out any more once somebody has switched it off. Otherwise an answer that is
    /// being stored at that moment still does.
    ///
    /// # Errors
    ///
    /// When it cannot be told. The job is tried again.
    async fn settings(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
    ) -> Result<ReplySettings, PortError>;

    /// The conversation as it is now, and the message in it. `None`: there is none, or it is not one with a customer, or
    /// the message is not from the customer.
    ///
    /// **Locks the conversation** (`FOR UPDATE`) in the way in which a message that comes in does, so that nothing
    /// arrives between the last look and the answer.
    ///
    /// # Errors
    ///
    /// When it cannot be read. The job is tried again.
    async fn view(
        &self,
        conn: &mut PgConnection,
        job: ReplyJob,
        settings: &ReplySettings,
    ) -> Result<Option<ReplyView>, PortError>;

    /// Whether a run since then has applied this playbook: one that replied, suggested or handed over, with a note of the
    /// tool [`PLAYBOOK_NOTE`](crate::PLAYBOOK_NOTE) and `{"name": …}`.
    ///
    /// # Errors
    ///
    /// When it cannot be read. The job is tried again.
    async fn has_applied(
        &self,
        conn: &mut PgConnection,
        job: ReplyJob,
        playbook: &str,
        since: DateTime<Utc>,
    ) -> Result<bool, PortError>;

    /// The model for this message and what it is told. May go over the network: no connection is held.
    ///
    /// # Errors
    ///
    /// When there is none. The run has failed then, and the text says why to the team.
    async fn turn(
        &self,
        job: ReplyJob,
        view: &ReplyView,
    ) -> Result<ReplyTurn<Self::Context>, PortError>;

    /// What to do with what the model wrote. Another text goes out when a tool has decided on one.
    fn answer(&self, context: &Self::Context, run: &AgentRun) -> Answer {
        let _ = context;
        Answer {
            text: run.text.clone(),
            most: Mode::Auto,
        }
    }

    /// Queues a text for the customer, unless there is a message with this key.
    ///
    /// # Errors
    ///
    /// When the channel does not take it. The run has failed then, and the text says why to the team.
    async fn send_text(
        &self,
        conn: &mut PgConnection,
        job: ReplyJob,
        key: &str,
        text: &str,
    ) -> Result<(), PortError>;

    /// Queues a file for the customer, unless there is a message with this key. One that is deleted by now is
    /// [`FileSent::NotTaken`].
    ///
    /// # Errors
    ///
    /// When it cannot be sent though the channel takes it. The run has failed then, and nothing of it goes out.
    async fn send_file(
        &self,
        conn: &mut PgConnection,
        job: ReplyJob,
        key: &str,
        file: Uuid,
    ) -> Result<FileSent, PortError>;

    /// Writes down what was done.
    ///
    /// # Errors
    ///
    /// Any error undoes the run: an answer that no log knows of would not count for the limits.
    async fn record(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        run: &ReplyRun,
    ) -> Result<(), PortError>;

    /// Something happened: the place to record an event.
    ///
    /// # Errors
    ///
    /// Any error undoes the run.
    async fn told(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        event: &ReplyEvent,
    ) -> Result<(), PortError>;
}
