//! Staff library (`media.manage`): list and delete.

use axum::{
    Json,
    extract::{FromRef, State},
    http::StatusCode,
};
use kit_api::{Page, PageQuery};
use kit_db::Uuid;
use kit_http::{ApiError, Path, Query};

use crate::Media;
use crate::core::{COLS, Row, fetch, retire};
use crate::model::{MediaQuery, MediaStatus, MediaView};
use crate::purpose::{MediaPurpose, Visibility};
use crate::util::{db_err, unavailable};
use kit_api::Caller;

pub(crate) async fn list<S, P>(
    State(state): State<S>,
    Query(q): Query<MediaQuery<P>>,
) -> Result<Json<Page<MediaView<P>>>, ApiError>
where
    P: MediaPurpose,
    Media<P>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let media = Media::<P>::from_ref(&state);
    let page = PageQuery {
        page: q.page.page,
        page_size: q.page.page_size,
    };
    let purpose = q.purpose.map(MediaPurpose::as_str);
    let status = q.status.map(MediaStatus::as_str);
    // Rows of a purpose this build does not have (retired, or newer than a server still running) are
    // left out: they could not be shown.
    let known: Vec<&str> = P::all().iter().map(|p| p.as_str()).collect();
    // Deleted rows only when asked for.
    const FILTER: &str = "($1::text IS NULL OR purpose = $1) AND purpose = ANY($4)
        AND ($2::uuid IS NULL OR owner_id = $2)
        AND (($3::text IS NULL AND status <> 'deleted') OR status = $3)";
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM media.media WHERE {FILTER}"
    )))
    .bind(purpose)
    .bind(q.owner_id)
    .bind(status)
    .bind(&known)
    .fetch_one(media.db().pool())
    .await
    .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM media.media WHERE {FILTER}
          ORDER BY created_at DESC, id DESC LIMIT $5 OFFSET $6"
    )))
    .bind(purpose)
    .bind(q.owner_id)
    .bind(status)
    .bind(&known)
    .bind(page.limit())
    .bind(page.offset())
    .fetch_all(media.db().pool())
    .await
    .map_err(db_err)?;
    let ready_public: Vec<kit_db::Uuid> = rows
        .iter()
        .filter(|r| {
            r.status == MediaStatus::Ready.as_str() && r.visibility == Visibility::Public.as_str()
        })
        .map(|r| r.id)
        .collect();
    let mut variants = match media.storage() {
        Ok(s) => {
            let mut conn = media.db().pool().acquire().await.map_err(db_err)?;
            crate::variants::load(&mut conn, &s.config, &ready_public)
                .await
                .map_err(db_err)?
        }
        Err(_) => std::collections::HashMap::new(),
    };
    let results = rows
        .iter()
        .map(|r| {
            // Permanent URLs only; private files are read through `GET /media/{id}`.
            let url = match (r.visibility()?, r.status()?, media.storage()) {
                (Visibility::Public, MediaStatus::Ready, Ok(s)) => {
                    Some(s.config.public_url(&r.object_key))
                }
                _ => None,
            };
            let mut view = r.view(url, None)?;
            view.variants = variants.remove(&r.id).unwrap_or_default();
            Ok::<_, ApiError>(view)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(Page::new(results, count)))
}

pub(crate) async fn delete_one<S, P>(
    State(state): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError>
where
    P: MediaPurpose,
    Media<P>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let media = Media::<P>::from_ref(&state);
    let actor = caller.user()?;
    media.any_store()?;
    let mut tx = media.db().pool().begin().await.map_err(db_err)?;
    let row = fetch(&mut tx, id)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)?;
    // Without its store the file could not be removed; refuse instead of orphaning it.
    if !media.has_store_of(&row) {
        return Err(unavailable());
    }
    if !retire(&mut tx, id, Some(actor)).await.map_err(db_err)? {
        return Err(ApiError::not_found());
    }
    tx.commit().await.map_err(db_err)?;
    tracing::info!(media_id = %id, "media deleted by staff");
    Ok(StatusCode::NO_CONTENT)
}
