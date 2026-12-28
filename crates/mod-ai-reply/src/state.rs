//! What people chose for a conversation or an account, and the draft of the model.
//!
//! All functions take the workspace and find nothing of others.
//!
//! **Lock the conversation first**, as [`ReplyApp::view`](crate::ReplyApp::view) does, in a transaction that also calls
//! [`set_mode`], [`pause_until`], [`clear_draft`] or [`take_draft`]. These lock what is known of it here, and whoever
//! takes the two locks the other way round can end in a deadlock with an answer.

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_tenant::ScopeId;
use serde::Serialize;
use sqlx::PgConnection;
use sqlx::postgres::PgRow;

use crate::ReplyError;
use crate::core::{Mode, is_current_draft};

/// Most conversations of one [`list`].
pub const MAX_LIST: usize = 200;

const INHERIT: &str = "inherit";

/// How the model takes part in a conversation.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ReplyState {
    /// The conversation.
    pub subject: Uuid,
    /// What it may do. `None`: what the account says.
    pub mode: Option<Mode>,
    /// It is silent until then.
    pub paused_until: Option<DateTime<Utc>>,
    /// What it proposes to say.
    pub draft: Option<String>,
    /// The last message that got an answer, a draft or a hand-over.
    pub answered: Option<Uuid>,
}

/// Without the draft.
impl std::fmt::Debug for ReplyState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplyState")
            .field("subject", &self.subject)
            .field("mode", &self.mode)
            .field("paused_until", &self.paused_until)
            .field("answered", &self.answered)
            .finish_non_exhaustive()
    }
}

impl ReplyState {
    fn none(subject: Uuid) -> Self {
        Self {
            subject,
            mode: None,
            paused_until: None,
            draft: None,
            answered: None,
        }
    }
}

impl sqlx::FromRow<'_, PgRow> for ReplyState {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        use sqlx::Row as _;
        Ok(Self {
            subject: row.try_get("subject_id")?,
            mode: mode_of(row.try_get("mode")?)?,
            paused_until: row.try_get("paused_until")?,
            draft: row.try_get("draft")?,
            answered: row.try_get("answered_message_id")?,
        })
    }
}

fn mode_of(name: &str) -> Result<Option<Mode>, sqlx::Error> {
    if name == INHERIT {
        return Ok(None);
    }
    let mode = Mode::parse(name);
    mode.map(Some)
        .ok_or_else(|| sqlx::Error::Decode("an unknown mode".into()))
}

fn name_of(mode: Option<Mode>) -> &'static str {
    mode.map_or(INHERIT, Mode::as_str)
}

/// How the model takes part in a conversation.
///
/// # Errors
///
/// A database error.
pub async fn get(
    conn: &mut PgConnection,
    scope: ScopeId,
    subject: Uuid,
) -> Result<ReplyState, ReplyError> {
    let row = sqlx::query_as(
        "SELECT subject_id, mode, paused_until, draft, answered_message_id FROM ai_reply.conversations
          WHERE scope_id = $1 AND subject_id = $2",
    );
    let row = row.bind(scope.as_uuid()).bind(subject);
    let state = row.fetch_optional(conn).await?;
    Ok(state.unwrap_or_else(|| ReplyState::none(subject)))
}

/// The same for a page of a list, in no order. Those of which nothing is known are left out.
///
/// # Errors
///
/// [`ReplyError::InvalidField`] for more than [`MAX_LIST`], or a database error.
pub async fn list(
    conn: &mut PgConnection,
    scope: ScopeId,
    subjects: &[Uuid],
) -> Result<Vec<ReplyState>, ReplyError> {
    if subjects.len() > MAX_LIST {
        return Err(ReplyError::InvalidField("subjects"));
    }
    let rows = sqlx::query_as(
        "SELECT subject_id, mode, paused_until, draft, answered_message_id FROM ai_reply.conversations
          WHERE scope_id = $1 AND subject_id = ANY ($2) LIMIT $3",
    );
    let rows = rows.bind(scope.as_uuid()).bind(subjects);
    Ok(rows.bind(MAX_LIST as i64).fetch_all(conn).await?)
}

/// The state, locked until the end of the transaction.
pub(crate) async fn lock(
    conn: &mut PgConnection,
    scope: ScopeId,
    subject: Uuid,
) -> Result<ReplyState, sqlx::Error> {
    // Without a row there is nothing to lock, and what a person chooses meanwhile would be overwritten.
    sqlx::query(
        "INSERT INTO ai_reply.conversations (scope_id, subject_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(scope.as_uuid())
    .bind(subject)
    .execute(&mut *conn)
    .await?;
    sqlx::query_as(
        "SELECT subject_id, mode, paused_until, draft, answered_message_id FROM ai_reply.conversations
          WHERE scope_id = $1 AND subject_id = $2 FOR UPDATE",
    )
    .bind(scope.as_uuid())
    .bind(subject)
    .fetch_one(conn)
    .await
}

/// Writes what the engine changes in a state that it has [locked](lock): the mode, the draft and the answered message.
pub(crate) async fn store(
    conn: &mut PgConnection,
    scope: ScopeId,
    new: &ReplyState,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE ai_reply.conversations
            SET mode = $3, draft = $4, answered_message_id = $5, updated_at = now()
          WHERE scope_id = $1 AND subject_id = $2",
    )
    .bind(scope.as_uuid())
    .bind(new.subject)
    .bind(name_of(new.mode))
    .bind(&new.draft)
    .bind(new.answered)
    .execute(conn)
    .await?;
    Ok(())
}

/// A person says what the model may do in a conversation. `None`: what the account says. Lock the conversation before.
///
/// # Errors
///
/// A database error.
pub async fn set_mode(
    conn: &mut PgConnection,
    scope: ScopeId,
    subject: Uuid,
    mode: Option<Mode>,
) -> Result<(), ReplyError> {
    sqlx::query(
        "INSERT INTO ai_reply.conversations (scope_id, subject_id, mode) VALUES ($1, $2, $3)
         ON CONFLICT (scope_id, subject_id) DO UPDATE SET mode = $3, updated_at = now()",
    )
    .bind(scope.as_uuid())
    .bind(subject)
    .bind(name_of(mode))
    .execute(conn)
    .await?;
    Ok(())
}

/// The model is silent in a conversation until then. `None`: no longer. Lock the conversation before.
///
/// # Errors
///
/// A database error.
pub async fn pause_until(
    conn: &mut PgConnection,
    scope: ScopeId,
    subject: Uuid,
    until: Option<DateTime<Utc>>,
) -> Result<(), ReplyError> {
    sqlx::query(
        "INSERT INTO ai_reply.conversations (scope_id, subject_id, paused_until) VALUES ($1, $2, $3)
         ON CONFLICT (scope_id, subject_id) DO UPDATE SET paused_until = $3, updated_at = now()",
    )
    .bind(scope.as_uuid())
    .bind(subject)
    .bind(until)
    .execute(conn)
    .await?;
    Ok(())
}

/// Drops the draft. For a customer who writes again, a person who answers, and a person who does not want it. Lock the
/// conversation before.
///
/// # Errors
///
/// A database error.
pub async fn clear_draft(
    conn: &mut PgConnection,
    scope: ScopeId,
    subject: Uuid,
) -> Result<(), ReplyError> {
    sqlx::query(
        "UPDATE ai_reply.conversations SET draft = NULL, updated_at = now()
          WHERE scope_id = $1 AND subject_id = $2 AND draft IS NOT NULL",
    )
    .bind(scope.as_uuid())
    .bind(subject)
    .execute(conn)
    .await?;
    Ok(())
}

/// A person sends the draft as it is: `seen` is the draft they saw, `text` is what they send. Takes the draft, so that only
/// one of two people sends it. Call it in the transaction that stores the message, after the conversation is locked.
///
/// A client that sends the same request again finds no draft any more. Look for the message with its key first.
///
/// # Errors
///
/// [`ReplyError::DraftChanged`] when the draft, or the text, is another one by now, or a database error.
pub async fn take_draft(
    conn: &mut PgConnection,
    scope: ScopeId,
    subject: Uuid,
    seen: &str,
    text: &str,
) -> Result<(), ReplyError> {
    let state = lock(&mut *conn, scope, subject).await?;
    if !is_current_draft(state.draft.as_deref(), seen, text) {
        return Err(ReplyError::DraftChanged);
    }
    clear_draft(conn, scope, subject).await
}

/// What the conversations of an account do that have no mode of their own. `None`: nobody has said, so nothing.
///
/// # Errors
///
/// A database error.
pub async fn account_mode(
    conn: &mut PgConnection,
    scope: ScopeId,
    account: Uuid,
) -> Result<Option<Mode>, ReplyError> {
    let mode: Option<String> = sqlx::query_scalar(
        "SELECT mode FROM ai_reply.accounts WHERE scope_id = $1 AND account_id = $2",
    )
    .bind(scope.as_uuid())
    .bind(account)
    .fetch_optional(conn)
    .await?;
    Ok(mode_of(mode.as_deref().unwrap_or(INHERIT))?)
}

/// The same for an answer that depends on it: nobody changes it until the end of the transaction.
pub(crate) async fn held_account_mode(
    conn: &mut PgConnection,
    scope: ScopeId,
    account: Uuid,
) -> Result<Option<Mode>, sqlx::Error> {
    let mode: Option<String> = sqlx::query_scalar(
        "SELECT mode FROM ai_reply.accounts WHERE scope_id = $1 AND account_id = $2 FOR SHARE",
    )
    .bind(scope.as_uuid())
    .bind(account)
    .fetch_optional(conn)
    .await?;
    mode_of(mode.as_deref().unwrap_or(INHERIT))
}

/// Says what the conversations of an account do that have no mode of their own. Waits for answers that are on their way
/// out; after its transaction none goes out that it does not allow.
///
/// # Errors
///
/// A database error.
pub async fn set_account_mode(
    conn: &mut PgConnection,
    scope: ScopeId,
    account: Uuid,
    mode: Mode,
) -> Result<(), ReplyError> {
    sqlx::query(
        "INSERT INTO ai_reply.accounts (scope_id, account_id, mode) VALUES ($1, $2, $3)
         ON CONFLICT (scope_id, account_id) DO UPDATE SET mode = $3, updated_at = now()",
    )
    .bind(scope.as_uuid())
    .bind(account)
    .bind(mode.as_str())
    .execute(conn)
    .await?;
    Ok(())
}

/// Deletes what is known of these conversations, drafts included, when they are deleted. Returns of how many.
///
/// # Errors
///
/// A database error.
pub async fn forget(
    conn: &mut PgConnection,
    scope: ScopeId,
    subjects: &[Uuid],
) -> Result<u64, ReplyError> {
    let gone = sqlx::query(
        "DELETE FROM ai_reply.conversations WHERE scope_id = $1 AND subject_id = ANY ($2)",
    );
    let gone = gone.bind(scope.as_uuid()).bind(subjects).execute(conn);
    Ok(gone.await?.rows_affected())
}

/// Deletes the mode of an account, when that is deleted.
///
/// # Errors
///
/// A database error.
pub async fn forget_account(
    conn: &mut PgConnection,
    scope: ScopeId,
    account: Uuid,
) -> Result<(), ReplyError> {
    let gone = sqlx::query("DELETE FROM ai_reply.accounts WHERE scope_id = $1 AND account_id = $2");
    let gone = gone.bind(scope.as_uuid()).bind(account);
    gone.execute(conn).await?;
    Ok(())
}
