//! The feed: public events in the order in which readers can have seen them.

use std::fmt;

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_tenant::ScopeId;
use serde_json::Value;
use sqlx::{Acquire, PgConnection};

use crate::{Events, EventsError};

/// Most events of one page.
pub const MAX_PAGE: i64 = 200;

/// Events that get their place with one statement.
const PLACES: i64 = 5_000;

/// An event as the feed shows it.
#[derive(Clone, PartialEq, sqlx::FromRow)]
#[non_exhaustive]
pub struct FeedEvent {
    /// Its place. The next page begins after it.
    pub seq: i64,
    /// Its id, which a webhook carries as well.
    pub id: Uuid,
    /// What happened.
    pub kind: String,
    /// What it happened to.
    pub subject_id: Option<Uuid>,
    /// What a receiver is told.
    pub data: Value,
    /// When.
    pub created_at: DateTime<Utc>,
}

/// Without the data, which can be about people.
impl fmt::Debug for FeedEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FeedEvent")
            .field("seq", &self.seq)
            .field("id", &self.id)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// A page of the feed.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Feed {
    /// The events, the oldest first.
    pub events: Vec<FeedEvent>,
    /// Where the next page begins.
    pub cursor: i64,
    /// Whether there are more already.
    pub more: bool,
}

impl Events {
    /// The public events of a workspace after a cursor, the oldest first: `limit` of them, 1 to [`MAX_PAGE`].
    ///
    /// Where the connection is in a transaction, commit it before anybody gets the page: the places of its events are
    /// given in there, and after a rollback the cursor is that of a page that never was. Do it soon, for other readers of
    /// the workspace can be waiting.
    ///
    /// Events that are older than they are [kept](Self::keep) are gone without a word.
    ///
    /// # Errors
    ///
    /// A database error, also a serialization error in `REPEATABLE READ`.
    pub async fn read_after(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        cursor: i64,
        limit: i64,
    ) -> Result<Feed, EventsError> {
        let limit = limit.clamp(1, MAX_PAGE);
        // More than a page can show: when not all have a place yet, the page is full.
        place(conn, scope).await?;
        let mut events: Vec<FeedEvent> = sqlx::query_as(
            "SELECT seq, id, kind, subject_id, data, created_at FROM events.events
              WHERE scope_id = $1 AND seq > $2 ORDER BY seq LIMIT $3",
        )
        .bind(scope.as_uuid())
        .bind(cursor)
        .bind(limit + 1)
        .fetch_all(conn)
        .await?;
        let shown = usize::try_from(limit).unwrap_or(usize::MAX);
        let more = events.len() > shown;
        events.truncate(shown);
        Ok(Feed {
            cursor: events.last().map_or(cursor, |last| last.seq),
            events,
            more,
        })
    }

    /// The cursor of somebody who begins to read: after everything that is there. The same goes for its transaction as for
    /// that of [`read_after`](Self::read_after). Where nobody read for days, everything since then gets its place now, so
    /// call it when a program is set up and not in every request.
    ///
    /// # Errors
    ///
    /// As [`read_after`](Self::read_after).
    pub async fn end(&self, conn: &mut PgConnection, scope: ScopeId) -> Result<i64, EventsError> {
        while place(conn, scope).await? == PLACES.unsigned_abs() {}
        let last: Option<i64> = sqlx::query_scalar(
            "SELECT max(seq) FROM events.events WHERE scope_id = $1 AND seq IS NOT NULL",
        )
        .bind(scope.as_uuid())
        .fetch_one(conn)
        .await?;
        Ok(last.unwrap_or(0))
    }
}

/// Until the end of the transaction nobody else gives places in a workspace or deletes its events. Whoever changes several
/// of them takes it first, or two could wait for each other.
pub(crate) async fn lock_feed(conn: &mut PgConnection, scope: ScopeId) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('events.feed:' || $1::text, 0))")
        .bind(scope.as_uuid())
        .execute(conn)
        .await?;
    Ok(())
}

/// Gives committed events their places, in the order of writing, and returns how many.
///
/// One at a time for each workspace and until the end of the transaction. So whoever sees a place sees all before it.
async fn place(conn: &mut PgConnection, scope: ScopeId) -> Result<u64, sqlx::Error> {
    let waiting: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM events.events WHERE scope_id = $1 AND seq IS NULL AND public)",
    )
    .bind(scope.as_uuid())
    .fetch_one(&mut *conn)
    .await?;
    if !waiting {
        return Ok(0);
    }
    // Also where the caller has no transaction: the lock must last until the places are committed.
    let mut tx = conn.begin().await?;
    lock_feed(&mut tx, scope).await?;
    let placed = sqlx::query(
        "UPDATE events.events e SET seq = placed.seq
           FROM (SELECT id, nextval('events.events_seq') AS seq
                   FROM (SELECT id FROM events.events WHERE scope_id = $1 AND seq IS NULL AND public
                          ORDER BY written LIMIT $2) next) placed
          WHERE e.id = placed.id",
    )
    .bind(scope.as_uuid())
    .bind(PLACES)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(placed.rows_affected())
}
