//! Staff endpoints: read all groups (`settings.view`), replace one (`settings.manage`), audit.

use axum::{
    Json,
    extract::{FromRef, Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_api::{Page, PageQuery};
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody};
use serde_json::Value;
use sqlx::PgConnection;

use crate::catalog::GroupDocs;
use crate::core::{load_all, replace_group};
use crate::model::{SiteAuditEntry, SiteAuditQuery};
use crate::util::{Caller, Qs, db_err, etag, if_match, staff_names};
use crate::{Settings, SettingsCatalog};

pub(crate) async fn get_all<S, C>(State(state): State<S>) -> Result<Json<C::Admin>, ApiError>
where
    C: SettingsCatalog,
    Settings<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let s = Settings::<C>::from_ref(&state);
    let mut conn = s.db().pool().acquire().await.map_err(db_err)?;
    let docs = load_all(&mut conn, &s.keys()).await.map_err(db_err)?;
    let docs = named(&s, &mut conn, docs).await;
    Ok(Json(s.catalog().admin(&mut conn, docs).await?))
}

/// Fills `updated_by_name` with one directory lookup for the unique ids.
async fn named<C>(s: &Settings<C>, conn: &mut PgConnection, mut docs: GroupDocs) -> GroupDocs {
    let ids = docs.0.iter().filter_map(|d| d.updated_by).collect();
    let names = staff_names(s, conn, ids).await;
    for d in &mut docs.0 {
        d.updated_by_name = d.updated_by.and_then(|u| names.get(&u).cloned());
    }
    docs
}

pub(crate) async fn put_group<S, C>(
    State(state): State<S>,
    caller: Caller,
    headers: HeaderMap,
    Path(group): Path<String>,
    JsonBody(body): JsonBody<Value>,
) -> Result<Response, ApiError>
where
    C: SettingsCatalog,
    Settings<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let s = Settings::<C>::from_ref(&state);
    let actor = caller.user()?;
    let group = C::parse(&group).ok_or_else(ApiError::not_found)?;
    let key = C::key(group);
    let expected = if_match(&headers)?;

    let mut tx = s.db().pool().begin().await.map_err(db_err)?;
    // Validate before taking the row lock; the version check happens under the lock.
    let next = s.catalog().validate(&mut tx, group, body).await?;
    let replaced = replace_group(&mut tx, key, actor, expected, next, |stored| {
        C::normalize(group, stored)
    })
    .await?;
    let docs = load_all(&mut tx, &s.keys()).await.map_err(db_err)?;
    let docs = named(&s, &mut tx, docs).await;
    let view = s.catalog().admin(&mut tx, docs).await?;
    tx.commit().await.map_err(db_err)?;
    if replaced.changed {
        tracing::info!(actor = %actor, group = key, version = replaced.version, "settings changed");
    }
    let mut resp = (StatusCode::OK, Json(view)).into_response();
    if let Ok(v) = HeaderValue::from_str(&etag(replaced.version)) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    Ok(resp)
}

#[derive(sqlx::FromRow)]
struct AuditRow {
    id: Uuid,
    group_key: String,
    actor_id: Uuid,
    before: Value,
    after: Value,
    at: DateTime<Utc>,
}

pub(crate) async fn audit<S, C>(
    State(state): State<S>,
    Qs(q): Qs<SiteAuditQuery<C::Group>>,
) -> Result<Json<Page<SiteAuditEntry<C::Group>>>, ApiError>
where
    C: SettingsCatalog,
    Settings<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let s = Settings::<C>::from_ref(&state);
    let page = PageQuery {
        page: q.page.page,
        page_size: q.page.page_size,
    };
    let order_by = match q.ordering.as_deref().unwrap_or("-at") {
        "-at" => "at DESC, id DESC",
        "at" => "at ASC, id ASC",
        _ => return Err(ApiError::validation().field("ordering", "setting_invalid")),
    };
    let group = q.group.map(C::key);
    const FILTER: &str =
        "($1::text IS NULL OR group_key = $1) AND ($2::uuid IS NULL OR actor_id = $2)";
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM settings.audit WHERE {FILTER}"
    )))
    .bind(group)
    .bind(q.actor_id)
    .fetch_one(s.db().pool())
    .await
    .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    // `order_by` is picked from the fixed list above, never from user text.
    let rows: Vec<AuditRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id, group_key, actor_id, before, after, at FROM settings.audit
          WHERE {FILTER} ORDER BY {order_by} LIMIT $3 OFFSET $4"
    )))
    .bind(group)
    .bind(q.actor_id)
    .bind(page.limit())
    .bind(page.offset())
    .fetch_all(s.db().pool())
    .await
    .map_err(db_err)?;
    let mut conn = s.db().pool().acquire().await.map_err(db_err)?;
    let names = staff_names(&s, &mut conn, rows.iter().map(|r| r.actor_id).collect()).await;
    drop(conn);
    let results = rows
        .into_iter()
        .filter_map(|r| {
            Some(SiteAuditEntry {
                id: r.id,
                group: C::parse(&r.group_key)?,
                actor_id: r.actor_id,
                actor_name: names.get(&r.actor_id).cloned(),
                before: r.before,
                after: r.after,
                at: r.at,
            })
        })
        .collect();
    Ok(Json(Page::new(results, count)))
}
