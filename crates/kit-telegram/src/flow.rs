//! Per-chat flow state (`tg.flow_state`) so multi-step flows survive restarts.
//!
//! A chat has at most one flow, and an expired one reads as absent even before it is pruned. The
//! data may hold secrets the user typed and is never logged.

use std::time::Duration;

use chrono::{DateTime, Utc};
use kit_db::Db;
use serde_json::Value;
use sqlx::FromRow;

/// The step a chat is at in a multi-message dialogue. `data` is owned by the flow's handler and may
/// hold secrets typed by the user: never log it.
#[derive(Clone, PartialEq, FromRow)]
pub struct FlowState {
    /// The chat it belongs to.
    pub chat_id: i64,
    /// Name of the flow, as given to [`Router::flow`](crate::Router::flow).
    pub flow: String,
    /// Where in the flow the chat is; the meaning is the handler's.
    pub step: String,
    /// What the handler keeps between the steps.
    pub data: Value,
    /// After this instant the flow counts as absent.
    pub expires_at: DateTime<Utc>,
}

crate::core::debug_only! {
    FlowState { chat_id, flow, step, expires_at }
}

/// Store of `tg.flow_state`: one active flow per chat, so starting a flow abandons the previous
/// one.
#[derive(Clone)]
pub struct FlowStore {
    db: Db,
}

impl FlowStore {
    /// Over the given database.
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Starts or replaces the chat's flow; it expires after `ttl`.
    pub async fn set(
        &self,
        chat_id: i64,
        flow: &str,
        step: &str,
        data: &Value,
        ttl: Duration,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO tg.flow_state (chat_id, flow, step, data, expires_at)
             VALUES ($1, $2, $3, $4, now() + $5::float8 * interval '1 second')
             ON CONFLICT (chat_id) DO UPDATE
                SET flow = $2, step = $3, data = $4, updated_at = now(),
                    expires_at = now() + $5::float8 * interval '1 second'",
        )
        .bind(chat_id)
        .bind(flow)
        .bind(step)
        .bind(data)
        .bind(ttl.as_secs_f64())
        .execute(self.db.pool())
        .await?;
        Ok(())
    }

    /// Moves the chat's flow to `step` if it is still at `from`, a flow and its step; `false`, with nothing
    /// changed, if it has moved on, ended or expired. It then expires after `ttl`. A `step` equal to the one it
    /// is at tells two callers nothing: only a changed step shows the second that the first was there.
    pub async fn advance(
        &self,
        chat_id: i64,
        from: (&str, &str),
        step: &str,
        data: &Value,
        ttl: Duration,
    ) -> Result<bool, sqlx::Error> {
        Ok(sqlx::query(
            "UPDATE tg.flow_state
                SET step = $4, data = $5, updated_at = now(),
                    expires_at = now() + $6::float8 * interval '1 second'
              WHERE chat_id = $1 AND flow = $2 AND step = $3 AND expires_at > now()",
        )
        .bind(chat_id)
        .bind(from.0)
        .bind(from.1)
        .bind(step)
        .bind(data)
        .bind(ttl.as_secs_f64())
        .execute(self.db.pool())
        .await?
        .rows_affected()
            > 0)
    }

    /// The active (unexpired) flow of the chat.
    pub async fn get(&self, chat_id: i64) -> Result<Option<FlowState>, sqlx::Error> {
        sqlx::query_as(
            "SELECT chat_id, flow, step, data, expires_at FROM tg.flow_state
              WHERE chat_id = $1 AND expires_at > now()",
        )
        .bind(chat_id)
        .fetch_optional(self.db.pool())
        .await
    }

    /// Ends the chat's flow; `false` when there was none.
    pub async fn clear(&self, chat_id: i64) -> Result<bool, sqlx::Error> {
        Ok(sqlx::query("DELETE FROM tg.flow_state WHERE chat_id = $1")
            .bind(chat_id)
            .execute(self.db.pool())
            .await?
            .rows_affected()
            > 0)
    }

    /// Deletes expired rows (already invisible to [`FlowStore::get`]); returns how many. Run by the
    /// app's daily prune.
    pub async fn prune_expired(&self) -> Result<u64, sqlx::Error> {
        Ok(
            sqlx::query("DELETE FROM tg.flow_state WHERE expires_at <= now()")
                .execute(self.db.pool())
                .await?
                .rows_affected(),
        )
    }
}
