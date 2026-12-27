//! Staff endpoints for redirects. Every write also needs `cms.publish`.

use axum::{
    Json,
    extract::{FromRef, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use kit_api::{Caller, Page, PageQuery};
use kit_db::{Uuid, like};
use kit_http::{ApiError, JsonBody, Path, Query as Qs, created};
use sqlx::PgConnection;

use crate::Cms;
use crate::audit_source::{self, Object};
use crate::entries::PUBLISH;
use crate::model::{RedirectInput, RedirectListQuery, RedirectUpdate, RedirectView};
use crate::redirects::{REDIRECT_COLS, RedirectRow, check_loop, fields, lock_all};
use crate::util::{
    Problems, conflict, db_err, lookup_path, redirect_source, redirect_target, unique_violation,
    valid_path, valid_url,
};

/// Validated, normalized (from, to, status).
fn check_redirect(
    from: &str,
    to: &str,
    status: Option<i32>,
) -> Result<(String, String, i32), ApiError> {
    let mut p = Problems::default();
    let from = redirect_source(from);
    if from.is_empty() {
        p.add("from_path", "field_required");
    } else if !valid_path(&from) {
        p.add("from_path", "field_invalid");
    }
    let to = redirect_target(to);
    if to.is_empty() {
        p.add("to_path", "field_required");
    } else if !valid_url(&to) || lookup_path(&to) == from {
        p.add("to_path", "field_invalid");
    }
    let status = status.unwrap_or(301);
    if !matches!(status, 301 | 302) {
        p.add("status_code", "field_invalid");
    }
    p.done()?;
    Ok((from, to, status))
}

fn redirect_err(e: sqlx::Error) -> ApiError {
    match unique_violation(&e).as_deref() {
        Some("redirects_from_key") => conflict("redirect_exists"),
        _ => db_err(e),
    }
}

/// The redirect as it is, locked until the transaction ends.
async fn lock_redirect(conn: &mut PgConnection, id: Uuid) -> Result<RedirectRow, ApiError> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {REDIRECT_COLS} FROM cms.redirects WHERE id = $1 FOR UPDATE"
    )))
    .bind(id)
    .fetch_optional(conn)
    .await
    .map_err(db_err)?
    .ok_or_else(ApiError::not_found)
}

pub(crate) async fn redirects_list<S>(
    State(state): State<S>,
    Qs(q): Qs<RedirectListQuery>,
) -> Result<Json<Page<RedirectView>>, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let page = PageQuery {
        page: q.page,
        page_size: q.page_size,
    };
    let search = q
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(like::contains);
    const FILTER: &str = "($1::boolean IS NULL OR auto = $1)
        AND ($2::text IS NULL OR from_path ILIKE $2 ESCAPE '\\' OR to_path ILIKE $2 ESCAPE '\\')";
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM cms.redirects WHERE {FILTER}"
    )))
    .bind(q.auto)
    .bind(&search)
    .fetch_one(cms.db().pool())
    .await
    .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let rows: Vec<RedirectRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {REDIRECT_COLS} FROM cms.redirects WHERE {FILTER}
         ORDER BY created_at DESC, id DESC LIMIT $3 OFFSET $4"
    )))
    .bind(q.auto)
    .bind(&search)
    .bind(page.limit())
    .bind(page.offset())
    .fetch_all(cms.db().pool())
    .await
    .map_err(db_err)?;
    Ok(Json(Page::new(
        rows.into_iter().map(Into::into).collect(),
        count,
    )))
}

pub(crate) async fn redirect_get<S>(
    State(state): State<S>,
    Path(id): Path<Uuid>,
) -> Result<Json<RedirectView>, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let row: RedirectRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {REDIRECT_COLS} FROM cms.redirects WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(cms.db().pool())
    .await
    .map_err(db_err)?
    .ok_or_else(ApiError::not_found)?;
    Ok(Json(row.into()))
}

pub(crate) async fn redirect_create<S>(
    State(state): State<S>,
    caller: Caller,
    JsonBody(body): JsonBody<RedirectInput>,
) -> Result<Response, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let actor = caller.user()?;
    caller.require(PUBLISH)?;
    let (from, to, status) = check_redirect(&body.from_path, &body.to_path, body.status_code)?;
    let mut tx = cms.db().pool().begin().await.map_err(db_err)?;
    lock_all(&mut tx).await?;
    check_loop(&mut tx, &from, &to, None).await?;
    let row: RedirectRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO cms.redirects (id, from_path, to_path, status_code, auto)
         VALUES ($1, $2, $3, $4, false) RETURNING {REDIRECT_COLS}"
    )))
    .bind(kit_db::new_id())
    .bind(&from)
    .bind(&to)
    .bind(status)
    .fetch_one(&mut *tx)
    .await
    .map_err(redirect_err)?;
    let after = Some(fields(&row));
    audit_source::record(&mut tx, actor, Object::Redirect, row.id, None, after).await?;
    tx.commit().await.map_err(db_err)?;
    let view = RedirectView::from(row);
    Ok(created(
        &format!("/api/v1/admin/cms/redirects/{}", view.id),
        view,
    ))
}

pub(crate) async fn redirect_update<S>(
    State(state): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
    JsonBody(body): JsonBody<RedirectUpdate>,
) -> Result<Json<RedirectView>, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let actor = caller.user()?;
    caller.require(PUBLISH)?;
    let (from, to, status) = check_redirect(&body.from_path, &body.to_path, body.status_code)?;
    let mut tx = cms.db().pool().begin().await.map_err(db_err)?;
    lock_all(&mut tx).await?;
    let before = lock_redirect(&mut tx, id).await?;
    if before.version != body.version {
        return Err(conflict("version_conflict"));
    }
    check_loop(&mut tx, &from, &to, Some(id)).await?;
    // A hand edit makes the redirect manual: slug changes no longer manage it.
    let row: RedirectRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "UPDATE cms.redirects SET from_path = $2, to_path = $3, status_code = $4, auto = false,
           version = version + 1, updated_at = now()
         WHERE id = $1 RETURNING {REDIRECT_COLS}"
    )))
    .bind(id)
    .bind(&from)
    .bind(&to)
    .bind(status)
    .fetch_one(&mut *tx)
    .await
    .map_err(redirect_err)?;
    let (old, new) = (fields(&before), fields(&row));
    audit_source::record(&mut tx, actor, Object::Redirect, id, Some(old), Some(new)).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(Json(row.into()))
}

pub(crate) async fn redirect_delete<S>(
    State(state): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let actor = caller.user()?;
    caller.require(PUBLISH)?;
    let mut tx = cms.db().pool().begin().await.map_err(db_err)?;
    lock_all(&mut tx).await?;
    let before = lock_redirect(&mut tx, id).await?;
    sqlx::query("DELETE FROM cms.redirects WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    let before = Some(fields(&before));
    audit_source::record(&mut tx, actor, Object::Redirect, id, before, None).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
