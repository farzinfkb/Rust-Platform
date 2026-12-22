//! Storage: loading the groups and replacing one under a row lock with audit and outbox event.
//!
//! A group without a row reads as version 1 with an empty document; the row is created on the
//! first save. Databases set up before rows became lazy keep their seeded rows.

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_http::ApiError;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::catalog::{GroupDoc, GroupDocs};
use crate::util::{db_err, precondition_failed};

#[derive(sqlx::FromRow)]
struct Row {
    key: String,
    value: Value,
    version: i32,
    updated_at: DateTime<Utc>,
    updated_by: Option<Uuid>,
}

const COLS: &str = "key, value, version, updated_at, updated_by";

fn unsaved(key: &'static str) -> GroupDoc {
    GroupDoc {
        key,
        value: json!({}),
        version: 1,
        updated_at: DateTime::<Utc>::UNIX_EPOCH,
        updated_by: None,
        updated_by_name: None,
    }
}

fn doc(key: &'static str, r: Row) -> GroupDoc {
    GroupDoc {
        key,
        value: r.value,
        version: r.version,
        updated_at: r.updated_at,
        updated_by: r.updated_by,
        updated_by_name: None,
    }
}

/// Every listed group, from one statement (one consistent snapshot).
pub(crate) async fn load_all(
    conn: &mut PgConnection,
    keys: &[&'static str],
) -> Result<GroupDocs, sqlx::Error> {
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM settings.groups"
    )))
    .fetch_all(&mut *conn)
    .await?;
    let mut rows: Vec<Option<Row>> = rows.into_iter().map(Some).collect();
    let docs = keys
        .iter()
        .map(|k| {
            rows.iter_mut()
                .find(|r| r.as_ref().is_some_and(|r| r.key == *k))
                .and_then(Option::take)
                .map_or_else(|| unsaved(k), |r| doc(k, r))
        })
        .collect();
    Ok(GroupDocs(docs))
}

/// One group's document as `T` (`{}` when never saved), on the caller's connection. For apps
/// implementing read ports (`ports::settings`) over their catalog.
///
/// # Errors
/// When the query fails, or [`sqlx::Error::Decode`] when the document does not fit `T`; its text
/// names the group, never a value.
pub async fn read_group<T: DeserializeOwned>(
    conn: &mut PgConnection,
    key: &str,
) -> Result<T, sqlx::Error> {
    let value: Option<Value> =
        sqlx::query_scalar("SELECT value FROM settings.groups WHERE key = $1")
            .bind(key)
            .fetch_optional(&mut *conn)
            .await?;
    serde_json::from_value(value.unwrap_or_else(|| json!({})))
        // serde's own text quotes the offending value.
        .map_err(|_| {
            sqlx::Error::Decode(
                format!("settings group {key}: the stored document does not fit its type").into(),
            )
        })
}

/// The top-level field of `doc` holding a NUL character, which JSON allows and `jsonb` does not.
fn field_with_nul(doc: &Value) -> Option<String> {
    let (field, _) = doc
        .as_object()?
        .iter()
        .find(|(k, v)| k.contains('\0') || has_nul(v))?;
    Some(field.replace('\0', ""))
}

fn has_nul(v: &Value) -> bool {
    match v {
        Value::String(s) => s.contains('\0'),
        Value::Array(items) => items.iter().any(has_nul),
        Value::Object(o) => o.iter().any(|(k, v)| k.contains('\0') || has_nul(v)),
        _ => false,
    }
}

/// Outcome of [`replace_group`].
pub(crate) struct Replaced {
    /// The group's version after the call.
    pub version: i32,
    /// False when the document equals the stored one (nothing written).
    pub changed: bool,
}

/// Replaces one group inside the caller's transaction: creates the row if missing, locks it,
/// checks the version (412 when stale), refuses text Postgres cannot store (422), writes the new
/// document, bumps the version, adds the audit row and queues `settings.changed`. An identical
/// document is a no-op.
pub(crate) async fn replace_group(
    conn: &mut PgConnection,
    key: &'static str,
    actor: Uuid,
    expected_version: i32,
    after: Value,
    normalize: impl FnOnce(Value) -> Result<Value, ApiError>,
) -> Result<Replaced, ApiError> {
    if let Some(field) = field_with_nul(&after) {
        return Err(ApiError::validation().field(field, "field_invalid"));
    }
    // To have a row to lock. Its time is that of a group never saved: this save may be a no-op.
    sqlx::query(
        "INSERT INTO settings.groups (key, updated_at) VALUES ($1, 'epoch') ON CONFLICT DO NOTHING",
    )
    .bind(key)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    let current: Row = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM settings.groups WHERE key = $1 FOR UPDATE"
    )))
    .bind(key)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_err)?;
    if current.version != expected_version {
        return Err(precondition_failed());
    }
    // A stored document that no longer fits must stay replaceable: this save is how staff repair
    // it. The history then shows it as it was stored.
    let before = normalize(current.value.clone()).unwrap_or_else(|_| {
        tracing::warn!(
            group = key,
            "settings: replacing a stored document that does not fit its type"
        );
        current.value
    });
    if before == after {
        return Ok(Replaced {
            version: current.version,
            changed: false,
        });
    }
    let version: i32 = sqlx::query_scalar(
        "UPDATE settings.groups
            SET value = $2, version = version + 1, updated_at = now(), updated_by = $3
          WHERE key = $1 RETURNING version",
    )
    .bind(key)
    .bind(&after)
    .bind(actor)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_err)?;
    sqlx::query(
        "INSERT INTO settings.audit (id, group_key, actor_id, before, after)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(kit_db::new_id())
    .bind(key)
    .bind(actor)
    .bind(&before)
    .bind(&after)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    // Group key only: no values, no actor.
    kit_jobs::enqueue(
        &mut *conn,
        kit_jobs::Job::new(crate::CHANGED_EVENT, json!({"group": key}))
            .dedupe_key(format!("{}:{key}:{version}", crate::CHANGED_EVENT)),
    )
    .await
    .map_err(db_err)?;
    Ok(Replaced {
        version,
        changed: true,
    })
}
