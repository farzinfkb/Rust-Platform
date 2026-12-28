//! One line per call with a key.

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kit_db::sqlx::{self, FromRow, PgConnection, PgPool, Row as _, postgres::PgRow};
use kit_db::{Batched, Batches, Redacted, Uuid, delete_older_than, new_id};
use ports::PortError;
use ports::audit::{self, AuditCursor, AuditEntry, AuditFilter, AuditSource, SqlSource, summary};
use ports::tenancy::ScopeId;
use serde_json::{Value, json};

use crate::AccessKeys;
use crate::keys::{MAX_PAGE, Surface};

/// Days a line is kept, and an ended key after its last line.
pub const RETENTION_DAYS: u16 = 90;
const RETENTION: Duration = Duration::from_secs(RETENTION_DAYS as u64 * 86_400);
/// The sizes of the columns.
const ACTION_CHARS: usize = 200;
const TARGET_CHARS: usize = 200;
const CODE_CHARS: usize = 100;
const IP_CHARS: usize = 64;

/// How a call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// It did what was asked.
    Ok,
    /// It showed what it would do and changed nothing.
    Preview,
    /// It failed.
    Error,
    /// The key may not do this.
    Denied,
    /// There were too many calls.
    RateLimited,
    /// The key does not work.
    AuthFailed,
}

impl Outcome {
    const ALL: [Self; 6] = [
        Self::Ok,
        Self::Preview,
        Self::Error,
        Self::Denied,
        Self::RateLimited,
        Self::AuthFailed,
    ];

    /// The stored name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Preview => "preview",
            Self::Error => "error",
            Self::Denied => "denied",
            Self::RateLimited => "rate_limited",
            Self::AuthFailed => "auth_failed",
        }
    }
}

/// A line to write.
pub(crate) struct Line {
    pub(crate) workspace: ScopeId,
    pub(crate) key: Uuid,
    pub(crate) actor: Uuid,
    pub(crate) surface: Surface,
    pub(crate) action: String,
    pub(crate) outcome: Outcome,
    pub(crate) error_code: Option<String>,
    pub(crate) status: Option<u16>,
    pub(crate) args: Option<Value>,
    pub(crate) before: Option<Value>,
    pub(crate) target_id: Option<String>,
    pub(crate) took: Duration,
    pub(crate) ip: String,
}

/// A line as it is read.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct Call {
    /// Its id. A later line has a greater one.
    pub id: Uuid,
    /// The key.
    pub key: Uuid,
    /// Who made the key.
    pub actor: Uuid,
    /// Where it was used.
    pub surface: Surface,
    /// Method and route, or what the handler said.
    pub action: String,
    /// How it ended.
    pub outcome: Outcome,
    /// The code of the error.
    pub error_code: Option<String>,
    /// The HTTP status. `None`: the caller hung up first.
    pub status: Option<i16>,
    /// What was asked, without secrets.
    pub args: Option<Value>,
    /// What was there before, without secrets.
    pub before: Option<Value>,
    /// What it was done to.
    pub target_id: Option<String>,
    /// How long it took.
    pub duration_ms: i32,
    /// The address of the caller.
    pub ip: Option<String>,
    /// When it ended.
    pub at: DateTime<Utc>,
}

/// Without what was asked, which can be personal data, and the address.
impl std::fmt::Debug for Call {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Call")
            .field("id", &self.id)
            .field("key", &self.key)
            .field("action", &self.action)
            .field("outcome", &self.outcome)
            .field("error_code", &self.error_code)
            .finish_non_exhaustive()
    }
}

impl FromRow<'_, PgRow> for Call {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        let outcome: String = row.try_get("outcome")?;
        let surface: String = row.try_get("surface")?;
        Ok(Self {
            id: row.try_get("id")?,
            key: row.try_get("key_id")?,
            actor: row.try_get("actor_id")?,
            surface: Surface::parse(&surface)?,
            action: row.try_get("action")?,
            outcome: Outcome::ALL
                .into_iter()
                .find(|known| known.as_str() == outcome)
                .ok_or_else(|| sqlx::Error::Decode("unknown outcome of a call".into()))?,
            error_code: row.try_get("error_code")?,
            status: row.try_get("status")?,
            args: row.try_get("args")?,
            before: row.try_get("before")?,
            target_id: row.try_get("target_id")?,
            duration_ms: row.try_get("duration_ms")?,
            ip: row.try_get("ip")?,
            at: row.try_get("at")?,
        })
    }
}

/// Text as a column takes it: no NUL, and not longer than it.
fn fit(text: &str, chars: usize) -> String {
    text.chars().filter(|c| *c != '\0').take(chars).collect()
}

/// An action as its column takes it.
pub(crate) fn fit_action(action: &str) -> String {
    fit(action, ACTION_CHARS)
}

impl AccessKeys {
    /// Writes a line, if need be without what was asked. A failure is reported to the operator only: the call is over.
    pub(crate) async fn write(&self, pool: &PgPool, line: &Line) {
        let clean = |value: &Option<Value>| value.as_ref().map(|v| self.policy.format.redact(v));
        let (args, before) = (clean(&line.args), clean(&line.before));
        let Err(first) = insert(pool, line, args, before).await else {
            return;
        };
        tracing::warn!(key = %line.key, error = %Redacted(&first), "a call with a key could not be logged in full");
        let unloggable = Some(json!({"unloggable": true}));
        if let Err(error) = insert(pool, line, unloggable, None).await {
            tracing::error!(key = %line.key, error = %Redacted(&error), "a call with a key was not logged");
        }
    }

    /// What a key did, the newest first, at most [`MAX_PAGE`] lines. `before` is the id of the last one of the page
    /// before. The caller has checked that the reader may see it.
    ///
    /// # Errors
    ///
    /// The database failed.
    pub async fn calls(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        key: Uuid,
        before: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<Call>, sqlx::Error> {
        sqlx::query_as(
            "SELECT id, key_id, actor_id, surface, action, outcome, error_code, status, args, before,
                    target_id, duration_ms, ip, at
               FROM access_keys.calls
              WHERE key_id = $1 AND workspace_id = $2 AND ($3::uuid IS NULL OR id < $3)
              ORDER BY id DESC LIMIT $4",
        )
        .bind(key)
        .bind(workspace.as_uuid())
        .bind(before)
        .bind(limit.clamp(1, MAX_PAGE))
        .fetch_all(conn)
        .await
    }

    /// Forgets what was asked about something and what was there before, when that is erased. The lines stay.
    ///
    /// # Errors
    ///
    /// The database failed.
    pub async fn erase_target(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        target_id: &str,
    ) -> Result<u64, sqlx::Error> {
        let done = sqlx::query(
            "UPDATE access_keys.calls SET args = NULL, before = NULL
              WHERE workspace_id = $1 AND target_id = $2",
        )
        .bind(workspace.as_uuid())
        .bind(fit(target_id, TARGET_CHARS))
        .execute(conn)
        .await?;
        Ok(done.rows_affected())
    }
}

async fn insert(
    pool: &PgPool,
    line: &Line,
    args: Option<Value>,
    before: Option<Value>,
) -> Result<(), sqlx::Error> {
    // The lock waits for a deletion of the creator's account that is under way: after it no address is kept.
    sqlx::query(
        "WITH key AS (SELECT creator_gone FROM access_keys.keys WHERE id = $3 FOR SHARE)
         INSERT INTO access_keys.calls
                (id, workspace_id, key_id, actor_id, surface, action, outcome, error_code, status,
                 args, before, target_id, duration_ms, ip)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13,
                 (SELECT $14::text FROM key WHERE NOT creator_gone))",
    )
    .bind(new_id())
    .bind(line.workspace.as_uuid())
    .bind(line.key)
    .bind(line.actor)
    .bind(line.surface.as_str())
    .bind(fit_action(&line.action))
    .bind(line.outcome.as_str())
    .bind(line.error_code.as_deref().map(|code| fit(code, CODE_CHARS)))
    .bind(line.status.and_then(|status| i16::try_from(status).ok()))
    .bind(args)
    .bind(before)
    .bind(line.target_id.as_deref().map(|id| fit(id, TARGET_CHARS)))
    .bind(i32::try_from(line.took.as_millis()).unwrap_or(i32::MAX))
    .bind(fit(&line.ip, IP_CHARS))
    .execute(pool)
    .await?;
    Ok(())
}

/// What [`sweep`] deleted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Swept {
    /// Old lines.
    pub calls: Batched,
    /// Keys that ended long ago and have no line left.
    pub keys: Batched,
}

/// Deletes what is older than [`RETENTION_DAYS`]. The application calls it once a day.
///
/// # Errors
///
/// The database failed. What was deleted before stays deleted.
pub async fn sweep(pool: &PgPool, batches: Batches) -> Result<Swept, sqlx::Error> {
    let calls = delete_older_than(pool, "access_keys.calls", "at", RETENTION, batches).await?;
    let sql = "DELETE FROM access_keys.keys WHERE id = ANY (ARRAY(
                   SELECT k.id FROM access_keys.keys k
                    WHERE LEAST(k.revoked_at, k.expires_at) < now() - make_interval(days => $1)
                      AND NOT EXISTS (SELECT 1 FROM access_keys.calls c WHERE c.key_id = k.id)
                    ORDER BY LEAST(k.revoked_at, k.expires_at) LIMIT $2 FOR UPDATE SKIP LOCKED))";
    let keys = batches
        .run(|limit| {
            let step = sqlx::query(sql)
                .bind(i32::from(RETENTION_DAYS))
                .bind(limit)
                .execute(pool);
            async { Ok::<_, sqlx::Error>(step.await?.rows_affected()) }
        })
        .await?;
    Ok(Swept { calls, keys })
}

fn summarize(_action: &str, meta: &Value) -> String {
    summary::facts(meta, &["outcome", "status", "error_code"])
}

const SOURCES: &[SqlSource] = &[SqlSource {
    source: "access_keys",
    inner_sql: "SELECT id, at, actor_id AS actor, 'access_keys.' || surface AS action, 'access_key' AS object_kind, \
                key_id AS object_id, jsonb_build_object('outcome', outcome, 'status', status, \
                'error_code', error_code) AS meta FROM access_keys.calls",
    kinds: &["access_key"],
    summarize,
}];

#[async_trait]
impl AuditSource for AccessKeys {
    fn source(&self) -> &'static str {
        "access_keys"
    }

    fn sql_sources(&self) -> &'static [SqlSource] {
        SOURCES
    }

    async fn entries(
        &self,
        conn: &mut PgConnection,
        filter: &AuditFilter,
        after: Option<&AuditCursor>,
        limit: i64,
    ) -> Result<Vec<AuditEntry>, PortError> {
        audit::run_all(SOURCES, conn, filter, after, limit).await
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_kinds_written_in_the_sql_are_listed() {
        for source in super::SOURCES {
            assert_eq!(source.literal_kinds(), source.kinds);
        }
    }
}
