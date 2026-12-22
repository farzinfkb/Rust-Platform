//! Customer endpoints, always scoped to the caller's own user id.

use std::collections::BTreeSet;

use axum::{
    Json,
    extract::{FromRef, FromRequestParts, State},
    http::{StatusCode, request::Parts},
};
use chrono::{DateTime, Utc};
use kit_api::{Page, PageQuery, Principal};
use kit_db::Uuid;
use kit_http::{ApiError, Path, Query, i18n};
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

/// What decides which broadcasts a user may see.
pub(crate) struct Viewer {
    pub(crate) user: Uuid,
    /// The account's creation time; `None` (unknown to the directory) shows no broadcasts.
    joined: Option<DateTime<Utc>>,
    /// Keys of the catalog audiences whose filter matches the caller's permissions.
    audiences: Vec<&'static str>,
    /// Keys of the catalog's kinds. A row of another kind (written by a newer version) cannot be
    /// shown, so it is neither listed, counted nor marked as read.
    kinds: Vec<&'static str>,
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
            kinds: C::kinds().iter().map(|k| C::kind_key(*k)).collect(),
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

/// The caller's reads, joined to `b`.
const READS: &str = "LEFT JOIN inbox.broadcast_reads r ON r.broadcast_id = b.id AND r.user_id = $1";

/// The `unread` filter as SQL for each source. Fixed text rather than a bound parameter, so the
/// unread list can use its partial index.
fn read_filter(unread: Option<bool>) -> (&'static str, &'static str) {
    match unread {
        None => ("", ""),
        Some(true) => ("AND read_at IS NULL", "AND r.read_at IS NULL"),
        Some(false) => ("AND read_at IS NOT NULL", "AND r.read_at IS NOT NULL"),
    }
}

/// One page of personal notifications and visible broadcasts as one list (`$1..$3` as above, `$4`
/// the known kinds, `$5` limit, `$6` offset); a broadcast counts from `starts_at`. Each source
/// stops at the end of the page, so the rest of the history is not read.
fn page_sql(unread: Option<bool>) -> String {
    let (personal, broadcast) = read_filter(unread);
    let visible = visible!();
    format!(
        "SELECT * FROM (
            (SELECT id, 'personal'::text AS source, kind, params, link, NULL::text AS title,
                    NULL::text AS body, created_at, read_at
               FROM inbox.notifications
              WHERE user_id = $1 AND kind = ANY($4) {personal}
              ORDER BY created_at DESC, id DESC LIMIT $5::bigint + $6::bigint)
            UNION ALL
            (SELECT b.id, 'broadcast'::text, 'broadcast'::text, '{{}}'::jsonb, b.link, b.title,
                    b.body, b.starts_at, r.read_at
               FROM inbox.broadcasts b {READS}
              WHERE {visible} {broadcast}
              ORDER BY b.starts_at DESC, b.id DESC LIMIT $5::bigint + $6::bigint)
         ) m ORDER BY created_at DESC, id DESC LIMIT $5 OFFSET $6"
    )
}

/// How many items the whole list has (`$1..$4` as in [`page_sql`]). The personal part is counted
/// from `notifications_user_list_idx` alone.
fn count_sql(unread: Option<bool>) -> String {
    let (personal, broadcast) = read_filter(unread);
    let visible = visible!();
    format!(
        "SELECT (SELECT count(*) FROM inbox.notifications
                  WHERE user_id = $1 AND kind = ANY($4) {personal})
              + (SELECT count(*) FROM inbox.broadcasts b {READS} WHERE {visible} {broadcast})"
    )
}

impl Viewer {
    /// Unread count and newest time: the one query behind `unread-count` and the stream.
    pub(crate) async fn unread(&self, pool: &sqlx::PgPool) -> Result<UnreadCount, ApiError> {
        // Four index lookups: this runs on every signal and must not read the whole history.
        let (count, latest_at): (i64, Option<DateTime<Utc>>) = sqlx::query_as(concat!(
            "SELECT (SELECT count(*) FROM inbox.notifications
                      WHERE user_id = $1 AND read_at IS NULL AND kind = ANY($4))
                  + (SELECT count(*) FROM inbox.broadcasts b WHERE ",
            visible!(),
            "    AND NOT EXISTS (SELECT 1 FROM inbox.broadcast_reads r
                                  WHERE r.broadcast_id = b.id AND r.user_id = $1
                                    AND r.read_at IS NOT NULL)),
                    GREATEST((SELECT max(created_at) FROM inbox.notifications
                               WHERE user_id = $1 AND kind = ANY($4)),
                             (SELECT max(b.starts_at) FROM inbox.broadcasts b WHERE ",
            visible!(),
            "))"
        ))
        .bind(self.user)
        .bind(self.joined)
        .bind(&self.audiences)
        .bind(&self.kinds)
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
    Query(q): Query<ListQuery>,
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
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(page_sql(q.unread)))
        .bind(v.user)
        .bind(v.joined)
        .bind(&v.audiences)
        .bind(&v.kinds)
        .bind(page.limit())
        .bind(page.offset())
        .fetch_all(w.db().pool())
        .await
        .map_err(db_err)?;
    if rows.is_empty() && page.page() > 1 {
        return Err(ApiError::not_found());
    }
    let got = i64::try_from(rows.len()).map_err(|_| ApiError::internal())?;
    let count = if got < page.limit() {
        // The list ends on this page, which already tells the total.
        page.offset() + got
    } else {
        sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql(q.unread)))
            .bind(v.user)
            .bind(v.joined)
            .bind(&v.audiences)
            .bind(&v.kinds)
            .fetch_one(w.db().pool())
            .await
            .map_err(db_err)?
    };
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

/// Whether the account was erased since the request was let in: then nothing may be stored for it.
/// Comes first in a transaction, before any row is locked: the erasure takes its lock first, too.
async fn erased(conn: &mut sqlx::PgConnection, user: Uuid) -> Result<bool, ApiError> {
    let found = crate::erased::erased_among(conn, &[user])
        .await
        .map_err(db_err)?;
    Ok(!found.is_empty())
}

pub(crate) async fn mark_read<S, C: InboxCatalog>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<Notification<C::Kind>>, ApiError>
where
    Inbox<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let w = Inbox::<C>::from_ref(&s);
    let v = Viewer::load(&w, &caller).await?;
    // Another user's id matches no row: 404, same as a missing one. The first read_at is kept.
    let mut tx = w.db().pool().begin().await.map_err(db_err)?;
    if erased(&mut tx, v.user).await? {
        return Err(ApiError::not_found());
    }
    let row: Option<Row> = sqlx::query_as(
        "UPDATE inbox.notifications SET read_at = COALESCE(read_at, now())
         WHERE id = $1 AND user_id = $2 AND kind = ANY($3)
         RETURNING id, 'personal'::text AS source, kind, params, link, NULL::text AS title,
                   NULL::text AS body, created_at, read_at",
    )
    .bind(id)
    .bind(v.user)
    .bind(&v.kinds)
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
    // Before the insert: its trigger counts in the row of the broadcast, which every reader shares, and
    // holds it until the commit.
    stream::notify(&mut tx, Signal::User(v.user))
        .await
        .map_err(db_err)?;
    let first: Option<DateTime<Utc>> = sqlx::query_scalar(
        "INSERT INTO inbox.broadcast_reads (broadcast_id, user_id) VALUES ($1, $2)
         ON CONFLICT DO NOTHING RETURNING read_at",
    )
    .bind(id)
    .bind(v.user)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?;
    b.read_at = match first {
        Some(at) => Some(at),
        None => sqlx::query_scalar(
            "SELECT read_at FROM inbox.broadcast_reads WHERE broadcast_id = $1 AND user_id = $2",
        )
        .bind(id)
        .bind(v.user)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?,
    };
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
    if erased(&mut tx, v.user).await? {
        return Ok(Json(ReadAllResult { updated: 0 }));
    }
    let personal = sqlx::query(
        "UPDATE inbox.notifications SET read_at = now()
          WHERE user_id = $1 AND read_at IS NULL AND kind = ANY($2)",
    )
    .bind(v.user)
    .bind(&v.kinds)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    // Before the insert, as in `mark_read`.
    stream::notify(&mut tx, Signal::User(v.user))
        .await
        .map_err(db_err)?;
    let broadcasts: Vec<Uuid> = sqlx::query_scalar(concat!(
        "INSERT INTO inbox.broadcast_reads (broadcast_id, user_id)
         SELECT b.id, $1 FROM inbox.broadcasts b WHERE ",
        visible!(),
        " ON CONFLICT DO NOTHING RETURNING broadcast_id"
    ))
    .bind(v.user)
    .bind(v.joined)
    .bind(&v.audiences)
    .fetch_all(&mut *tx)
    .await
    .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    let personal = i64::try_from(personal.rows_affected()).unwrap_or(i64::MAX);
    let broadcasts = i64::try_from(broadcasts.len()).unwrap_or(i64::MAX);
    Ok(Json(ReadAllResult {
        updated: personal.saturating_add(broadcasts),
    }))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]
mod tests {
    use super::*;
    use kit_db::testing::TestDb;

    /// The plan of `sql` for `user`, one line per node.
    async fn plan(t: &TestDb, sql: &str, user: Uuid, page: Option<(i64, i64)>) -> String {
        let sql = format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF) {sql}");
        let mut q = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
            .bind(user)
            .bind(Some(Utc::now()))
            .bind(vec!["all"])
            .bind(vec!["ping"]);
        if let Some((limit, offset)) = page {
            q = q.bind(limit).bind(offset);
        }
        q.fetch_all(t.db().pool()).await.unwrap().join("\n")
    }

    /// The list must stay cheap for a user with a long history: the total comes from the index
    /// alone and a page reads no more than its own rows.
    #[tokio::test]
    async fn a_long_history_is_counted_from_the_index_and_paged_without_reading_it_all() {
        let t = TestDb::new(&[&crate::MIGRATIONS]).await;
        let user = Uuid::from_u128(1);
        sqlx::query(
            "INSERT INTO inbox.notifications (id, user_id, kind, params, dedupe_key, created_at)
             SELECT gen_random_uuid(), CASE WHEN n % 4 = 0 THEN $1 ELSE gen_random_uuid() END,
                    'ping', jsonb_build_object('text', repeat('x', 200)), n::text,
                    now() - make_interval(secs => n)
               FROM generate_series(1, 8000) AS n",
        )
        .bind(user)
        .execute(t.db().pool())
        .await
        .unwrap();
        sqlx::query("VACUUM (ANALYZE) inbox.notifications")
            .execute(t.db().pool())
            .await
            .unwrap();

        let p = plan(&t, &count_sql(None), user, None).await;
        assert!(
            p.contains("Index Only Scan using notifications_user_list_idx"),
            "{p}"
        );
        let p = plan(&t, &count_sql(Some(true)), user, None).await;
        assert!(
            p.contains("Index Only Scan using notifications_user"),
            "{p}"
        );
        for unread in [None, Some(true)] {
            let p = plan(&t, &page_sql(unread), user, Some((20, 0))).await;
            let scan = p
                .lines()
                .find(|l| l.contains("Scan using notifications_user"))
                .unwrap_or_else(|| panic!("no index scan: {p}"));
            assert!(scan.contains("rows=20"), "{p}");
        }
        t.cleanup().await;
    }
}
