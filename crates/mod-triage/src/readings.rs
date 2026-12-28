//! What was read out of the conversations, and what people change about it.
//!
//! All functions take the workspace and find nothing of others. Those that write lock the reading before the application
//! touches the conversation; call them first in a transaction that writes both.

use std::fmt;

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_tenant::ScopeId;
use serde::Serialize;
use sqlx::PgConnection;
use sqlx::postgres::PgRow;

use crate::TriageError;
use crate::core::{MAX_NAME, Mood, PrioritySource, TopicSource};

/// Most conversations of one [`list`].
pub const MAX_LIST: usize = 200;

/// What is known of a conversation.
#[derive(Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct Reading {
    /// The conversation.
    pub subject: Uuid,
    /// One line on where it stands.
    pub summary: Option<String>,
    /// A few sentences on all of it.
    pub overview: Option<String>,
    /// How the customer feels.
    pub mood: Option<Mood>,
    /// What the customer wants.
    pub intent: Option<String>,
    /// The category.
    pub category: Option<String>,
    /// How soon a person should look at it, from 0 to 100, as the model says.
    pub score: Option<u8>,
    /// What it is about.
    pub topic: Option<String>,
    /// Who set the topic, or for one without that it has none.
    pub topic_source: Option<TopicSource>,
    /// Only what was written later counts for the topic.
    pub topic_since: Option<DateTime<Utc>>,
    /// The last message that the model has read.
    pub read_message: Option<Uuid>,
    /// When it was last read, by the model or by rules.
    pub read_at: Option<DateTime<Utc>>,
    /// Who set the priority. The priority itself is with the conversation.
    pub priority_source: PrioritySource,
    /// Why it has this priority.
    pub priority_reason: Option<String>,
}

/// Without what the customer said and wants.
impl fmt::Debug for Reading {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reading")
            .field("subject", &self.subject)
            .field("score", &self.score)
            .field("topic_source", &self.topic_source)
            .field("read_message", &self.read_message)
            .field("read_at", &self.read_at)
            .field("priority_source", &self.priority_source)
            .finish_non_exhaustive()
    }
}

impl Reading {
    pub(crate) fn none(subject: Uuid) -> Self {
        Self {
            subject,
            summary: None,
            overview: None,
            mood: None,
            intent: None,
            category: None,
            score: None,
            topic: None,
            topic_source: None,
            topic_since: None,
            read_message: None,
            read_at: None,
            priority_source: PrioritySource::Auto,
            priority_reason: None,
        }
    }

    /// Whether a keyword or the model may still set the topic.
    pub(crate) fn topic_open(&self) -> bool {
        self.topic.is_none() && self.topic_source.is_none()
    }
}

impl sqlx::FromRow<'_, PgRow> for Reading {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        use sqlx::Row as _;
        let name = |column| row.try_get::<Option<String>, _>(column);
        let source = name("priority_source")?.and_then(|source| PrioritySource::parse(&source));
        let score = row.try_get::<Option<i16>, _>("score")?;
        Ok(Self {
            subject: row.try_get("subject_id")?,
            summary: name("summary")?,
            overview: name("overview")?,
            mood: name("mood")?.and_then(|mood| Mood::parse(&mood)),
            intent: name("intent")?,
            category: name("category")?,
            score: score.and_then(|score| u8::try_from(score).ok()),
            topic: name("topic")?,
            topic_source: name("topic_source")?.and_then(|source| TopicSource::parse(&source)),
            topic_since: row.try_get("topic_since")?,
            read_message: row.try_get("read_message_id")?,
            read_at: row.try_get("read_at")?,
            priority_source: source
                .ok_or_else(|| sqlx::Error::Decode("an unknown source of a priority".into()))?,
            priority_reason: name("priority_reason")?,
        })
    }
}

macro_rules! columns {
    () => {
        "subject_id, summary, overview, mood, intent, category, score, topic, topic_source, topic_since,
         read_message_id, read_at, priority_source, priority_reason"
    };
}

/// What is known of a conversation, if anything is.
///
/// # Errors
///
/// A database error.
pub async fn get(
    conn: &mut PgConnection,
    scope: ScopeId,
    subject: Uuid,
) -> Result<Option<Reading>, TriageError> {
    let row = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM triage.readings WHERE scope_id = $1 AND subject_id = $2"
    ));
    Ok(row
        .bind(scope.as_uuid())
        .bind(subject)
        .fetch_optional(conn)
        .await?)
}

/// What is known of these conversations, in no order, for a page of a list. Those of which nothing is known are left out.
///
/// # Errors
///
/// [`TriageError::InvalidField`] for more than [`MAX_LIST`], or a database error.
pub async fn list(
    conn: &mut PgConnection,
    scope: ScopeId,
    subjects: &[Uuid],
) -> Result<Vec<Reading>, TriageError> {
    if subjects.len() > MAX_LIST {
        return Err(TriageError::InvalidField("subjects"));
    }
    let rows = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM triage.readings WHERE scope_id = $1 AND subject_id = ANY ($2) LIMIT $3"
    ));
    Ok(rows
        .bind(scope.as_uuid())
        .bind(subjects)
        .bind(MAX_LIST as i64)
        .fetch_all(conn)
        .await?)
}

/// The reading, locked until the end of the transaction. There is one afterwards.
pub(crate) async fn lock(
    conn: &mut PgConnection,
    scope: ScopeId,
    subject: Uuid,
) -> Result<Reading, sqlx::Error> {
    sqlx::query(
        "INSERT INTO triage.readings (scope_id, subject_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(scope.as_uuid())
    .bind(subject)
    .execute(&mut *conn)
    .await?;
    let row = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM triage.readings WHERE scope_id = $1 AND subject_id = $2 FOR UPDATE"
    ));
    row.bind(scope.as_uuid())
        .bind(subject)
        .fetch_one(conn)
        .await
}

/// Writes all of it. The caller has it [locked](lock).
pub(crate) async fn store(
    conn: &mut PgConnection,
    scope: ScopeId,
    new: &Reading,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE triage.readings
            SET summary = $3, overview = $4, mood = $5, intent = $6, category = $7, score = $8, topic = $9,
                topic_source = $10, topic_since = $11, read_message_id = $12, read_at = $13, priority_source = $14,
                priority_reason = $15, updated_at = now()
          WHERE scope_id = $1 AND subject_id = $2",
    )
    .bind(scope.as_uuid())
    .bind(new.subject)
    .bind(&new.summary)
    .bind(&new.overview)
    .bind(new.mood.map(Mood::as_str))
    .bind(&new.intent)
    .bind(&new.category)
    .bind(new.score.map(i16::from))
    .bind(&new.topic)
    .bind(new.topic_source.map(TopicSource::as_str))
    .bind(new.topic_since)
    .bind(new.read_message)
    .bind(new.read_at)
    .bind(new.priority_source.as_str())
    .bind(&new.priority_reason)
    .execute(conn)
    .await?;
    Ok(())
}

/// A person sets the topic, or says that there is none. Neither keywords nor the model change it then.
///
/// # Errors
///
/// [`TriageError::InvalidField`] for a name that is empty or too long, or a database error.
pub async fn set_topic(
    conn: &mut PgConnection,
    scope: ScopeId,
    subject: Uuid,
    topic: Option<&str>,
) -> Result<(), TriageError> {
    let topic = topic.map(str::trim);
    let bad =
        |name: &str| name.is_empty() || name.contains('\0') || name.chars().count() > MAX_NAME;
    if topic.is_some_and(bad) {
        return Err(TriageError::InvalidField("topic"));
    }
    sqlx::query(
        "INSERT INTO triage.readings (scope_id, subject_id, topic, topic_source) VALUES ($1, $2, $3, 'manual')
         ON CONFLICT (scope_id, subject_id) DO UPDATE SET topic = $3, topic_source = 'manual', updated_at = now()",
    )
    .bind(scope.as_uuid())
    .bind(subject)
    .bind(topic)
    .execute(conn)
    .await?;
    Ok(())
}

/// The topic starts over, whoever set it: only what the customer writes after `at` sets the next one. For a conversation
/// that is closed.
///
/// # Errors
///
/// A database error.
pub async fn restart_topic(
    conn: &mut PgConnection,
    scope: ScopeId,
    subject: Uuid,
    at: DateTime<Utc>,
) -> Result<(), TriageError> {
    sqlx::query(
        "INSERT INTO triage.readings (scope_id, subject_id, topic_since) VALUES ($1, $2, $3)
         ON CONFLICT (scope_id, subject_id)
         DO UPDATE SET topic = NULL, topic_source = NULL, topic_since = $3, updated_at = now()",
    )
    .bind(scope.as_uuid())
    .bind(subject)
    .bind(at)
    .execute(conn)
    .await?;
    Ok(())
}

/// A person has set the priority, which the application stores with the conversation. Nothing else changes it until they
/// [give it back](release_priority).
///
/// # Errors
///
/// A database error.
pub async fn hold_priority(
    conn: &mut PgConnection,
    scope: ScopeId,
    subject: Uuid,
) -> Result<(), TriageError> {
    priority_by(conn, scope, subject, PrioritySource::Manual).await
}

/// Rules and the model set the priority again, from the next message on.
///
/// # Errors
///
/// A database error.
pub async fn release_priority(
    conn: &mut PgConnection,
    scope: ScopeId,
    subject: Uuid,
) -> Result<(), TriageError> {
    priority_by(conn, scope, subject, PrioritySource::Auto).await
}

async fn priority_by(
    conn: &mut PgConnection,
    scope: ScopeId,
    subject: Uuid,
    source: PrioritySource,
) -> Result<(), TriageError> {
    sqlx::query(
        "INSERT INTO triage.readings (scope_id, subject_id, priority_source) VALUES ($1, $2, $3)
         ON CONFLICT (scope_id, subject_id)
         DO UPDATE SET priority_source = $3, priority_reason = NULL, updated_at = now()",
    )
    .bind(scope.as_uuid())
    .bind(subject)
    .bind(source.as_str())
    .execute(conn)
    .await?;
    Ok(())
}

/// Deletes what is known of these conversations, when they are deleted or their customer is erased. Returns of how many.
///
/// Call it before the conversations are deleted, in the same transaction. A triage that reads one of them for the first
/// time just then can still leave something: call it again after the commit where that matters.
///
/// # Errors
///
/// A database error.
pub async fn forget(
    conn: &mut PgConnection,
    scope: ScopeId,
    subjects: &[Uuid],
) -> Result<u64, TriageError> {
    let gone =
        sqlx::query("DELETE FROM triage.readings WHERE scope_id = $1 AND subject_id = ANY ($2)")
            .bind(scope.as_uuid())
            .bind(subjects)
            .execute(conn)
            .await?;
    Ok(gone.rows_affected())
}
