//! Writes down how an attempt to send or change a message ended.

use std::time::Duration;

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_jobs::enqueue;
use sqlx::{PgConnection, PgPool};
use tokio::time::sleep;

use crate::ConversationError;
use crate::apply::{changed, shorten};
use crate::core::{Attempt, Failure, MessageStatus, Next, Outcome, after};
use crate::deliver::{
    CALL_LIMIT, CHANGE, CLOCK_SLACK, ChangeSink, End, SEND, Task, Work, storable,
};
use crate::event::Change;
use crate::outbound::deliver_job;
use crate::provider::SendError;

/// Tries to write down that a message was sent.
const RECORD_TRIES: u32 = 3;

/// Writes down how an attempt ended. Returns when to try again.
pub(crate) async fn finish(
    pool: &PgPool,
    sink: &dyn ChangeSink,
    work: &Work,
    end: End,
) -> Result<Option<Duration>, ConversationError> {
    let (error, change) = match end {
        End::Sent(external_id) => {
            let external_id = external_id.filter(|id| storable(id));
            record_sent(pool, sink, work, external_id.as_deref()).await?;
            return Ok(None);
        }
        End::Changed => {
            record_change(pool, sink, work).await?;
            return Ok(None);
        }
        End::Failed(why) => {
            close(pool, sink, work, work.unclear, why, None).await?;
            return Ok(None);
        }
        End::Not(error) => (error, !matches!(work.task, Task::Send { .. })),
    };
    let (result, reason) = match error {
        SendError::Refused(reason) => (Outcome::Refused, reason),
        SendError::Later { reason, after } => (Outcome::Later(after), reason),
        SendError::Unclear(reason) => (Outcome::Unclear, reason),
    };
    let attempt = Attempt {
        number: work.number,
        unclear: work.unclear,
        patient: work.patient,
        result,
    };
    let limits = if change { CHANGE } else { SEND };
    match after(attempt, limits, work.can) {
        Next::Fail(why) => {
            let unclear = work.unclear || result == Outcome::Unclear;
            close(pool, sink, work, unclear, why, Some(&reason)).await?;
            Ok(None)
        }
        Next::Again {
            after,
            spent,
            unclear,
        } => {
            postpone(pool, work, after, spent, unclear).await?;
            Ok(Some(after))
        }
    }
}

/// Lets a message wait for its next attempt. Another one can be in front of it now, such as one of which nobody knows
/// whether it arrived.
async fn postpone(
    pool: &PgPool,
    work: &Work,
    after: Duration,
    spent: bool,
    unclear: bool,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    hold(&mut tx, work.conversation).await?;
    sqlx::query(
        "UPDATE conversations.messages
            SET claim = NULL, unclear = $3, attempts = attempts - $4,
                due_at = clock_timestamp() + $5 * interval '1 second',
                remind_at = clock_timestamp() + ($5 + 60) * interval '1 second'
          WHERE id = $1 AND claim = $2",
    )
    .bind(work.id)
    .bind(work.claim)
    .bind(unclear)
    .bind(i32::from(!spent))
    .bind(after.as_secs_f64())
    .execute(&mut *tx)
    .await?;
    // Its own job comes back by itself.
    let first = front(&mut tx, work.conversation).await?;
    if let Some(first) = first.filter(|first| *first != work.id) {
        enqueue(&mut *tx, deliver_job(first)).await?;
    }
    tx.commit().await
}

/// Ends the work on a message without success, if the attempt still has it.
async fn close(
    pool: &PgPool,
    sink: &dyn ChangeSink,
    work: &Work,
    unclear: bool,
    why: Failure,
    reason: Option<&str>,
) -> Result<(), ConversationError> {
    let mut tx = pool.begin().await?;
    hold(&mut tx, work.conversation).await?;
    let held: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM conversations.messages WHERE id = $1 AND claim = $2 FOR UPDATE",
    )
    .bind(work.id)
    .bind(work.claim)
    .fetch_optional(&mut *tx)
    .await?;
    if held.is_none() {
        return Ok(());
    }
    give_up(&mut tx, work.id, work.conversation, unclear, why, reason).await?;
    sink.changed(&mut tx, work.scope, &[Change::MessageUpdated(work.id)])
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Locks a conversation, which comes before its messages.
async fn hold(conn: &mut PgConnection, conversation: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT FROM conversations.conversations WHERE id = $1 FOR UPDATE")
        .bind(conversation)
        .execute(conn)
        .await?;
    Ok(())
}

/// The message that goes next in a conversation.
async fn front(conn: &mut PgConnection, conversation: Uuid) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM conversations.messages WHERE conversation_id = $1 AND status = 'pending'
          ORDER BY claim IS NULL, NOT unclear, queued_at, id LIMIT 1",
    )
    .bind(conversation)
    .fetch_optional(conn)
    .await
}

/// Has the message looked at that goes next in a conversation, now that one is through.
async fn next(conn: &mut PgConnection, conversation: Uuid) -> Result<(), sqlx::Error> {
    if let Some(next) = front(conn, conversation).await? {
        enqueue(conn, deliver_job(next)).await?;
    }
    Ok(())
}

/// A message that was not sent has failed; one that was not changed stays what it was. Either says why.
pub(crate) async fn give_up(
    conn: &mut PgConnection,
    message: Uuid,
    conversation: Uuid,
    unclear: bool,
    why: Failure,
    reason: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE conversations.messages
            SET status = CASE WHEN action IS NULL THEN 'failed' ELSE status END,
                unclear = action IS NULL AND $2, failure = $3, failure_text = $4, action = NULL,
                action_text = NULL, claim = NULL, due_at = NULL, remind_at = NULL, waiting_since = NULL
          WHERE id = $1",
    )
    .bind(message)
    .bind(unclear)
    .bind(why)
    .bind(reason.map(shorten))
    .execute(&mut *conn)
    .await?;
    next(conn, conversation).await
}

/// The message is at the platform: losing that now can send it twice, so a short failure of the database is waited out.
async fn record_sent(
    pool: &PgPool,
    sink: &dyn ChangeSink,
    work: &Work,
    external_id: Option<&str>,
) -> Result<(), ConversationError> {
    let mut tries = 1;
    loop {
        let error = match link(pool, sink, work, external_id).await {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        if tries >= RECORD_TRIES {
            return Err(error);
        }
        tracing::warn!(message = %work.id, %error, "a sent message could not be written down, trying again");
        sleep(Duration::from_millis(300) * tries).await;
        tries += 1;
    }
}

/// What an event told about a sent message before its sender did.
#[derive(sqlx::FromRow)]
struct Echo {
    id: Uuid,
    ours: bool,
    text: Option<String>,
    status: MessageStatus,
    failure: Option<Failure>,
    failure_text: Option<String>,
    edited_at: Option<DateTime<Utc>>,
    deleted_at: Option<DateTime<Utc>>,
}

/// Writes down that a message is at the platform. This asks for no claim: whichever attempt sent it, it is sent.
async fn link(
    pool: &PgPool,
    sink: &dyn ChangeSink,
    work: &Work,
    external_id: Option<&str>,
) -> Result<(), ConversationError> {
    let mut tx = pool.begin().await?;
    hold(&mut tx, work.conversation).await?;
    let changes = settle(&mut tx, work.conversation, work.id, external_id).await?;
    if !changes.is_empty() {
        sink.changed(&mut tx, work.scope, &changes).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Marks a message as sent, in a conversation that the caller holds. The platform tells us about our own messages too,
/// and can be faster than its own answer: then the copy goes, and what it knew stays. Without changes when the message
/// is not open any more.
pub(crate) async fn settle(
    conn: &mut PgConnection,
    conversation: Uuid,
    message: Uuid,
    external_id: Option<&str>,
) -> Result<Vec<Change>, ConversationError> {
    let open: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM conversations.messages
          WHERE id = $1 AND status IN ('pending', 'failed') AND external_id IS NULL FOR UPDATE",
    )
    .bind(message)
    .fetch_optional(&mut *conn)
    .await?;
    if open.is_none() {
        return Ok(Vec::new());
    }
    let echo: Option<Echo> = sqlx::query_as(
        "SELECT id, idempotency_key IS NOT NULL AS ours, text, status, failure, failure_text, edited_at,
                deleted_at
           FROM conversations.messages WHERE conversation_id = $1 AND external_id = $2 FOR UPDATE",
    )
    .bind(conversation)
    .bind(external_id)
    .fetch_optional(&mut *conn)
    .await?;
    // Two messages cannot share an id. This one is sent all the same.
    let taken = echo.as_ref().is_some_and(|echo| echo.ours);
    let echo = echo.filter(|echo| !echo.ours);
    let mut changes = Vec::new();
    if let Some(echo) = &echo {
        sqlx::query("DELETE FROM conversations.messages WHERE id = $1")
            .bind(echo.id)
            .execute(&mut *conn)
            .await?;
        changes.push(Change::MessageRemoved(echo.id));
    }
    let edited = echo.as_ref().filter(|echo| echo.edited_at.is_some());
    sqlx::query(
        "UPDATE conversations.messages
            SET status = $2, external_id = $3, failure = $4, failure_text = $5, edited_at = $6,
                deleted_at = $7, text = CASE WHEN $8 THEN $9 ELSE text END, unclear = false, claim = NULL,
                due_at = NULL, remind_at = NULL, waiting_since = NULL
          WHERE id = $1",
    )
    .bind(message)
    .bind(echo.as_ref().map_or(MessageStatus::Sent, |echo| echo.status))
    .bind(external_id.filter(|_| !taken))
    .bind(echo.as_ref().and_then(|echo| echo.failure))
    .bind(echo.as_ref().and_then(|echo| echo.failure_text.as_deref()))
    .bind(edited.and_then(|echo| echo.edited_at))
    .bind(echo.as_ref().and_then(|echo| echo.deleted_at))
    .bind(edited.is_some())
    .bind(edited.and_then(|echo| echo.text.as_deref()))
    .execute(&mut *conn)
    .await?;
    if echo.is_some() {
        changes.extend(changed(conn, message, conversation).await?);
    } else {
        changes.push(Change::MessageUpdated(message));
    }
    next(conn, conversation).await?;
    Ok(changes)
}

/// The id on the platform of a copy that an event told of, for a message of which nobody knew whether it arrived. It has
/// the same words and kinds of files, and was sent while the attempts ran. A message without words is like any other one
/// without words, so no copy is found for it. Nor is one that can belong to a message with the same words that is on its
/// way right now.
pub(crate) async fn arrived(
    conn: &mut PgConnection,
    message: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT copy.external_id
           FROM conversations.messages own
           JOIN conversations.messages copy ON copy.conversation_id = own.conversation_id
          WHERE own.id = $1 AND copy.sent_at BETWEEN own.tried_since - $2 * interval '1 second'
                                                AND own.tried_at + $3 * interval '1 second'
            AND copy.direction = 'out' AND copy.idempotency_key IS NULL AND copy.external_id IS NOT NULL
            AND copy.text = own.text
            AND jsonb_path_query_array(copy.attachments, '$[*].kind')
                = jsonb_path_query_array(own.attachments, '$[*].kind')
            AND NOT EXISTS (
                SELECT FROM conversations.messages other
                 WHERE other.conversation_id = own.conversation_id AND other.status = 'pending'
                   AND other.claim IS NOT NULL AND other.text = own.text
                   AND copy.sent_at >= other.tried_since - $2 * interval '1 second')
          ORDER BY copy.sent_at, copy.id LIMIT 1",
    )
    .bind(message)
    .bind(CLOCK_SLACK.as_seconds_f64())
    .bind(CALL_LIMIT.as_secs_f64() + CLOCK_SLACK.as_seconds_f64())
    .fetch_optional(conn)
    .await
}

/// The platform has the change: so has the message now. Somebody can have edited it there after us, and the event of that
/// be faster than this: then their words stay. Our edit counts from the second in which the attempt began: many
/// platforms keep whole seconds, and an edit after ours must not look older than it.
async fn record_change(
    pool: &PgPool,
    sink: &dyn ChangeSink,
    work: &Work,
) -> Result<(), ConversationError> {
    let mut tx = pool.begin().await?;
    hold(&mut tx, work.conversation).await?;
    let done = sqlx::query(
        "UPDATE conversations.messages m
            SET text = CASE WHEN ours.last THEN action_text ELSE text END,
                edited_at = CASE WHEN ours.last THEN GREATEST(edited_at, sent_at, ours.at) ELSE edited_at END,
                deleted_at = CASE action WHEN 'delete' THEN COALESCE(deleted_at, now()) ELSE deleted_at END,
                action = NULL, action_text = NULL, unclear = false, claim = NULL, due_at = NULL,
                remind_at = NULL, waiting_since = NULL
           FROM (SELECT id, date_trunc('second', tried_at) AS at,
                        action = 'edit' AND NOT (edited_at IS DISTINCT FROM $3 AND edited_at IS NOT NULL
                            AND edited_at >= date_trunc('second', tried_at)) AS last
                   FROM conversations.messages WHERE id = $1) ours
          WHERE m.id = ours.id AND claim = $2",
    )
    .bind(work.id)
    .bind(work.claim)
    .bind(work.edited_at)
    .execute(&mut *tx)
    .await?;
    if done.rows_affected() == 0 {
        return Ok(());
    }
    let changes = changed(&mut tx, work.id, work.conversation).await?;
    sink.changed(&mut tx, work.scope, &changes).await?;
    tx.commit().await?;
    Ok(())
}
