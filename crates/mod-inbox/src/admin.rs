//! Staff endpoints for broadcasts (`notifications.manage`, checked by the route table).
//! There is no hard delete: a broadcast is switched off with `active = false`, so its read
//! counts and audit trail stay.

use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_api::PageQuery;
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody, Path, Query};
use serde_json::{Value, json};
use sqlx::{FromRow, PgConnection};

use crate::Inbox;
use crate::api::db_err;
use crate::catalog::{InboxCatalog, valid_link};
use crate::model::{
    Broadcast, BroadcastListQuery, BroadcastPage, CreateBroadcast, MAX_BODY, MAX_LINK, MAX_TITLE,
    UpdateBroadcast,
};
use crate::stream::{self, Signal};
use kit_api::Caller;

/// The reads are counted in slots (migration 6), on top of those `b.read_count` held before.
const COLS: &str = "b.id, b.audience, b.title, b.body, b.link, b.active, b.starts_at, b.ends_at,
    b.created_by, b.created_at, b.updated_at,
    (b.read_count + COALESCE((SELECT sum(c.reads) FROM inbox.broadcast_read_counts c
                               WHERE c.broadcast_id = b.id), 0))::bigint AS read_count";

#[derive(FromRow)]
struct Row {
    id: Uuid,
    audience: String,
    title: String,
    body: String,
    link: Option<String>,
    active: bool,
    starts_at: DateTime<Utc>,
    ends_at: Option<DateTime<Utc>>,
    created_by: Uuid,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    read_count: i64,
}

impl Row {
    fn into_view<C: InboxCatalog>(self) -> Result<Broadcast<C::Audience>, ApiError> {
        let audience = C::parse_audience(&self.audience).ok_or_else(|| {
            tracing::error!(broadcast = %self.id, "unknown broadcast audience");
            ApiError::internal()
        })?;
        Ok(Broadcast {
            id: self.id,
            audience,
            title: self.title,
            body: self.body,
            link: self.link,
            active: self.active,
            starts_at: self.starts_at,
            ends_at: self.ends_at,
            created_by: self.created_by,
            created_at: self.created_at,
            updated_at: self.updated_at,
            read_count: self.read_count,
        })
    }
}

/// Collects field problems, then fails once with all of them.
#[derive(Default)]
pub(crate) struct Problems(pub(crate) Vec<(&'static str, &'static str)>);

impl Problems {
    pub(crate) fn done(self) -> Result<(), ApiError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(self
                .0
                .into_iter()
                .fold(ApiError::validation(), |e, (f, c)| e.field(f, c)))
        }
    }

    /// Required plain text of 1..=`max` characters after trimming; control characters other than
    /// line breaks and tabs are refused.
    pub(crate) fn text(&mut self, field: &'static str, s: &str, max: usize) -> String {
        let t = s.trim();
        let n = t.chars().count();
        if n == 0 {
            self.0.push((field, "field_required"));
        } else if n > max {
            self.0.push((field, "field_too_long"));
        } else if t
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            self.0.push((field, "field_invalid"));
        }
        t.to_owned()
    }

    /// A time Postgres can store and the API can print: years 1 to 9999.
    fn year(&mut self, field: &'static str, at: Option<DateTime<Utc>>) {
        if at.is_some_and(|t| !kit_db::report_range::supported_year(&t)) {
            self.0.push((field, "field_invalid"));
        }
    }

    /// An optional link under the catalog's prefix; empty counts as absent.
    fn link(&mut self, prefix: &str, s: Option<&str>) -> Option<String> {
        let t = s.map(str::trim).filter(|t| !t.is_empty())?;
        if t.chars().count() > MAX_LINK {
            self.0.push(("link", "field_too_long"));
        } else if !valid_link(prefix, t) {
            self.0.push(("link", "field_invalid"));
        }
        Some(t.to_owned())
    }
}

async fn audit(
    conn: &mut PgConnection,
    broadcast: Uuid,
    actor: Uuid,
    action: &str,
    meta: Value,
) -> Result<(), ApiError> {
    sqlx::query(
        "INSERT INTO inbox.broadcast_audit (id, broadcast_id, actor_id, action, meta)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(kit_db::new_id())
    .bind(broadcast)
    .bind(actor)
    .bind(action)
    .bind(meta)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

pub(crate) async fn list<S, C: InboxCatalog>(
    State(s): State<S>,
    Query(q): Query<BroadcastListQuery>,
) -> Result<Json<BroadcastPage<C::Audience>>, ApiError>
where
    Inbox<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let w = Inbox::<C>::from_ref(&s);
    let page = PageQuery {
        page: q.page,
        page_size: q.page_size,
    };
    // A broadcast of an audience the app has given up must not take its page down with it.
    let known: Vec<&str> = C::audiences().iter().map(|a| C::audience_key(*a)).collect();
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM inbox.broadcasts
          WHERE ($1::bool IS NULL OR active = $1) AND audience = ANY($2)",
    )
    .bind(q.active)
    .bind(&known)
    .fetch_one(w.db().pool())
    .await
    .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM inbox.broadcasts b
          WHERE ($1::bool IS NULL OR b.active = $1) AND b.audience = ANY($4)
         ORDER BY b.starts_at DESC, b.id DESC LIMIT $2 OFFSET $3"
    )))
    .bind(q.active)
    .bind(page.limit())
    .bind(page.offset())
    .bind(&known)
    .fetch_all(w.db().pool())
    .await
    .map_err(db_err)?;
    let results = rows
        .into_iter()
        .map(Row::into_view::<C>)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(BroadcastPage { results, count }))
}

/// The time as the database keeps it, in microseconds: what is compared must be what is stored.
fn stored(t: DateTime<Utc>) -> DateTime<Utc> {
    chrono::SubsecRound::trunc_subsecs(t, 6)
}

pub(crate) async fn create<S, C: InboxCatalog>(
    State(s): State<S>,
    caller: Caller,
    JsonBody(body): JsonBody<CreateBroadcast<C::Audience>>,
) -> Result<Response, ApiError>
where
    Inbox<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let w = Inbox::<C>::from_ref(&s);
    let actor = caller.user()?;
    let mut p = Problems::default();
    let title = p.text("title", &body.title, MAX_TITLE);
    let text = p.text("body", &body.body, MAX_BODY);
    let link = p.link(C::LINK_PREFIX, body.link.as_deref());
    let starts_at = stored(body.starts_at.unwrap_or_else(Utc::now));
    let ends_at = body.ends_at.map(stored);
    p.year("starts_at", Some(starts_at));
    p.year("ends_at", ends_at);
    if ends_at.is_some_and(|e| e <= starts_at) {
        p.0.push(("ends_at", "field_invalid"));
    }
    p.done()?;
    let mut tx = w.db().pool().begin().await.map_err(db_err)?;
    let id = kit_db::new_id();
    sqlx::query(
        "INSERT INTO inbox.broadcasts
           (id, audience, title, body, link, active, starts_at, ends_at, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(id)
    .bind(C::audience_key(body.audience))
    .bind(&title)
    .bind(&text)
    .bind(&link)
    .bind(body.active.unwrap_or(true))
    .bind(starts_at)
    .bind(ends_at)
    .bind(actor)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    audit(
        &mut tx,
        id,
        actor,
        "create",
        json!({"audience": C::audience_key(body.audience)}),
    )
    .await?;
    let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM inbox.broadcasts b WHERE b.id = $1"
    )))
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_err)?;
    stream::notify(&mut tx, Signal::All).await.map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    let view = row.into_view::<C>()?;
    let mut resp = (StatusCode::CREATED, Json(&view)).into_response();
    if let Ok(v) = HeaderValue::from_str(&format!("/api/v1/admin/notifications/broadcasts/{id}")) {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    Ok(resp)
}

pub(crate) async fn update<S, C: InboxCatalog>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
    JsonBody(body): JsonBody<UpdateBroadcast<C::Audience>>,
) -> Result<Json<Broadcast<C::Audience>>, ApiError>
where
    Inbox<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let w = Inbox::<C>::from_ref(&s);
    let actor = caller.user()?;
    let mut tx = w.db().pool().begin().await.map_err(db_err)?;
    // Not `FOR UPDATE`: storing a read refers to this row and would wait for the edit.
    let cur: Row = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM inbox.broadcasts b WHERE b.id = $1 FOR NO KEY UPDATE OF b"
    )))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?
    .ok_or_else(ApiError::not_found)?;

    let mut p = Problems::default();
    let title = match &body.title {
        Some(t) => p.text("title", t, MAX_TITLE),
        None => cur.title.clone(),
    };
    let text = match &body.body {
        Some(t) => p.text("body", t, MAX_BODY),
        None => cur.body.clone(),
    };
    let link = match &body.link {
        Some(l) => p.link(C::LINK_PREFIX, l.as_deref()),
        None => cur.link.clone(),
    };
    let audience = match body.audience {
        Some(a) => C::audience_key(a).to_owned(),
        None => cur.audience.clone(),
    };
    let active = body.active.unwrap_or(cur.active);
    let ends_at = body.ends_at.map_or(cur.ends_at, |e| e.map(stored));
    p.year("ends_at", ends_at);
    if C::parse_audience(&audience).is_none() {
        // Its audience is gone from the catalog: the answer could not name it.
        p.0.push(("audience", "field_required"));
    }
    if ends_at.is_some_and(|e| e <= cur.starts_at) {
        p.0.push(("ends_at", "field_invalid"));
    }
    p.done()?;
    let changed: Vec<&str> = [
        ("title", title != cur.title),
        ("body", text != cur.body),
        ("link", link != cur.link),
        ("audience", audience != cur.audience),
        ("active", active != cur.active),
        ("ends_at", ends_at != cur.ends_at),
    ]
    .into_iter()
    .filter_map(|(field, differs)| differs.then_some(field))
    .collect();
    if changed.is_empty() {
        // Nothing to record, and no reason to make every open stream count again.
        return Ok(Json(cur.into_view::<C>()?));
    }

    sqlx::query(
        "UPDATE inbox.broadcasts SET audience = $2, title = $3, body = $4, link = $5,
           active = $6, ends_at = $7, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(&audience)
    .bind(&title)
    .bind(&text)
    .bind(&link)
    .bind(active)
    .bind(ends_at)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    // The audit meta names the changed fields only, never their content.
    audit(
        &mut tx,
        id,
        actor,
        if cur.active && !active {
            "deactivate"
        } else {
            "update"
        },
        json!({"fields": changed}),
    )
    .await?;
    let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM inbox.broadcasts b WHERE b.id = $1"
    )))
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_err)?;
    stream::notify(&mut tx, Signal::All).await.map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    Ok(Json(row.into_view::<C>()?))
}
