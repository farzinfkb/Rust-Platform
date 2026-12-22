//! Per-staff saved list filters.
//!
//! A filter is a name plus the panel's query params for one list. The server never interprets the
//! query: it only checks its shape (flat `{key: string | [string]}`, key pattern, 4 KB) so a stored
//! filter can be replayed by the panel as the list's query string.
//!
//! Visibility: the owner always sees and edits their own. A `shared` filter is also listed for
//! other staff holding the list's view permission, read-only; to anyone else it is a 404.

use std::collections::BTreeMap;

use axum::{
    Json,
    extract::{FromRef, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody, Path, Query};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::Settings;
use crate::util::{Caller, db_err, staff_names};

/// Filters one person may keep per list.
pub(crate) const MAX_PER_LIST: i64 = 50;
const MAX_NAME_CHARS: usize = 60;
const MAX_QUERY_BYTES: usize = 4096;
const MAX_KEY_CHARS: usize = 40;

/// A list a filter can belong to: a key of the app's [`SavedLists`] registry.
///
/// Documented as the component `SavedList` (a string); an app that registers its lists with
/// `Api::key_component` turns it into a closed enum of the registered keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct SavedList(pub &'static str);

impl JsonSchema for SavedList {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SavedList".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "description": "The lists a filter can belong to.",
            "type": "string"
        })
    }
}

/// What the app registers per list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedListMeta {
    /// The permission that lets staff open the list (and so see shared filters of it).
    pub view_permission: &'static str,
}

/// The lists saved filters may belong to, filled by the app at startup.
pub type SavedLists = kit_api::KeyRegistry<SavedListMeta>;

impl SavedListMeta {
    /// An empty registry under the component name `SavedList`.
    #[must_use]
    pub fn registry() -> SavedLists {
        kit_api::KeyRegistry::new("SavedList")
    }
}

/// One query param value: a string, or a list of strings for repeated params.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum FilterValue {
    /// A single value of the parameter.
    One(String),
    /// The values of a repeated parameter.
    Many(Vec<String>),
}

/// A saved list filter.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SavedFilter {
    /// Id of the filter.
    pub id: Uuid,
    /// The list the filter applies to.
    pub list: SavedList,
    /// Name chosen by the owner.
    pub name: String,
    /// The list's query params, replayed by the panel. Keys match `^[a-z_]{1,40}$`.
    pub query: BTreeMap<String, FilterValue>,
    /// Visible to other staff who may view the list (read-only for them).
    pub shared: bool,
    /// The caller owns it (and so may edit or delete it).
    pub mine: bool,
    /// User who owns the filter.
    pub owner_id: Uuid,
    /// The owner's display name when the staff directory is wired in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_name: Option<String>,
    /// When the filter was saved.
    pub created_at: DateTime<Utc>,
    /// When the filter was last changed.
    pub updated_at: DateTime<Utc>,
}

/// A new saved filter. The owner is the caller.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SavedFilterCreate {
    /// Key of a list the application registers, for example `orders`.
    pub list: String,
    /// 1 to 60 characters, unique among your filters of this list (case-insensitive).
    pub name: String,
    /// A flat object of at most 4 KB: `{key: string | [string]}`, keys `^[a-z_]{1,40}$`.
    #[schemars(with = "BTreeMap<String, FilterValue>")]
    pub query: Value,
    /// Also show it to other staff who may view the list. Defaults to false.
    #[serde(default)]
    pub shared: bool,
}

/// A partial update: what is left out stays. The list never changes.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SavedFilterUpdate {
    /// New name, with the same rules as when creating.
    pub name: Option<String>,
    /// New query parameters, replacing the stored ones as a whole.
    #[schemars(with = "Option<BTreeMap<String, FilterValue>>")]
    pub query: Option<Value>,
    /// Whether other staff who may view the list see the filter.
    pub shared: Option<bool>,
}

/// Which saved filters to list.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SavedFilterQuery {
    /// Required: key of a list the application registers, for example `orders`.
    pub list: Option<String>,
}

// ------------------------------------------------------------------ validation

fn list_from(lists: &SavedLists, raw: Option<&str>) -> Result<SavedList, ApiError> {
    match raw {
        None => Err(ApiError::validation().field("list", "setting_required")),
        Some(s) => lists
            .key(s)
            .map(SavedList)
            .ok_or_else(|| ApiError::validation().field("list", "saved_filter_list_invalid")),
    }
}

fn require_view(lists: &SavedLists, caller: &Caller, list: SavedList) -> Result<(), ApiError> {
    if lists
        .get(list.0)
        .is_some_and(|m| caller.has(m.view_permission))
    {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "permission_denied",
            "Not allowed",
        ))
    }
}

fn clean_name(raw: &str) -> Result<String, ApiError> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(ApiError::validation().field("name", "setting_required"));
    }
    if name.chars().any(char::is_control) {
        return Err(ApiError::validation().field("name", "setting_invalid"));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(ApiError::validation().field("name", "setting_too_long"));
    }
    Ok(name.to_owned())
}

fn key_ok(k: &str) -> bool {
    (1..=MAX_KEY_CHARS).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

/// Checks the query's shape and returns it in the typed form.
fn clean_query(v: &Value) -> Result<BTreeMap<String, FilterValue>, ApiError> {
    let bad = || ApiError::validation().field("query", "saved_filter_query_invalid");
    let obj = v.as_object().ok_or_else(bad)?;
    let size = serde_json::to_string(v).map_err(|_| bad())?.len();
    if size > MAX_QUERY_BYTES {
        return Err(ApiError::validation().field("query", "saved_filter_query_too_large"));
    }
    let mut out = BTreeMap::new();
    for (k, val) in obj {
        if !key_ok(k) {
            return Err(bad());
        }
        // JSON allows NUL in a string, jsonb does not.
        let nul = |v: &Value| v.as_str().is_some_and(|s| s.contains('\0'));
        if nul(val) || val.as_array().is_some_and(|items| items.iter().any(nul)) {
            return Err(ApiError::validation().field("query", "field_invalid"));
        }
        let fv = match val {
            Value::String(s) => FilterValue::One(s.clone()),
            Value::Array(items) => FilterValue::Many(
                items
                    .iter()
                    .map(|i| i.as_str().map(str::to_owned).ok_or_else(bad))
                    .collect::<Result<_, _>>()?,
            ),
            _ => return Err(bad()),
        };
        out.insert(k.clone(), fv);
    }
    Ok(out)
}

fn name_taken(e: sqlx::Error) -> ApiError {
    if let sqlx::Error::Database(d) = &e
        && d.is_unique_violation()
    {
        return ApiError::new(
            StatusCode::CONFLICT,
            "saved_filter_name_taken",
            "saved_filter_name_taken",
        );
    }
    db_err(e)
}

// ------------------------------------------------------------------ rows

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    owner_id: Uuid,
    list: String,
    name: String,
    query: Value,
    shared: bool,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

const COLS: &str = "id, owner_id, list, name, query, shared, created_at, updated_at";

impl Row {
    fn view(
        self,
        lists: &SavedLists,
        me: Uuid,
        names: &std::collections::HashMap<Uuid, String>,
    ) -> Option<SavedFilter> {
        let query: BTreeMap<String, FilterValue> = serde_json::from_value(self.query).ok()?;
        Some(SavedFilter {
            id: self.id,
            list: SavedList(lists.key(&self.list)?),
            name: self.name,
            query,
            shared: self.shared,
            mine: self.owner_id == me,
            owner_id: self.owner_id,
            owner_name: names.get(&self.owner_id).cloned(),
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

/// Filters one answer lists at most (the caller's own come first).
const MAX_LISTED: i64 = 1_000;

/// The answer to a write, built on the write's own transaction: once it is committed nothing may
/// fail any more.
async fn one_view<C>(
    s: &Settings<C>,
    conn: &mut PgConnection,
    row: Row,
    me: Uuid,
) -> Result<SavedFilter, ApiError> {
    let names = staff_names(s, conn, vec![row.owner_id]).await;
    row.view(s.lists(), me, &names)
        .ok_or_else(ApiError::internal)
}

// ------------------------------------------------------------------ handlers

pub(crate) async fn list<S, C>(
    State(state): State<S>,
    caller: Caller,
    Query(q): Query<SavedFilterQuery>,
) -> Result<Json<Vec<SavedFilter>>, ApiError>
where
    C: crate::SettingsCatalog,
    Settings<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let s = Settings::<C>::from_ref(&state);
    let me = caller.user()?;
    let list = list_from(s.lists(), q.list.as_deref())?;
    require_view(s.lists(), &caller, list)?;
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM settings.saved_filters
          WHERE list = $1 AND (owner_id = $2 OR shared)
          ORDER BY (owner_id = $2) DESC, lower(name), id LIMIT {MAX_LISTED}"
    )))
    .bind(list.0)
    .bind(me)
    .fetch_all(s.db().pool())
    .await
    .map_err(db_err)?;
    let mut conn = s.db().pool().acquire().await.map_err(db_err)?;
    let names = staff_names(&s, &mut conn, rows.iter().map(|r| r.owner_id).collect()).await;
    drop(conn);
    Ok(Json(
        rows.into_iter()
            .filter_map(|r| r.view(s.lists(), me, &names))
            .collect(),
    ))
}

pub(crate) async fn create<S, C>(
    State(state): State<S>,
    caller: Caller,
    JsonBody(body): JsonBody<SavedFilterCreate>,
) -> Result<(StatusCode, Json<SavedFilter>), ApiError>
where
    C: crate::SettingsCatalog,
    Settings<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let s = Settings::<C>::from_ref(&state);
    let me = caller.user()?;
    let list = list_from(s.lists(), Some(&body.list))?;
    require_view(s.lists(), &caller, list)?;
    let name = clean_name(&body.name)?;
    let query = clean_query(&body.query)?;
    let stored = serde_json::to_value(&query).map_err(|_| ApiError::internal())?;

    let mut tx = s.db().pool().begin().await.map_err(db_err)?;
    // Serialises one person's creations in one list, so the cap holds under concurrent calls.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("settings.saved_filters:{me}:{}", list.0))
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    let have: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM settings.saved_filters WHERE owner_id = $1 AND list = $2",
    )
    .bind(me)
    .bind(list.0)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_err)?;
    if have >= MAX_PER_LIST {
        return Err(ApiError::validation().field("name", "saved_filter_limit"));
    }
    let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO settings.saved_filters (id, owner_id, list, name, query, shared)
         VALUES ($1, $2, $3, $4, $5, $6) RETURNING {COLS}"
    )))
    .bind(kit_db::new_id())
    .bind(me)
    .bind(list.0)
    .bind(&name)
    .bind(&stored)
    .bind(body.shared)
    .fetch_one(&mut *tx)
    .await
    .map_err(name_taken)?;
    let view = one_view(&s, &mut tx, row, me).await?;
    tx.commit().await.map_err(db_err)?;
    Ok((StatusCode::CREATED, Json(view)))
}

pub(crate) async fn update<S, C>(
    State(state): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
    JsonBody(body): JsonBody<SavedFilterUpdate>,
) -> Result<Json<SavedFilter>, ApiError>
where
    C: crate::SettingsCatalog,
    Settings<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let s = Settings::<C>::from_ref(&state);
    let me = caller.user()?;
    // Someone else's filter (shared or not) is a 404: only the owner edits. Locked until the
    // commit: two partial edits at once must not undo each other.
    let mut tx = s.db().pool().begin().await.map_err(db_err)?;
    let current: Row = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM settings.saved_filters WHERE id = $1 AND owner_id = $2 FOR UPDATE"
    )))
    .bind(id)
    .bind(me)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?
    .ok_or_else(ApiError::not_found)?;
    let list = SavedList(
        s.lists()
            .key(&current.list)
            // A list the app no longer has: its filters are not listed either.
            .ok_or_else(ApiError::not_found)?,
    );
    require_view(s.lists(), &caller, list)?;
    let name = match &body.name {
        Some(n) => clean_name(n)?,
        None => current.name.clone(),
    };
    let stored = match &body.query {
        Some(q) => serde_json::to_value(clean_query(q)?).map_err(|_| ApiError::internal())?,
        None => current.query.clone(),
    };
    let shared = body.shared.unwrap_or(current.shared);
    let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "UPDATE settings.saved_filters SET name = $3, query = $4, shared = $5, updated_at = now()
          WHERE id = $1 AND owner_id = $2 RETURNING {COLS}"
    )))
    .bind(id)
    .bind(me)
    .bind(&name)
    .bind(&stored)
    .bind(shared)
    .fetch_optional(&mut *tx)
    .await
    .map_err(name_taken)?
    .ok_or_else(ApiError::not_found)?;
    let view = one_view(&s, &mut tx, row, me).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(Json(view))
}

pub(crate) async fn delete<S, C>(
    State(state): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError>
where
    C: crate::SettingsCatalog,
    Settings<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let s = Settings::<C>::from_ref(&state);
    let me = caller.user()?;
    let n = sqlx::query("DELETE FROM settings.saved_filters WHERE id = $1 AND owner_id = $2")
        .bind(id)
        .bind(me)
        .execute(s.db().pool())
        .await
        .map_err(db_err)?
        .rows_affected();
    if n == 0 {
        return Err(ApiError::not_found());
    }
    Ok(StatusCode::NO_CONTENT)
}

// ------------------------------------------------------------------ examples

fn example_obj() -> Value {
    json!({
        "id": "0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c01",
        "list": "tickets",
        "name": "Open, urgent",
        "query": {"status": ["open", "pending"], "priority": "urgent"},
        "shared": false,
        "mine": true,
        "owner_id": "0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c09",
        "owner_name": "Sara",
        "created_at": "2026-12-15T09:30:00Z",
        "updated_at": "2026-12-15T09:30:00Z"
    })
}

pub(crate) fn example() -> Value {
    example_obj()
}

pub(crate) fn examples() -> Value {
    json!([example_obj()])
}
