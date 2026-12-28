//! Writing events and deleting them.

use std::sync::Arc;

use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use ports::events::{DomainEvent, EventConsumer};
use serde_json::Value;
use sqlx::{Acquire, PgConnection, PgPool};

use crate::core::{MAX_DATA_BYTES, without_nul};
use crate::feed::lock_feed;
use crate::{Events, EventsError};

/// Which side of a subject an event tells about and what that is like now: an event for a side that is as the last one
/// said is left out.
#[derive(Debug, Clone, Copy)]
pub struct Change<'a> {
    /// The side, such as `status`: 1 to 100 bytes. Kinds that tell about the same side share it, so that sent, failed
    /// and sent again are three events.
    pub aspect: &'a str,
    /// What it is like, in any form that is equal when it is the same. Only its hash is kept.
    pub now: &'a [u8],
}

impl Events {
    /// Records an event if some consumer wants its kind. Returns its id, or `None` when nobody does.
    ///
    /// Call it in the transaction of the change. An error leaves that transaction unusable: where an event may be lost
    /// rather than the change, call it in a transaction of its own after the commit.
    ///
    /// # Errors
    ///
    /// [`EventsError::UnknownKind`], [`EventsError::TooLarge`], and what a consumer or the database answers.
    pub async fn record(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        kind: &str,
        subject: Option<Uuid>,
        data: Value,
    ) -> Result<Option<Uuid>, EventsError> {
        let wanting = self.wanting(conn, scope, kind).await?;
        if wanting.is_empty() {
            return Ok(None);
        }
        let event = (kind, subject, checked(data)?);
        Ok(Some(self.write(conn, scope, event, &wanting).await?))
    }

    /// As [`record`](Self::record), and also `None` when the last event about this side of the subject said the same.
    ///
    /// Calls for one side of a subject wait for each other's transactions, so a transaction with several takes them in an
    /// order that is always the same. An event that nobody wants is not remembered,
    /// but what it changed is: the first one that somebody wants after it is recorded.
    ///
    /// # Errors
    ///
    /// As [`record`](Self::record).
    pub async fn record_change(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        kind: &str,
        subject: Uuid,
        change: Change<'_>,
        data: Value,
    ) -> Result<Option<Uuid>, EventsError> {
        // Also when nobody wants it: an event that is not committed yet could say what is no longer so.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended(concat_ws(':', 'events.side', $1, $2, $3), 0))")
            .bind(scope.as_uuid())
            .bind(subject)
            .bind(change.aspect)
            .execute(&mut *conn)
            .await?;
        let wanting = self.wanting(conn, scope, kind).await?;
        if wanting.is_empty() {
            // The last event no longer says how it is.
            sqlx::query(
                "DELETE FROM events.fingerprints
                  WHERE scope_id = $1 AND subject_id = $2 AND aspect = $3 AND fingerprint <> sha256($4)",
            )
            .bind(scope.as_uuid())
            .bind(subject)
            .bind(change.aspect)
            .bind(change.now)
            .execute(conn)
            .await?;
            return Ok(None);
        }
        let data = checked(data)?;
        let new = sqlx::query(
            "INSERT INTO events.fingerprints AS f (scope_id, subject_id, aspect, fingerprint)
             VALUES ($1, $2, $3, sha256($4))
             ON CONFLICT (scope_id, subject_id, aspect) DO UPDATE
                SET fingerprint = EXCLUDED.fingerprint, set_at = EXCLUDED.set_at
              WHERE f.fingerprint <> EXCLUDED.fingerprint OR f.set_at <= now() - make_interval(secs => $5)",
        )
        .bind(scope.as_uuid())
        .bind(subject)
        .bind(change.aspect)
        .bind(change.now)
        .bind(self.keep.as_secs_f64())
        .execute(&mut *conn)
        .await?;
        if new.rows_affected() == 0 {
            return Ok(None);
        }
        let event = (kind, Some(subject), data);
        Ok(Some(self.write(conn, scope, event, &wanting).await?))
    }

    /// Deletes what was recorded about a subject, for when its data must go. Returns how many events there were.
    /// Readers of the workspace's feed wait until the transaction ends.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn forget(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        subject: Uuid,
    ) -> Result<u64, sqlx::Error> {
        let mut tx = conn.begin().await?;
        lock_feed(&mut tx, scope).await?;
        sqlx::query("DELETE FROM events.fingerprints WHERE scope_id = $1 AND subject_id = $2")
            .bind(scope.as_uuid())
            .bind(subject)
            .execute(&mut *tx)
            .await?;
        let gone = sqlx::query("DELETE FROM events.events WHERE scope_id = $1 AND subject_id = $2")
            .bind(scope.as_uuid())
            .bind(subject)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(gone.rows_affected())
    }

    /// Deletes at most `limit` events, and as many marks of repeats, that are older than they are
    /// [kept](Self::keep). Returns how many there were. A source for a `kit_jobs::DueSweep`, every hour.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn prune(&self, pool: &PgPool, limit: i64) -> Result<u64, sqlx::Error> {
        let mut gone = 0;
        for old in [
            "DELETE FROM events.events WHERE id = ANY (ARRAY(
                 SELECT id FROM events.events WHERE created_at <= now() - make_interval(secs => $1)
                  ORDER BY created_at LIMIT $2 FOR UPDATE SKIP LOCKED))",
            "DELETE FROM events.fingerprints f
              USING (SELECT scope_id, subject_id, aspect FROM events.fingerprints
                      WHERE set_at <= now() - make_interval(secs => $1)
                      ORDER BY set_at LIMIT $2 FOR UPDATE SKIP LOCKED) old
              WHERE f.scope_id = old.scope_id AND f.subject_id = old.subject_id AND f.aspect = old.aspect",
        ] {
            let done = sqlx::query(old)
                .bind(self.keep.as_secs_f64())
                .bind(limit)
                .execute(pool)
                .await?;
            gone += done.rows_affected();
        }
        Ok(gone)
    }

    /// Deletes at most `limit` events, and as many marks of repeats, of a workspace that goes. Returns how many there
    /// were: call it until that is 0.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn delete_scope(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        limit: i64,
    ) -> Result<u64, sqlx::Error> {
        let mut gone = 0;
        let mut tx = conn.begin().await?;
        lock_feed(&mut tx, scope).await?;
        for rows in [
            "DELETE FROM events.events WHERE id = ANY (ARRAY(
                 SELECT id FROM events.events WHERE scope_id = $1 LIMIT $2))",
            "DELETE FROM events.fingerprints f
              USING (SELECT subject_id, aspect FROM events.fingerprints WHERE scope_id = $1 LIMIT $2) these
              WHERE f.scope_id = $1 AND f.subject_id = these.subject_id AND f.aspect = these.aspect",
        ] {
            let done = sqlx::query(rows)
                .bind(scope.as_uuid())
                .bind(limit)
                .execute(&mut *tx)
                .await?;
            gone += done.rows_affected();
        }
        tx.commit().await?;
        Ok(gone)
    }

    /// The consumers that want this kind now.
    async fn wanting(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        kind: &str,
    ) -> Result<Vec<&Arc<dyn EventConsumer>>, EventsError> {
        self.is_public(kind)?;
        let mut wanting = Vec::new();
        for consumer in &self.consumers {
            let wants = consumer.wants(conn, scope, kind).await;
            if wants.map_err(EventsError::Consumer)? {
                wanting.push(consumer);
            }
        }
        Ok(wanting)
    }

    async fn write(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        (kind, subject, data): (&str, Option<Uuid>, Value),
        wanting: &[&Arc<dyn EventConsumer>],
    ) -> Result<Uuid, EventsError> {
        let (id, public) = (new_id(), self.is_public(kind)?);
        let at = sqlx::query_scalar(
            "INSERT INTO events.events (id, scope_id, kind, public, subject_id, data)
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING created_at",
        )
        .bind(id)
        .bind(scope.as_uuid())
        .bind(kind)
        .bind(public)
        .bind(subject)
        .bind(&data)
        .fetch_one(&mut *conn)
        .await?;
        let mut event = DomainEvent::new(id, kind, data, at);
        event.public = public;
        event.subject = subject;
        for consumer in wanting {
            let told = consumer.recorded(conn, scope, &event).await;
            told.map_err(EventsError::Consumer)?;
        }
        Ok(id)
    }

    fn is_public(&self, kind: &str) -> Result<bool, EventsError> {
        let known = self.types.iter().find(|one| one.kind == kind);
        known
            .map(|one| one.public)
            .ok_or_else(|| EventsError::UnknownKind(kind.to_owned()))
    }
}

/// The data as the database can keep it, if it is not too large.
fn checked(data: Value) -> Result<Value, EventsError> {
    let data = without_nul(data);
    if data.to_string().len() > MAX_DATA_BYTES {
        return Err(EventsError::TooLarge);
    }
    Ok(data)
}
