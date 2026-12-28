//! Announcing messages.

use kit_db::{Db, Redacted, new_id};
use sqlx::PgConnection;

use crate::core::Message;

/// The Postgres channel of all messages.
pub(crate) const CHANNEL: &str = "kit_realtime";

/// Sends messages in the caller's transaction: they are delivered, in this order, when it commits and never if it does
/// not. Outside a transaction they go at once. Every process with a [`Hub`](crate::Hub) hears them.
///
/// Postgres lets transactions that announce something commit only one after another. Under many small writes use
/// [`send_later`], which keeps the wait out of the write.
///
/// # Errors
///
/// The error of the database, which the transaction does not survive.
pub async fn send(conn: &mut PgConnection, messages: &[Message]) -> Result<(), sqlx::Error> {
    if messages.is_empty() {
        return Ok(());
    }
    let parts: Vec<String> = messages.iter().flat_map(|m| m.parts(new_id())).collect();
    sqlx::query(
        "SELECT pg_notify($1, part)
         FROM unnest($2::text[]) WITH ORDINALITY AS parts (part, n)
         ORDER BY n",
    )
    .bind(CHANNEL)
    .bind(parts)
    .execute(conn)
    .await?;
    Ok(())
}

/// Sends messages about something that is committed, on a task of its own: the caller does not wait for a second
/// connection. If it fails, or the process ends first, nobody hears of it but the log. Those of one call keep their order;
/// those of two calls may not.
///
/// While the pool has no connection to spare, each call waits for one, as long as the pool lets it.
///
/// Not for [`Message::close_user`] and [`Message::close_session`]: those belong into the transaction that takes the right
/// away.
///
/// # Panics
///
/// Outside a Tokio runtime.
pub fn send_later(db: &Db, messages: Vec<Message>) {
    let pool = db.pool().clone();
    tokio::spawn(async move {
        let sent = async { send(&mut *pool.acquire().await?, &messages).await };
        if let Err(e) = sent.await {
            tracing::warn!(error = %Redacted(&e), "live messages not sent");
        }
    });
}
