//! Staff endpoints for authors.

use axum::{
    Json,
    extract::{FromRef, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_api::{Caller, Page};
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody, Path, Query as Qs, created};

use serde_json::{Value, json};
use sqlx::PgConnection;

use super::page_of;
use crate::Cms;
use crate::audit_source::{self, Object};
use crate::entries::PUBLISH;
use crate::model::{AuthorInput, AuthorUpdate, AuthorView, PageOnly};
use crate::util::{CmsRules, MAX_BIO, MAX_NAME, Problems, conflict, db_err, unique_violation};

const AUTHOR_COLS: &str = "id, slug, name, bio, avatar_url, version, created_at, updated_at";

#[derive(sqlx::FromRow)]
struct AuthorRow {
    id: Uuid,
    slug: String,
    name: String,
    bio: String,
    avatar_url: Option<String>,
    version: i32,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl From<AuthorRow> for AuthorView {
    fn from(r: AuthorRow) -> Self {
        AuthorView {
            id: r.id,
            slug: r.slug,
            name: r.name,
            bio: r.bio,
            avatar_url: r.avatar_url,
            version: r.version,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

struct AuthorFields {
    slug: String,
    name: String,
    bio: String,
    avatar_url: Option<String>,
}

fn check_author(
    slug: &str,
    name: &str,
    bio: &str,
    avatar: Option<&str>,
) -> Result<AuthorFields, ApiError> {
    let mut p = Problems::default();
    let slug = p.slug("slug", slug);
    let name = p.text("name", name, MAX_NAME);
    let bio = bio.trim().to_owned();
    p.raw("bio", &bio, MAX_BIO);
    let avatar_url = p.opt_url("avatar_url", avatar);
    p.done()?;
    Ok(AuthorFields {
        slug,
        name,
        bio,
        avatar_url,
    })
}

fn author_slug_err(e: sqlx::Error) -> ApiError {
    match unique_violation(&e).as_deref() {
        Some("authors_slug_key") => conflict("slug_taken"),
        _ => db_err(e),
    }
}

fn author_fields(r: &AuthorRow) -> Value {
    json!({"slug": r.slug, "name": r.name, "bio": r.bio, "avatar_url": r.avatar_url})
}

/// The author as they are, locked until the transaction ends.
async fn lock_author(conn: &mut PgConnection, id: Uuid) -> Result<AuthorRow, ApiError> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {AUTHOR_COLS} FROM cms.authors WHERE id = $1 FOR UPDATE"
    )))
    .bind(id)
    .fetch_optional(conn)
    .await
    .map_err(db_err)?
    .ok_or_else(ApiError::not_found)
}

pub(crate) async fn authors_list<S>(
    State(state): State<S>,
    Qs(q): Qs<PageOnly>,
) -> Result<Json<Page<AuthorView>>, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let page = page_of(&q);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM cms.authors")
        .fetch_one(cms.db().pool())
        .await
        .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let rows: Vec<AuthorRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {AUTHOR_COLS} FROM cms.authors ORDER BY name, id LIMIT $1 OFFSET $2"
    )))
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

pub(crate) async fn author_get<S>(
    State(state): State<S>,
    Path(id): Path<Uuid>,
) -> Result<Json<AuthorView>, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let row: AuthorRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {AUTHOR_COLS} FROM cms.authors WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(cms.db().pool())
    .await
    .map_err(db_err)?
    .ok_or_else(ApiError::not_found)?;
    Ok(Json(row.into()))
}

pub(crate) async fn author_create<S>(
    State(state): State<S>,
    caller: Caller,
    JsonBody(body): JsonBody<AuthorInput>,
) -> Result<Response, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let actor = caller.user()?;
    let f = check_author(
        &body.slug,
        &body.name,
        &body.bio,
        body.avatar_url.as_deref(),
    )?;
    let mut tx = cms.db().pool().begin().await.map_err(db_err)?;
    let row: AuthorRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO cms.authors (id, slug, name, bio, avatar_url) VALUES ($1, $2, $3, $4, $5)
         RETURNING {AUTHOR_COLS}"
    )))
    .bind(kit_db::new_id())
    .bind(&f.slug)
    .bind(&f.name)
    .bind(&f.bio)
    .bind(&f.avatar_url)
    .fetch_one(&mut *tx)
    .await
    .map_err(author_slug_err)?;
    let after = Some(author_fields(&row));
    audit_source::record(&mut tx, actor, Object::Author, row.id, None, after).await?;
    tx.commit().await.map_err(db_err)?;
    let view = AuthorView::from(row);
    Ok(created(
        &format!("/api/v1/admin/cms/authors/{}", view.id),
        view,
    ))
}

pub(crate) async fn author_update<S>(
    State(state): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
    JsonBody(body): JsonBody<AuthorUpdate>,
) -> Result<Json<AuthorView>, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let actor = caller.user()?;
    let f = check_author(
        &body.slug,
        &body.name,
        &body.bio,
        body.avatar_url.as_deref(),
    )?;
    let mut tx = cms.db().pool().begin().await.map_err(db_err)?;
    let before = lock_author(&mut tx, id).await?;
    // The name and the picture stand on every article, so this changes live content.
    let live: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM cms.entries
         WHERE author_id = $1 AND status IN ('published', 'scheduled'))",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_err)?;
    if live {
        caller.require(PUBLISH)?;
    }
    if before.version != body.version {
        return Err(conflict("version_conflict"));
    }
    let row: AuthorRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "UPDATE cms.authors SET slug = $2, name = $3, bio = $4, avatar_url = $5,
           version = version + 1, updated_at = now()
         WHERE id = $1 RETURNING {AUTHOR_COLS}"
    )))
    .bind(id)
    .bind(&f.slug)
    .bind(&f.name)
    .bind(&f.bio)
    .bind(&f.avatar_url)
    .fetch_one(&mut *tx)
    .await
    .map_err(author_slug_err)?;
    let (old, new) = (author_fields(&before), author_fields(&row));
    audit_source::record(&mut tx, actor, Object::Author, id, Some(old), Some(new)).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(Json(row.into()))
}

pub(crate) async fn author_delete<S>(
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
    let mut tx = cms.db().pool().begin().await.map_err(db_err)?;
    let before = lock_author(&mut tx, id).await?;
    let used: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM cms.entries WHERE author_id = $1)")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
    if used {
        return Err(conflict("author_in_use"));
    }
    sqlx::query("DELETE FROM cms.authors WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    let before = Some(author_fields(&before));
    audit_source::record(&mut tx, actor, Object::Author, id, before, None).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
