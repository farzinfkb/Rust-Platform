//! Customer endpoints, always scoped to the caller's own user id.

use std::collections::BTreeSet;

use axum::{
    Json,
    extract::{FromRef, FromRequestParts, Path, Query, State},
    http::{StatusCode, request::Parts},
};
use chrono::{DateTime, Utc};
use kit_api::{Page, PageQuery, Principal};
use kit_db::Uuid;
use kit_http::{ApiError, i18n};
use serde::de::DeserializeOwned;
use serde_json::Value;
use sqlx::FromRow;

use crate::Inbox;
use crate::catalog::InboxCatalog;
use crate::model::{ListQuery, Notification, NotificationSource, ReadAllResult, UnreadCount};
use crate::stream::{self, Signal};

pub(crate) fn db_err(e: sqlx::Error) -> ApiError {
    tracing::error!(error = %e, "inbox database error");
    ApiError::internal()
}

/// The caller as the auth layer resolved it.
pub(crate) struct Caller {
    user: Option<Uuid>,
    perms: BTreeSet<String>,
}

impl Caller {
    pub(crate) fn user(&self) -> Result<Uuid, ApiError> {
        self.user.ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "not_authenticated",
                "Sign in required",
            )
        })
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let p = parts.extensions.get::<Principal>();
        let user = p
            .and_then(|p| p.user_id.as_deref())
            .and_then(|s| Uuid::parse_str(s).ok());
        let perms = p.map(|p| p.permissions.clone()).unwrap_or_default();
        Ok(Caller { user, perms })
    }
}

/// `axum::extract::Query` with rejections in the error envelope.
pub(crate) struct Qs<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequestParts<S> for Qs<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(v)) => Ok(Qs(v)),
            Err(_) => Err(ApiError::validation().field("query", "field_invalid")),
        }
    }
}

/// What decides which broadcasts a user may see.
pub(crate) struct Viewer {
    pub(crate) user: Uuid,
    /// The account's creation time; `None` (unknown to the directory) shows no broadcasts.
    joined: Option<DateTime<Utc>>,
    /// Keys of the catalog audiences whose filter matches the caller's permissions.
    audiences: Vec<&'static str>,
}

impl Viewer {
    pub(crate) async fn load<C: InboxCatalog>(
        w: &Inbox<C>,
        caller: &Caller,
    ) -> Result<Viewer, ApiError> {
        let user = caller.user()?;
        let mut conn = w.db().pool().acquire().await.map_err(db_err)?;
        let summaries = w.users().summaries(&mut conn, &[user]).await.map_err(|e| {
            tracing::error!(error = %e, "inbox user directory error");
            ApiError::internal()
        })?;
        Ok(Viewer {
            user,
            joined: summaries
                .iter()
                .find(|u| u.id == user)
                .map(|u| u.created_at),
            audiences: C::audiences()
                .iter()
                .filter(|a| C::audience_filter(**a).matches(&caller.perms))
                .map(|a| C::audience_key(*a))
                .collect(),
        })
    }
}

/// Broadcast visibility; `b` is `inbox.broadcasts`, `$1` the user, `$2` the account's creation
/// time (null hides everything), `$3` the audience keys the user belongs to (a bound array:
/// the catalog decides membership in Rust, never with SQL text).
macro_rules! visible {
    () => {
        "b.active AND b.starts_at <= now() AND (b.ends_at IS NULL OR b.ends_at > now())
         AND $2::timestamptz IS NOT NULL AND (b.starts_at >= $2 OR b.ends_at IS NOT NULL)
         AND b.audience = ANY($3::text[])"
    };
}

/// Personal notifications and visible broadcasts as one set (`$1..$3` as above); a broadcast
/// counts from `starts_at`.
macro_rules! merged {
    () => {
        concat!(
            "SELECT id, 'personal'::text AS source, kind, params, link, NULL::text AS title,
                    NULL::text AS body, created_at, read_at
               FROM inbox.notifications WHERE user_id = $1
             UNION ALL
             SELECT b.id, 'broadcast'::text, 'broadcast'::text, '{}'::jsonb, b.link, b.title,
                    b.body, b.starts_at, r.read_at
               FROM inbox.broadcasts b
               LEFT JOIN inbox.broadcast_reads r ON r.broadcast_id = b.id AND r.user_id = $1
              WHERE ",
            visible!()
        )
    };
}

impl Viewer {
    /// Unread count and newest time: the one query behind `unread-count` and the stream.
    pub(crate) async fn unread(&self, pool: &sqlx::PgPool) -> Result<UnreadCount, ApiError> {
        // Four index lookups rather than an aggregate over `merged!()`, which would read the
        // user's whole history on every signal.
        let (count, latest_at): (i64, Option<DateTime<Utc>>) = sqlx::query_as(concat!(
            "SELECT (SELECT count(*) FROM inbox.notifications
                      WHERE user_id = $1 AND read_at IS NULL)
                  + (SELECT count(*) FROM inbox.broadcasts b WHERE ",
            visible!(),
            "    AND NOT EXISTS (SELECT 1 FROM inbox.broadcast_reads r
                                  WHERE r.broadcast_id = b.id AND r.user_id = $1
                                    AND r.read_at IS NOT NULL)),
                    GREATEST((SELECT max(created_at) FROM inbox.notifications WHERE user_id = $1),
                             (SELECT max(b.starts_at) FROM inbox.broadcasts b WHERE ",
            visible!(),
            "))"
        ))
        .bind(self.user)
        .bind(self.joined)
        .bind(&self.audiences)
        .fetch_one(pool)
        .await
        .map_err(db_err)?;
        Ok(UnreadCount { count, latest_at })
    }
}

#[derive(FromRow)]
struct Row {
    id: Uuid,
    source: String,
    kind: String,
    params: Value,
    link: Option<String>,
    title: Option<String>,
    body: Option<String>,
    created_at: DateTime<Utc>,
    read_at: Option<DateTime<Utc>>,
}

impl Row {
    /// `None` for a kind this build does not know (written by a newer version).
    fn into_notification<C: InboxCatalog>(self) -> Option<Notification<C::Kind>> {
        if self.source == "broadcast" {
            return Some(Notification {
                id: self.id,
                kind: C::broadcast(),
                source: Some(NotificationSource::Broadcast),
                title: self.title.unwrap_or_default(),
                body: self.body.unwrap_or_default(),
                link: self.link,
                created_at: self.created_at,
                read_at: self.read_at,
                params: Value::Object(serde_json::Map::new()),
            });
        }
        let kind = C::parse_kind(&self.kind)?;
        let (title, body) = C::render(kind, &self.params, i18n::current());
        Some(Notification {
            id: self.id,
            kind,
            source: Some(NotificationSource::Personal),
            title,
            body,
            link: self.link,
            created_at: self.created_at,
            read_at: self.read_at,
            params: self.params,
        })
    }
}

pub(crate) async fn list<S, C: InboxCatalog>(
    State(s): State<S>,
    caller: Caller,
    Qs(q): Qs<ListQuery>,
) -> Result<Json<Page<Notification<C::Kind>>>, ApiError>
where
    Inbox<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let w = Inbox::<C>::from_ref(&s);
    let v = Viewer::load(&w, &caller).await?;
    let page = PageQuery {
        page: q.page,
        page_size: q.page_size,
    };
    let count: i64 = sqlx::query_scalar(concat!(
        "SELECT count(*) FROM (",
        merged!(),
        ") m WHERE ($4::bool IS NULL OR (read_at IS NULL) = $4)"
    ))
    .bind(v.user)
    .bind(v.joined)
    .bind(&v.audiences)
    .bind(q.unread)
    .fetch_one(w.db().pool())
    .await
    .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let rows: Vec<Row> = sqlx::query_as(concat!(
        "SELECT id, source, kind, params, link, title, body, created_at, read_at FROM (",
        merged!(),
        ") m WHERE ($4::bool IS NULL OR (read_at IS NULL) = $4)
         ORDER BY created_at DESC, id DESC LIMIT $5 OFFSET $6"
    ))
    .bind(v.user)
    .bind(v.joined)
    .bind(&v.audiences)
    .bind(q.unread)
    .bind(page.limit())
    .bind(page.offset())
    .fetch_all(w.db().pool())
    .await
    .map_err(db_err)?;
    Ok(Json(Page::new(
        rows.into_iter()
            .filter_map(Row::into_notification::<C>)
            .collect(),
        count,
    )))
}

pub(crate) async fn unread_count<S, C: InboxCatalog>(
    State(s): State<S>,
    caller: Caller,
) -> Result<Json<UnreadCount>, ApiError>
where
    Inbox<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let w = Inbox::<C>::from_ref(&s);
    let v = Viewer::load(&w, &caller).await?;
    Ok(Json(v.unread(w.db().pool()).await?))
}

pub(crate) async fn mark_read<S, C: InboxCatalog>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Json<Notification<C::Kind>>, ApiError>
where
    Inbox<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let w = Inbox::<C>::from_ref(&s);
    let v = Viewer::load(&w, &caller).await?;
    let id = Uuid::parse_str(&id).map_err(|_| ApiError::not_found())?;
    // Another user's id matches no row: 404, same as a missing one. The first read_at is kept.
    let mut tx = w.db().pool().begin().await.map_err(db_err)?;
    let row: Option<Row> = sqlx::query_as(
        "UPDATE inbox.notifications SET read_at = COALESCE(read_at, now())
         WHERE id = $1 AND user_id = $2
         RETURNING id, 'personal'::text AS source, kind, params, link, NULL::text AS title,
                   NULL::text AS body, created_at, read_at",
    )
    .bind(id)
    .bind(v.user)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?;
    if let Some(row) = row {
        stream::notify(&mut tx, Signal::User(v.user))
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        return row
            .into_notification::<C>()
            .map(Json)
            .ok_or_else(ApiError::not_found);
    }
    // A broadcast id: only a broadcast the caller may see; the insert is idempotent.
    let b: Option<Row> = sqlx::query_as(concat!(
        "SELECT b.id, 'broadcast'::text AS source, 'broadcast'::text AS kind, '{}'::jsonb AS params,
                b.link, b.title, b.body, b.starts_at AS created_at, NULL::timestamptz AS read_at
           FROM inbox.broadcasts b WHERE b.id = $4 AND ",
        visible!()
    ))
    .bind(v.user)
    .bind(v.joined)
    .bind(&v.audiences)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?;
    let mut b = b.ok_or_else(ApiError::not_found)?;
    sqlx::query(
        "INSERT INTO inbox.broadcast_reads (broadcast_id, user_id) VALUES ($1, $2)
         ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(v.user)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    b.read_at = sqlx::query_scalar(
        "SELECT read_at FROM inbox.broadcast_reads WHERE broadcast_id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(v.user)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_err)?;
    stream::notify(&mut tx, Signal::User(v.user))
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    b.into_notification::<C>()
        .map(Json)
        .ok_or_else(ApiError::not_found)
}

pub(crate) async fn read_all<S, C: InboxCatalog>(
    State(s): State<S>,
    caller: Caller,
) -> Result<Json<ReadAllResult>, ApiError>
where
    Inbox<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let w = Inbox::<C>::from_ref(&s);
    let v = Viewer::load(&w, &caller).await?;
    let mut tx = w.db().pool().begin().await.map_err(db_err)?;
    let personal = sqlx::query(
        "UPDATE inbox.notifications SET read_at = now() WHERE user_id = $1 AND read_at IS NULL",
    )
    .bind(v.user)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    let broadcasts = sqlx::query(concat!(
        "INSERT INTO inbox.broadcast_reads (broadcast_id, user_id)
         SELECT b.id, $1 FROM inbox.broadcasts b WHERE ",
        visible!(),
        " ON CONFLICT DO NOTHING"
    ))
    .bind(v.user)
    .bind(v.joined)
    .bind(&v.audiences)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    stream::notify(&mut tx, Signal::User(v.user))
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    let updated = personal.rows_affected() + broadcasts.rows_affected();
    Ok(Json(ReadAllResult {
        updated: i64::try_from(updated).unwrap_or(i64::MAX),
    }))
}
