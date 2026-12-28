//! Sends what waits, once.
//!
//! The row of a message is what counts. An attempt first writes down that it begins, then talks to the platform, then
//! writes down how that ended. When the process dies in between, the next attempt finds a beginning without an end and
//! treats the message as one that may have arrived.
//!
//! The messages of a conversation go out one after the other. That keeps their order, and a copy that the platform has
//! can only be the message that is under way.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use kit_db::{Redacted, Uuid, new_id};
use kit_jobs::{Job, JobError, Worker, enqueue_many};
use kit_tenant::ScopeId;
use ports::PortError;
use sqlx::{PgConnection, PgPool};
use tokio::time::timeout;

use crate::accounts::{MAX_EXTERNAL_ID, field};
use crate::core::{
    AccountStatus, Action, AfterUnclear, Attachment, Author, Button, Direction, Draft, Failure,
    Limits, Plan, Situation, TemplateRef, Window, WindowState, plan, refusal,
};
use crate::event::Change;
use crate::outbound::{DELIVER_JOB, deliver_job};
use crate::provider::{ChannelProvider, Outgoing, Quoted, Revision, SendError, Target};
use crate::record::{finish, give_up};
use crate::{ConversationError, Conversations};

/// Most time for one call of a provider.
pub(crate) const CALL_LIMIT: Duration = Duration::from_secs(60);
/// An attempt that has not written its end by then never will: two calls and something to spare.
const LEASE: Duration = Duration::from_secs(180);
/// How long a platform can ask to wait again and again before that costs attempts.
const PATIENCE: TimeDelta = TimeDelta::days(1);
/// The clock of a platform can be behind, and many of them keep whole seconds.
pub(crate) const CLOCK_SLACK: TimeDelta = TimeDelta::seconds(5);
/// Most copies that are looked at.
const MAX_COPIES: usize = 100;

pub(crate) const SEND: Limits = Limits {
    attempts: 6,
    backoff: Duration::from_secs(5),
};
pub(crate) const CHANGE: Limits = Limits {
    attempts: 3,
    backoff: Duration::from_secs(5),
};

/// Told what is different, in the transaction that makes it so: the place for an outbox.
#[async_trait]
pub trait ChangeSink: Send + Sync {
    /// Takes note of `changes` in the workspace. After an error the transaction is rolled back.
    async fn changed(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        changes: &[Change],
    ) -> Result<(), PortError>;
}

#[derive(sqlx::FromRow)]
struct Row {
    scope_id: Uuid,
    conversation_id: Uuid,
    author: Author,
    text: Option<String>,
    #[sqlx(json)]
    attachments: Vec<Attachment>,
    #[sqlx(json(nullable))]
    template: Option<TemplateRef>,
    #[sqlx(json)]
    buttons: Vec<Button>,
    external_id: Option<String>,
    reply_to_external_id: Option<String>,
    send_key: Option<Uuid>,
    action: Option<Action>,
    action_text: Option<String>,
    edited_at: Option<DateTime<Utc>>,
    waiting_since: Option<DateTime<Utc>>,
    due_at: Option<DateTime<Utc>>,
    queued_at: Option<DateTime<Utc>>,
    attempts: i32,
    claim: Option<Uuid>,
    unclear: bool,
    conversation: String,
    last_inbound_at: Option<DateTime<Utc>>,
    account_id: Uuid,
    account_external_id: String,
    account_status: AccountStatus,
    channel: String,
    provider: String,
    /// Another message of the conversation goes first.
    behind: bool,
    now: DateTime<Utc>,
}

/// What a look at the row leads to.
enum Step {
    /// Nothing is to be done, or another message comes first and its end has this one looked at again.
    Done,
    /// It is not time yet.
    Wait(Duration),
    /// The platform is asked first when the contact last wrote: an event may have been lost.
    Ask(Box<Target>),
    /// An attempt that is written down.
    Go(Box<Work>),
}

pub(crate) struct Work {
    pub(crate) id: Uuid,
    pub(crate) scope: ScopeId,
    pub(crate) conversation: Uuid,
    pub(crate) claim: Uuid,
    pub(crate) number: u32,
    pub(crate) unclear: bool,
    pub(crate) patient: bool,
    pub(crate) can: AfterUnclear,
    /// When the message was last changed, as far as was known when the attempt began.
    pub(crate) edited_at: Option<DateTime<Utc>>,
    pub(crate) target: Target,
    pub(crate) task: Task,
}

pub(crate) enum Task {
    Send {
        message: Box<Outgoing>,
        /// Look for a copy that is not older than this first.
        look_since: Option<DateTime<Utc>>,
        /// Why nothing may be sent when there is none.
        refusal: Option<Failure>,
    },
    Edit(Revision),
    Delete {
        external_id: String,
    },
}

/// How an attempt ended.
pub(crate) enum End {
    /// With this id, if the platform gave one.
    Sent(Option<String>),
    /// The change is made.
    Changed,
    Failed(Failure),
    Not(SendError),
}

impl Conversations {
    /// Registers the job that sends, with the changes going to `sink`. The application also runs
    /// [`remind`](Self::remind) every minute or so.
    #[must_use]
    pub fn register(&self, worker: Worker, sink: Arc<dyn ChangeSink>) -> Worker {
        let this = self.clone();
        worker.register(DELIVER_JOB, move |ctx, payload| {
            let (this, sink) = (this.clone(), sink.clone());
            async move {
                let message: Uuid = serde_json::from_value(payload)
                    .map_err(|_| JobError::fatal("the payload is no message id"))?;
                if let Some(wait) = this.deliver(&ctx.pool, sink.as_ref(), message).await? {
                    ctx.put_off(wait).await?;
                }
                Ok(())
            }
        })
    }

    /// Does what is to be done for a message: sends it, or a change of it. Returns when to come back, if something is
    /// left. A message behind another one of its conversation has nothing to do: the end of that one enqueues its job.
    ///
    /// # Errors
    ///
    /// Errors of the sink and of the database. What the platform says is no error: it is written on the message.
    pub async fn deliver(
        &self,
        pool: &PgPool,
        sink: &dyn ChangeSink,
        message: Uuid,
    ) -> Result<Option<Duration>, ConversationError> {
        let mut step = self.begin(pool, sink, message, true).await?;
        if let Step::Ask(target) = &step {
            self.ask(pool, target).await?;
            step = self.begin(pool, sink, message, false).await?;
        }
        let work = match step {
            Step::Done | Step::Ask(_) => return Ok(None),
            Step::Wait(wait) => return Ok(Some(wait)),
            Step::Go(work) => work,
        };
        let end = match self.sender(&work.target.channel, &work.target.provider) {
            Some((_, adapter)) => run(pool, adapter, &work).await.unwrap_or_else(|error| {
                // It reads only before it sends, so nothing was sent.
                tracing::warn!(message = %work.id, error = %Redacted(&error), "a message could not be prepared");
                End::Not(SendError::Later {
                    reason: "internal error".to_owned(),
                    after: None,
                })
            }),
            None => End::Failed(Failure::ChannelNotConfigured),
        };
        finish(pool, sink, &work, end).await
    }

    /// Hands out jobs again for messages whose job was lost; most of them at a time are `limit`. Returns how many. For
    /// [`kit_jobs::DueSweep::source`].
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn remind(&self, pool: &PgPool, limit: i64) -> Result<u64, sqlx::Error> {
        let mut tx = pool.begin().await?;
        let due: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE conversations.messages SET remind_at = now() + interval '2 minutes'
              WHERE id = ANY (ARRAY(
                  SELECT id FROM conversations.messages WHERE remind_at <= now()
                   ORDER BY remind_at LIMIT $1 FOR UPDATE SKIP LOCKED))
             RETURNING id",
        )
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        let jobs: Vec<Job> = due.iter().copied().map(deliver_job).collect();
        enqueue_many(&mut *tx, &jobs).await?;
        tx.commit().await?;
        Ok(due.len().try_into().unwrap_or(u64::MAX))
    }

    /// Asks the platform when the contact last wrote and returns what may be sent now. For a conversation that looks
    /// closed although the contact just wrote. Not inside a transaction: the platform can take a minute.
    ///
    /// # Errors
    ///
    /// [`ConversationError::ConversationNotFound`] or a database error. What the platform says is no error.
    pub async fn refresh_window(
        &self,
        pool: &PgPool,
        scope: ScopeId,
        conversation: Uuid,
    ) -> Result<Window, ConversationError> {
        let before = {
            let mut conn = pool.acquire().await?;
            self.conversation(&mut conn, scope, conversation).await?
        };
        let external_account: Option<String> = sqlx::query_scalar(
            "SELECT external_id FROM conversations.channel_accounts WHERE id = $1 AND status = 'active'",
        )
        .bind(before.account_id)
        .fetch_optional(pool)
        .await?;
        let Some(external_account) = external_account else {
            return Ok(self.window(&before));
        };
        let target = Target {
            scope,
            account: before.account_id,
            external_account,
            channel: before.channel,
            provider: before.provider,
            conversation: before.external_id,
            person_only: false,
            answered: before.last_inbound_at.is_some(),
        };
        self.ask(pool, &target).await?;
        let mut conn = pool.acquire().await?;
        let after = self.conversation(&mut conn, scope, conversation).await?;
        Ok(self.window(&after))
    }

    /// Stores what the platform says about the last message of the contact. When it says nothing, our copy counts.
    async fn ask(&self, pool: &PgPool, target: &Target) -> Result<(), sqlx::Error> {
        let Some((_, adapter)) = self.sender(&target.channel, &target.provider) else {
            return Ok(());
        };
        let Ok(Ok(Some(at))) = timeout(CALL_LIMIT, adapter.last_inbound(target)).await else {
            return Ok(());
        };
        sqlx::query(
            "UPDATE conversations.conversations SET last_inbound_at = LEAST($3, now()), updated_at = now()
              WHERE account_id = $1 AND external_id = $2
                AND COALESCE(last_inbound_at < LEAST($3, now()), true)",
        )
        .bind(target.account)
        .bind(&target.conversation)
        .bind(at)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Decides about a message and writes down that an attempt begins.
    async fn begin(
        &self,
        pool: &PgPool,
        sink: &dyn ChangeSink,
        message: Uuid,
        may_ask: bool,
    ) -> Result<Step, ConversationError> {
        let mut tx = pool.begin().await?;
        sqlx::query(
            "SELECT FROM conversations.conversations
              WHERE id = (SELECT conversation_id FROM conversations.messages WHERE id = $1) FOR UPDATE",
        )
        .bind(message)
        .execute(&mut *tx)
        .await?;
        // What began goes first, then what may be at the platform, then the oldest.
        let row: Option<Row> = sqlx::query_as(
            "SELECT m.scope_id, m.conversation_id, m.author, m.text, m.attachments, m.template, m.buttons,
                    m.external_id, m.reply_to_external_id, m.send_key, m.action, m.action_text,
                    m.edited_at, m.waiting_since, m.due_at, m.queued_at, m.attempts, m.claim, m.unclear,
                    c.external_id AS conversation, c.last_inbound_at, a.id AS account_id, a.external_id AS account_external_id,
                    a.status AS account_status, a.channel, a.provider, clock_timestamp() AS now,
                    m.action IS NULL AND EXISTS (
                        SELECT FROM conversations.messages o
                         WHERE o.conversation_id = m.conversation_id AND o.status = 'pending'
                           AND (o.claim IS NULL, NOT o.unclear, o.queued_at, o.id)
                             < (m.claim IS NULL, NOT m.unclear, m.queued_at, m.id)) AS behind
               FROM conversations.messages m
               JOIN conversations.conversations c ON c.id = m.conversation_id
               JOIN conversations.channel_accounts a ON a.id = c.account_id
              WHERE m.id = $1 FOR UPDATE OF m",
        )
        .bind(message)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((mut row, due_at)) = row.and_then(|row| row.due_at.map(|due| (row, due))) else {
            return Ok(Step::Done);
        };
        if let Ok(wait) = (due_at - row.now).to_std()
            && !wait.is_zero()
        {
            return Ok(Step::Wait(wait));
        }
        if row.behind {
            return Ok(Step::Done);
        }
        // An attempt that began and never wrote its end.
        row.unclear |= row.claim.is_some();
        let (plan, window, can) = self
            .decide(&row)
            .unwrap_or_else(|why| (Plan::Fail(why), WindowState::Closed, AfterUnclear::GiveUp));
        let target = row.target(window);
        let person = row.author == Author::Person;
        // A copy may be there; if not, what is known of the window decides whether to send one.
        let late =
            plan == Plan::LookUp && refusal(window, person, row.template.is_some()).is_some();
        if late && may_ask {
            return Ok(Step::Ask(Box::new(target)));
        }
        if let Plan::Fail(mut why) = plan {
            let kept_back = matches!(
                why,
                Failure::WindowClosed | Failure::TemplateRequired | Failure::PersonRequired
            );
            if kept_back && may_ask {
                return Ok(Step::Ask(Box::new(target)));
            }
            if kept_back && row.unclear {
                // That it may not be sent now is no answer to whether it was.
                why = Failure::Unconfirmed;
            }
            let conversation = row.conversation_id;
            give_up(&mut tx, message, conversation, row.unclear, why, None).await?;
            sink.changed(&mut tx, target.scope, &[Change::MessageUpdated(message)])
                .await?;
            tx.commit().await?;
            return Ok(Step::Done);
        }
        let (conversation, unclear) = (row.conversation_id, row.unclear);
        let edited_at = row.edited_at;
        let patient = row.waiting_since.is_some_and(|at| row.now - at < PATIENCE);
        let Some(task) = row.task(plan, window) else {
            return Err(sqlx::Error::Protocol("a message without a key to send it".into()).into());
        };
        let claim = new_id();
        let lease = LEASE.as_secs_f64();
        let attempts: i32 = sqlx::query_scalar(
            "UPDATE conversations.messages
                SET claim = $2, unclear = $3, attempts = attempts + 1, tried_at = clock_timestamp(),
                    tried_since = CASE WHEN $3 THEN COALESCE(tried_since, tried_at) ELSE clock_timestamp() END,
                    due_at = clock_timestamp() + $4 * interval '1 second',
                    remind_at = clock_timestamp() + ($4 + 60) * interval '1 second'
              WHERE id = $1 RETURNING attempts",
        )
        .bind(message)
        .bind(claim)
        .bind(unclear)
        .bind(lease)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Step::Go(Box::new(Work {
            id: message,
            scope: target.scope,
            conversation,
            claim,
            number: attempts.try_into().unwrap_or(u32::MAX),
            unclear,
            patient,
            can,
            edited_at,
            target,
            task,
        })))
    }

    fn decide(&self, row: &Row) -> Result<(Plan, WindowState, AfterUnclear), Failure> {
        // It may have arrived, and now nobody can look.
        let lost = |why| {
            if row.unclear && row.action.is_none() {
                Failure::Unconfirmed
            } else {
                why
            }
        };
        if row.account_status != AccountStatus::Active {
            return Err(lost(Failure::AccountDisconnected));
        }
        let (channel, adapter) = self
            .sender(&row.channel, &row.provider)
            .ok_or_else(|| lost(Failure::ChannelNotConfigured))?;
        let change = row.action.is_some();
        // A change can be made twice without harm, and at any time.
        let (window, can, limits) = if change {
            (WindowState::Open, AfterUnclear::SendAgain, CHANGE)
        } else {
            let window = channel.window.at(row.last_inbound_at, row.now).state;
            (window, adapter.after_unclear(), SEND)
        };
        let situation = Situation {
            window,
            by_person: row.author == Author::Person,
            template: row.template.is_some(),
            unclear: row.unclear,
            after_unclear: can,
            attempts: row.attempts.try_into().unwrap_or(0),
            max_attempts: limits.attempts,
        };
        Ok((plan(situation), window, can))
    }
}

impl Row {
    fn target(&self, window: WindowState) -> Target {
        Target {
            scope: ScopeId::from_uuid(self.scope_id),
            account: self.account_id,
            external_account: self.account_external_id.clone(),
            channel: self.channel.clone(),
            provider: self.provider.clone(),
            conversation: self.conversation.clone(),
            person_only: window == WindowState::PersonOnly,
            answered: self.last_inbound_at.is_some(),
        }
    }

    fn task(self, plan: Plan, window: WindowState) -> Option<Task> {
        match self.action {
            Some(Action::Edit) => {
                return Some(Task::Edit(Revision {
                    external_id: self.external_id?,
                    text: self.action_text?,
                    has_files: !self.attachments.is_empty(),
                    buttons: self.buttons,
                }));
            }
            Some(Action::Delete) => {
                return Some(Task::Delete {
                    external_id: self.external_id?,
                });
            }
            None => {}
        }
        let refusal = refusal(
            window,
            self.author == Author::Person,
            self.template.is_some(),
        );
        let look_since = (plan == Plan::LookUp)
            .then(|| self.queued_at.map(|at| at - CLOCK_SLACK))
            .flatten();
        let mut files = self.attachments.into_iter();
        let draft = match (self.template, files.next()) {
            (Some(template), _) => Draft::Template {
                template,
                text: self.text,
            },
            (None, Some(file)) => Draft::File {
                file,
                caption: self.text,
            },
            (None, None) => Draft::Text {
                text: self.text?,
                buttons: self.buttons,
            },
        };
        Some(Task::Send {
            message: Box::new(Outgoing {
                key: self.send_key?,
                draft,
                // The text of it is added when it is needed.
                reply_to: self.reply_to_external_id.map(|external_id| Quoted {
                    external_id,
                    direction: Direction::In,
                    text: None,
                }),
            }),
            look_since,
            refusal,
        })
    }
}

/// Talks to the platform.
async fn run(
    pool: &PgPool,
    adapter: &dyn ChannelProvider,
    work: &Work,
) -> Result<End, sqlx::Error> {
    let to = &work.target;
    let silent = || SendError::Unclear("no answer in time".to_owned());
    let (message, look_since, refusal) = match &work.task {
        Task::Edit(revision) => {
            let done = timeout(CALL_LIMIT, adapter.edit(to, revision)).await;
            return Ok(done.unwrap_or_else(|_| Err(silent())).into());
        }
        Task::Delete { external_id } => {
            let done = timeout(CALL_LIMIT, adapter.delete(to, external_id)).await;
            return Ok(done.unwrap_or_else(|_| Err(silent())).into());
        }
        Task::Send {
            message,
            look_since,
            refusal,
        } => (message, look_since, refusal),
    };
    let mut message = message.clone();
    if let Some(quoted) = &mut message.reply_to {
        quote(pool, work.conversation, quoted).await?;
    }
    if let Some(since) = look_since {
        let copies = timeout(CALL_LIMIT, adapter.find_sent(to, &message, *since)).await;
        let copies = match copies.unwrap_or_else(|_| Err(silent())) {
            Ok(copies) => copies,
            // Whatever the reason: it was not found out, and nothing was sent.
            Err(SendError::Later { reason, after }) => {
                return Ok(End::Not(SendError::Later { reason, after }));
            }
            Err(SendError::Refused(reason) | SendError::Unclear(reason)) => {
                return Ok(End::Not(SendError::Later {
                    reason,
                    after: None,
                }));
            }
        };
        if let Some(copy) = unknown(pool, work.conversation, copies).await? {
            return Ok(End::Sent(Some(copy)));
        }
        if let Some(why) = refusal {
            return Ok(End::Failed(*why));
        }
    }
    let sent = timeout(CALL_LIMIT, adapter.send(to, &message)).await;
    Ok(match sent.unwrap_or_else(|_| Err(silent())) {
        Ok(external_id) => End::Sent(external_id),
        Err(error) => End::Not(error),
    })
}

impl From<Result<(), SendError>> for End {
    fn from(done: Result<(), SendError>) -> Self {
        match done {
            Ok(()) => Self::Changed,
            Err(error) => Self::Not(error),
        }
    }
}

/// Adds what is known of a message that is answered.
async fn quote(pool: &PgPool, conversation: Uuid, quoted: &mut Quoted) -> Result<(), sqlx::Error> {
    let known: Option<(Direction, Option<String>)> = sqlx::query_as(
        "SELECT direction, text FROM conversations.messages
          WHERE conversation_id = $1 AND external_id = $2",
    )
    .bind(conversation)
    .bind(&quoted.external_id)
    .fetch_optional(pool)
    .await?;
    if let Some((direction, text)) = known {
        quoted.direction = direction;
        quoted.text = text;
    }
    Ok(())
}

/// The first of these copies that belongs to no other message written here.
async fn unknown(
    pool: &PgPool,
    conversation: Uuid,
    mut copies: Vec<String>,
) -> Result<Option<String>, sqlx::Error> {
    copies.retain(|copy| storable(copy));
    copies.truncate(MAX_COPIES);
    if copies.is_empty() {
        return Ok(None);
    }
    sqlx::query_scalar(
        "SELECT copy FROM unnest($2::text[]) WITH ORDINALITY AS found (copy, nth)
          WHERE NOT EXISTS (SELECT FROM conversations.messages
                             WHERE conversation_id = $1 AND external_id = copy AND idempotency_key IS NOT NULL)
            AND NOT EXISTS (SELECT FROM conversations.messages
                             WHERE conversation_id = $1 AND former_ids <> '{}' AND copy = ANY (former_ids))
          ORDER BY nth LIMIT 1",
    )
    .bind(conversation)
    .bind(copies)
    .fetch_optional(pool)
    .await
}

pub(crate) fn storable(external_id: &str) -> bool {
    field("external_id", external_id, MAX_EXTERNAL_ID).is_ok()
}
