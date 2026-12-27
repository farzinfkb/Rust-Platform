//! Staff endpoints for entries and their revisions. `cms.view` reads, `cms.edit` saves drafts,
//! `cms.publish` is required to go live, to leave live, to change an entry that is live, and to
//! give one that has been public another slug.

use axum::{
    Json,
    extract::{FromRef, State},
    response::Response,
};
use chrono::Utc;
use kit_api::{Caller, Page, PageQuery};
use kit_db::{Uuid, like};
use kit_http::{ApiError, JsonBody, Path, Query as Qs, created};
use serde_json::json;

use crate::audit_source::{self, Object};

use crate::Cms;
use crate::core::{check_complete, validate_content};
use crate::model::{
    CreateEntry, EntryDetail, EntryListQuery, EntrySummary, PageOnly, RestoreRequest,
    RevisionDetail, RevisionSummary, Status, StatusRequest, UpdateEntry,
};
use crate::redirects;
use crate::store::{
    self, ENTRY_COLS, EntryRow, LIST_COLS, Origin, check_author, detail, emit_published,
    emit_unpublished, load_entry, lock_entry, save_content,
};
use crate::util::{conflict, db_err};

pub(crate) const PUBLISH: &str = "cms.publish";

#[derive(sqlx::FromRow)]
struct RevisionRow {
    number: i32,
    snapshot: serde_json::Value,
    created_by: Uuid,
    created_at: chrono::DateTime<Utc>,
    restored_from: Option<i32>,
    proposed: bool,
}

fn order_clause(ordering: Option<&str>) -> Result<&'static str, ApiError> {
    Ok(match ordering.unwrap_or("-updated_at") {
        "-updated_at" => "e.updated_at DESC, e.id DESC",
        "updated_at" => "e.updated_at ASC, e.id ASC",
        "-created_at" => "e.created_at DESC, e.id DESC",
        "created_at" => "e.created_at ASC, e.id ASC",
        "title" => "e.title ASC, e.id ASC",
        _ => return Err(ApiError::validation().field("ordering", "field_invalid")),
    })
}

pub(crate) async fn list<S>(
    State(state): State<S>,
    Qs(q): Qs<EntryListQuery>,
) -> Result<Json<Page<EntrySummary>>, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let page = PageQuery {
        page: q.page,
        page_size: q.page_size,
    };
    let order_by = order_clause(q.ordering.as_deref())?;
    let search = q
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(like::contains);
    const FILTER: &str = "($1::text IS NULL OR e.kind = $1)
        AND ($2::text IS NULL OR e.locale = $2)
        AND ($3::text IS NULL OR e.status = $3)
        AND ($4::uuid IS NULL OR e.author_id = $4)
        AND ($5::uuid IS NULL OR e.translation_group = $5)
        AND ($6::text IS NULL OR e.title ILIKE $6 ESCAPE '\\' OR e.slug ILIKE $6 ESCAPE '\\')";
    let kind = q.kind.map(|k| k.as_str());
    let locale = q.locale.map(|l| l.as_str());
    let status = q.status.map(|s| s.as_str());

    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM cms.entries e WHERE {FILTER}"
    )))
    .bind(kind)
    .bind(locale)
    .bind(status)
    .bind(q.author_id)
    .bind(q.translation_group)
    .bind(&search)
    .fetch_one(cms.db().pool())
    .await
    .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    // `order_by` comes from the fixed list above, never from user text.
    let rows: Vec<EntryRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {LIST_COLS} FROM cms.entries e WHERE {FILTER} ORDER BY {order_by} LIMIT $7 OFFSET $8"
    )))
    .bind(kind)
    .bind(locale)
    .bind(status)
    .bind(q.author_id)
    .bind(q.translation_group)
    .bind(&search)
    .bind(page.limit())
    .bind(page.offset())
    .fetch_all(cms.db().pool())
    .await
    .map_err(db_err)?;
    Ok(Json(Page::new(
        rows.iter().map(EntryRow::summary).collect(),
        count,
    )))
}

pub(crate) async fn get<S>(
    State(state): State<S>,
    Path(id): Path<Uuid>,
) -> Result<Json<EntryDetail>, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let mut conn = cms.db().pool().acquire().await.map_err(db_err)?;
    let row = load_entry(&mut conn, id).await?;
    Ok(Json(detail(&mut conn, row).await?))
}

pub(crate) async fn create_entry<S>(
    State(state): State<S>,
    caller: Caller,
    JsonBody(body): JsonBody<CreateEntry>,
) -> Result<Response, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let actor = caller.user()?;
    let content = validate_content(body.kind, &body.content)?;
    let mut tx = cms.db().pool().begin().await.map_err(db_err)?;
    check_author(&mut tx, &content).await?;
    let group = match body.translation_of {
        None => None,
        Some(src) => {
            let found: Option<(Uuid, String)> =
                sqlx::query_as("SELECT translation_group, kind FROM cms.entries WHERE id = $1")
                    .bind(src)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_err)?;
            match found {
                Some((g, k)) if k == body.kind.as_str() => Some(g),
                _ => {
                    return Err(ApiError::validation().field("translation_of", "field_invalid"));
                }
            }
        }
    };
    let row = store::insert_entry(
        &mut tx,
        None,
        body.kind,
        body.locale,
        group,
        &content,
        actor,
    )
    .await?;
    let out = detail(&mut tx, row).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(created(
        &format!("/api/v1/admin/cms/entries/{}", out.id),
        out,
    ))
}

fn stale(row: &EntryRow, version: i32) -> Result<(), ApiError> {
    if row.version == version {
        Ok(())
    } else {
        Err(conflict("version_conflict"))
    }
}

pub(crate) async fn update<S>(
    State(state): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
    JsonBody(body): JsonBody<UpdateEntry>,
) -> Result<Json<EntryDetail>, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let actor = caller.user()?;
    let mut tx = cms.db().pool().begin().await.map_err(db_err)?;
    let old = lock_entry(&mut tx, id).await?;
    if old.status().is_live() {
        caller.require(PUBLISH)?;
    }
    stale(&old, body.version)?;
    let content = validate_content(old.kind(), &body.content)?;
    check_author(&mut tx, &content).await?;
    if old.moves_public_path(&content) {
        caller.require(PUBLISH)?;
    }
    let row = save_content(&mut tx, &old, &content, actor, Origin::Save).await?;
    let out = detail(&mut tx, row).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(Json(out))
}

/// Allowed status moves. Going live (or leaving live) additionally needs `cms.publish`.
fn transition_ok(from: Status, to: Status) -> bool {
    use Status::{Archived, Draft, Published, Scheduled};
    matches!(
        (from, to),
        (Draft, Scheduled | Published | Archived)
            | (Scheduled, Draft | Published | Archived | Scheduled)
            | (Published, Draft | Archived)
            | (Archived, Draft | Published)
    )
}

pub(crate) async fn set_status<S>(
    State(state): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
    JsonBody(body): JsonBody<StatusRequest>,
) -> Result<Json<EntryDetail>, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let actor = caller.user()?;
    let mut tx = cms.db().pool().begin().await.map_err(db_err)?;
    let old = lock_entry(&mut tx, id).await?;
    let (from, to) = (old.status(), body.status);
    if from.is_live() || to.is_live() {
        caller.require(PUBLISH)?;
    }
    stale(&old, body.version)?;
    if !transition_ok(from, to) {
        return Err(conflict("invalid_status_change"));
    }
    let publish_at = if to == Status::Scheduled {
        match body.publish_at {
            None => return Err(ApiError::validation().field("publish_at", "field_required")),
            Some(t) if t <= Utc::now() => {
                return Err(ApiError::validation().field("publish_at", "field_invalid"));
            }
            Some(t) => Some(t),
        }
    } else {
        None
    };
    if to.is_live() {
        check_complete(old.kind(), &old.content())?;
    }
    // Asked once: the time may come while this runs.
    let was_visible = old.visible();
    let row: EntryRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "UPDATE cms.entries e SET status = $2, publish_at = $3,
           published_at = COALESCE(e.published_at,
             CASE WHEN $5 THEN e.publish_at END,
             CASE WHEN $2 = 'published' THEN now() END),
           version = e.version + 1, updated_by = $4, updated_at = now()
         WHERE e.id = $1 RETURNING {ENTRY_COLS}"
    )))
    .bind(id)
    .bind(to.as_str())
    .bind(publish_at)
    .bind(actor)
    .bind(was_visible)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_err)?;
    if row.visible() {
        redirects::clear_from(&mut tx, &row.path(), actor).await?;
    } else if was_visible {
        emit_unpublished(&mut tx, &row).await?;
    }
    emit_published(&mut tx, &row, None).await?;
    let state = |e: &EntryRow| json!({"status": e.status, "publish_at": e.publish_at});
    let (before, after) = (Some(state(&old)), Some(state(&row)));
    audit_source::record(&mut tx, actor, Object::Entry, id, before, after).await?;
    let out = detail(&mut tx, row).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(Json(out))
}

// ------------------------------------------------------------------ revisions

pub(crate) async fn revisions<S>(
    State(state): State<S>,
    Path(id): Path<Uuid>,
    Qs(q): Qs<PageOnly>,
) -> Result<Json<Page<RevisionSummary>>, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let page = PageQuery {
        page: q.page,
        page_size: q.page_size,
    };
    let mut conn = cms.db().pool().acquire().await.map_err(db_err)?;
    load_entry(&mut conn, id).await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM cms.revisions WHERE entry_id = $1")
        .bind(id)
        .fetch_one(&mut *conn)
        .await
        .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let rows: Vec<RevisionRow> = sqlx::query_as(
        "SELECT number, snapshot, created_by, created_at, restored_from, proposed
         FROM cms.revisions
         WHERE entry_id = $1 ORDER BY number DESC LIMIT $2 OFFSET $3",
    )
    .bind(id)
    .bind(page.limit())
    .bind(page.offset())
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let results = rows
        .into_iter()
        .map(|r| {
            let text = |k: &str| r.snapshot[k].as_str().unwrap_or_default().to_owned();
            RevisionSummary {
                number: r.number,
                title: text("title"),
                slug: text("slug"),
                created_by: r.created_by,
                created_at: r.created_at,
                restored_from: r.restored_from,
                proposed: r.proposed,
            }
        })
        .collect();
    Ok(Json(Page::new(results, count)))
}

async fn load_revision(
    conn: &mut sqlx::PgConnection,
    entry: Uuid,
    number: i32,
) -> Result<RevisionDetail, ApiError> {
    let row: Option<RevisionRow> = sqlx::query_as(
        "SELECT number, snapshot, created_by, created_at, restored_from, proposed
         FROM cms.revisions
         WHERE entry_id = $1 AND number = $2",
    )
    .bind(entry)
    .bind(number)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    let r = row.ok_or_else(ApiError::not_found)?;
    let content = serde_json::from_value(r.snapshot).map_err(|e| {
        tracing::error!(error = %e, "cms revision snapshot unreadable");
        ApiError::internal()
    })?;
    Ok(RevisionDetail {
        number,
        created_by: r.created_by,
        created_at: r.created_at,
        restored_from: r.restored_from,
        proposed: r.proposed,
        content,
    })
}

pub(crate) async fn revision<S>(
    State(state): State<S>,
    Path((id, number)): Path<(Uuid, i32)>,
) -> Result<Json<RevisionDetail>, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let mut conn = cms.db().pool().acquire().await.map_err(db_err)?;
    load_entry(&mut conn, id).await?;
    Ok(Json(load_revision(&mut conn, id, number).await?))
}

/// Restores the content of a revision as a new save (a new revision pointing at the old one).
/// Status and publish time stay as they are.
pub(crate) async fn restore<S>(
    State(state): State<S>,
    caller: Caller,
    Path((id, number)): Path<(Uuid, i32)>,
    JsonBody(body): JsonBody<RestoreRequest>,
) -> Result<Json<EntryDetail>, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let actor = caller.user()?;
    let mut tx = cms.db().pool().begin().await.map_err(db_err)?;
    let old = lock_entry(&mut tx, id).await?;
    if old.status().is_live() {
        caller.require(PUBLISH)?;
    }
    let rev = load_revision(&mut tx, id, number).await?;
    stale(&old, body.version)?;
    let mut content = validate_content(old.kind(), &rev.content)?;
    // An author deleted since the snapshot cannot be restored.
    if !store::author_exists(&mut tx, &content).await? {
        content.author_id = None;
    }
    if old.moves_public_path(&content) {
        caller.require(PUBLISH)?;
    }
    let origin = Origin::Restored(rev.number);
    let row = save_content(&mut tx, &old, &content, actor, origin).await?;
    let out = detail(&mut tx, row).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(Json(out))
}
