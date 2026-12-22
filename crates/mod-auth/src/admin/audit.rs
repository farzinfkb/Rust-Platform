//! `GET /admin/audit/auth`: the admin change trail (roles.manage or staff.manage).

use axum::{
    Json,
    extract::{FromRef, State},
};
use chrono::{DateTime, Utc};
use kit_api::PageQuery;
use kit_db::Uuid;
use kit_http::{ApiError, Query};
use serde_json::Value;

use super::{
    AdminAuditEntry, AdminAuditPage, AdminAuditQuery, Caller, ROLES_MANAGE, STAFF_MANAGE, no_nul,
};
use crate::{Auth, session::db_err};

type Row = (Uuid, Uuid, String, String, Uuid, Value, DateTime<Utc>);

pub(crate) async fn list<S>(
    State(s): State<S>,
    caller: Caller,
    Query(q): Query<AdminAuditQuery>,
) -> Result<Json<AdminAuditPage>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    caller.require_any(&[ROLES_MANAGE, STAFF_MANAGE])?;
    let auth = Auth::from_ref(&s);
    let page = PageQuery {
        page: q.page,
        page_size: q.page_size,
    };
    no_nul("action", q.action.as_deref().unwrap_or_default())?;
    // Only the filters in use: `$1 IS NULL OR ...` could not use an index once the plan is cached.
    let part = |used: bool, on: &'static str, off: &'static str| if used { on } else { off };
    let filter = [
        part(q.action.is_some(), "action = $1", "$1::text IS NULL"),
        part(q.actor_id.is_some(), "actor_id = $2", "$2::uuid IS NULL"),
        part(q.target_id.is_some(), "target_id = $3", "$3::uuid IS NULL"),
    ]
    .join(" AND ");
    let count: i64 = kit_db::sqlx::query_scalar(kit_db::sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM auth.admin_audit WHERE {filter}"
    )))
    .bind(&q.action)
    .bind(q.actor_id)
    .bind(q.target_id)
    .fetch_one(auth.db().pool())
    .await
    .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let rows: Vec<Row> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(format!(
        "SELECT id, actor_id, action, target_kind, target_id, detail, created_at
           FROM auth.admin_audit WHERE {filter}
          ORDER BY created_at DESC, id DESC LIMIT $4 OFFSET $5"
    )))
    .bind(&q.action)
    .bind(q.actor_id)
    .bind(q.target_id)
    .bind(page.limit())
    .bind(page.offset())
    .fetch_all(auth.db().pool())
    .await
    .map_err(db_err)?;
    let results = rows
        .into_iter()
        .map(
            |(id, actor_id, action, target_kind, target_id, detail, created_at)| AdminAuditEntry {
                id,
                actor_id,
                action,
                target_kind,
                target_id,
                detail,
                created_at,
            },
        )
        .collect();
    Ok(Json(AdminAuditPage { results, count }))
}
