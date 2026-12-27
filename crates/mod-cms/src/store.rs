//! Rows and the write path shared by the handlers: content saves, revisions and outbox events.

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_http::ApiError;
use serde_json::{Value, json};
use sqlx::PgConnection;
use sqlx::types::Json as SqlJson;

use crate::audit_source::{self, Object};
use crate::core::check_complete;
use crate::model::{
    AdminTranslation, Content, EntryDetail, EntrySummary, FaqItem, Kind, Locale, Status, path_for,
};
use crate::redirects;
use crate::util::{conflict, db_err, unique_violation};

pub(crate) const ENTRY_COLS: &str = "e.id, e.kind, e.locale, e.translation_group, e.slug, e.title,
    e.excerpt, e.body, e.faq_items, e.meta_title, e.meta_description, e.canonical_url, e.noindex,
    e.og_image_url, e.cover_image_url, e.cover_image_alt, e.author_id, e.status, e.publish_at, e.published_at, e.version, e.created_by,
    e.updated_by, e.created_at, e.updated_at";

/// The columns of [`ENTRY_COLS`] for list endpoints that only render summaries: `body` and
/// `faq_items` (the big ones) are replaced by constants, so they are neither read from the table
/// nor sent over the wire. Rows decode into [`EntryRow`] as usual, with those two empty.
pub(crate) const LIST_COLS: &str = "e.id, e.kind, e.locale, e.translation_group, e.slug, e.title,
    e.excerpt, ''::text AS body, '[]'::jsonb AS faq_items, e.meta_title, e.meta_description,
    e.canonical_url, e.noindex, e.og_image_url, e.cover_image_url, e.cover_image_alt, e.author_id,
    e.status, e.publish_at, e.published_at, e.version, e.created_by, e.updated_by, e.created_at,
    e.updated_at";

/// Visible on the public API right now.
pub(crate) const VISIBLE: &str =
    "(e.status = 'published' OR (e.status = 'scheduled' AND e.publish_at <= now()))";

/// The date a visible entry shows as published.
pub(crate) const EFFECTIVE_AT: &str =
    "CASE e.status WHEN 'scheduled' THEN e.publish_at ELSE e.published_at END";

#[derive(sqlx::FromRow)]
pub(crate) struct EntryRow {
    pub(crate) id: Uuid,
    pub(crate) kind: String,
    pub(crate) locale: String,
    pub(crate) translation_group: Uuid,
    pub(crate) slug: String,
    pub(crate) title: String,
    pub(crate) excerpt: String,
    pub(crate) body: String,
    pub(crate) faq_items: SqlJson<Vec<FaqItem>>,
    pub(crate) meta_title: Option<String>,
    pub(crate) meta_description: Option<String>,
    pub(crate) canonical_url: Option<String>,
    pub(crate) noindex: bool,
    pub(crate) og_image_url: Option<String>,
    pub(crate) cover_image_url: Option<String>,
    pub(crate) cover_image_alt: Option<String>,
    pub(crate) author_id: Option<Uuid>,
    pub(crate) status: String,
    pub(crate) publish_at: Option<DateTime<Utc>>,
    pub(crate) published_at: Option<DateTime<Utc>>,
    pub(crate) version: i32,
    pub(crate) created_by: Uuid,
    pub(crate) updated_by: Uuid,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) updated_at: DateTime<Utc>,
}

impl EntryRow {
    pub(crate) fn kind(&self) -> Kind {
        Kind::parse(&self.kind).unwrap_or(Kind::Article)
    }

    pub(crate) fn locale(&self) -> Locale {
        Locale::parse(&self.locale).unwrap_or(Locale::Fa)
    }

    pub(crate) fn status(&self) -> Status {
        Status::parse(&self.status).unwrap_or(Status::Draft)
    }

    pub(crate) fn path(&self) -> String {
        path_for(self.kind(), self.locale(), &self.slug)
    }

    /// The date shown as "published".
    pub(crate) fn effective_at(&self) -> DateTime<Utc> {
        match self.status() {
            Status::Scheduled => self.publish_at,
            _ => self.published_at,
        }
        .unwrap_or(self.created_at)
    }

    /// Public right now (published, or scheduled and due).
    pub(crate) fn visible(&self) -> bool {
        match self.status() {
            Status::Published => true,
            Status::Scheduled => self.publish_at.is_some_and(|t| t <= Utc::now()),
            _ => false,
        }
    }

    /// Has been public at some point: a changed slug must then keep redirecting.
    pub(crate) fn was_live(&self) -> bool {
        self.published_at.is_some() || self.visible()
    }

    /// Whether saving `content` moves an address people may have: it then leaves a public redirect.
    pub(crate) fn moves_public_path(&self, content: &Content) -> bool {
        self.was_live() && self.slug != content.slug
    }

    pub(crate) fn content(&self) -> Content {
        Content {
            slug: self.slug.clone(),
            title: self.title.clone(),
            excerpt: self.excerpt.clone(),
            body: self.body.clone(),
            faq_items: self.faq_items.0.clone(),
            meta_title: self.meta_title.clone(),
            meta_description: self.meta_description.clone(),
            canonical_url: self.canonical_url.clone(),
            noindex: self.noindex,
            og_image_url: self.og_image_url.clone(),
            cover_image_url: self.cover_image_url.clone(),
            cover_image_alt: self.cover_image_alt.clone(),
            author_id: self.author_id,
        }
    }

    pub(crate) fn summary(&self) -> EntrySummary {
        EntrySummary {
            id: self.id,
            kind: self.kind(),
            locale: self.locale(),
            translation_group: self.translation_group,
            slug: self.slug.clone(),
            path: self.path(),
            title: self.title.clone(),
            status: self.status(),
            publish_at: self.publish_at,
            published_at: self.published_at,
            author_id: self.author_id,
            version: self.version,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

/// 422 on `author_id` when the author does not exist.
pub(crate) async fn check_author(conn: &mut PgConnection, c: &Content) -> Result<(), ApiError> {
    if author_exists(conn, c).await? {
        Ok(())
    } else {
        Err(ApiError::validation().field("author_id", "field_invalid"))
    }
}

/// Whether the author `c` names exists; true when it names none. The author cannot be deleted until
/// the transaction ends.
pub(crate) async fn author_exists(conn: &mut PgConnection, c: &Content) -> Result<bool, ApiError> {
    let Some(author) = c.author_id else {
        return Ok(true);
    };
    let found: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM cms.authors WHERE id = $1 FOR KEY SHARE")
            .bind(author)
            .fetch_optional(conn)
            .await
            .map_err(db_err)?;
    Ok(found.is_some())
}

// ------------------------------------------------------------------ reads

/// Loads and row-locks an entry.
pub(crate) async fn lock_entry(conn: &mut PgConnection, id: Uuid) -> Result<EntryRow, ApiError> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTRY_COLS} FROM cms.entries e WHERE e.id = $1 FOR UPDATE"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?
    .ok_or_else(ApiError::not_found)
}

pub(crate) async fn load_entry(conn: &mut PgConnection, id: Uuid) -> Result<EntryRow, ApiError> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTRY_COLS} FROM cms.entries e WHERE e.id = $1"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?
    .ok_or_else(ApiError::not_found)
}

pub(crate) async fn detail(conn: &mut PgConnection, e: EntryRow) -> Result<EntryDetail, ApiError> {
    let others: Vec<(Uuid, String, String, String)> = sqlx::query_as(
        "SELECT id, locale, slug, status FROM cms.entries
         WHERE translation_group = $1 AND id <> $2 ORDER BY locale",
    )
    .bind(e.translation_group)
    .bind(e.id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let translations = others
        .into_iter()
        .filter_map(|(id, locale, slug, status)| {
            Some(AdminTranslation {
                id,
                locale: Locale::parse(&locale)?,
                slug,
                status: Status::parse(&status)?,
            })
        })
        .collect();
    Ok(EntryDetail {
        id: e.id,
        kind: e.kind(),
        locale: e.locale(),
        translation_group: e.translation_group,
        path: e.path(),
        status: e.status(),
        publish_at: e.publish_at,
        published_at: e.published_at,
        version: e.version,
        created_by: e.created_by,
        updated_by: e.updated_by,
        created_at: e.created_at,
        updated_at: e.updated_at,
        content: e.content(),
        translations,
    })
}

// ------------------------------------------------------------------ writes

/// Where the content of a revision comes from.
#[derive(Clone, Copy)]
pub(crate) enum Origin {
    /// A save by staff, or by a proposal they approved.
    Save,
    /// An older revision, by its number.
    Restored(i32),
    /// A text proposed for a live entry: kept, not applied.
    Proposed,
}

/// Stores a revision (the next number of the entry; the caller holds the entry lock).
pub(crate) async fn add_revision(
    conn: &mut PgConnection,
    entry: Uuid,
    content: &Content,
    actor: Uuid,
    origin: Origin,
) -> Result<i32, ApiError> {
    let (restored_from, proposed) = match origin {
        Origin::Save => (None, false),
        Origin::Restored(number) => (Some(number), false),
        Origin::Proposed => (None, true),
    };
    let snapshot = serde_json::to_value(content).map_err(|e| {
        tracing::error!(error = %e, "cms snapshot serialization");
        ApiError::internal()
    })?;
    sqlx::query_scalar(
        "INSERT INTO cms.revisions (entry_id, number, snapshot, created_by, restored_from, proposed)
         SELECT $1, COALESCE(max(number), 0) + 1, $2, $3, $4, $5 FROM cms.revisions WHERE entry_id = $1
         RETURNING number",
    )
    .bind(entry)
    .bind(snapshot)
    .bind(actor)
    .bind(restored_from)
    .bind(proposed)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_err)
}

fn slug_or_conflict(e: sqlx::Error) -> ApiError {
    match unique_violation(&e).as_deref() {
        Some("entries_slug_key") => conflict("slug_taken"),
        _ => db_err(e),
    }
}

/// Inserts a new draft entry plus its first revision. `group` is its translation group.
pub(crate) async fn insert_entry(
    conn: &mut PgConnection,
    id: Option<Uuid>,
    kind: Kind,
    locale: Locale,
    group: Option<Uuid>,
    content: &Content,
    actor: Uuid,
) -> Result<EntryRow, ApiError> {
    let id = id.unwrap_or_else(kit_db::new_id);
    let row: EntryRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO cms.entries AS e
           (id, kind, locale, translation_group, slug, title, excerpt, body, faq_items, meta_title,
            meta_description, canonical_url, noindex, og_image_url, cover_image_url, cover_image_alt,
            author_id, created_by, updated_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $18)
         RETURNING {ENTRY_COLS}"
    )))
    .bind(id)
    .bind(kind.as_str())
    .bind(locale.as_str())
    .bind(group.unwrap_or(id))
    .bind(&content.slug)
    .bind(&content.title)
    .bind(&content.excerpt)
    .bind(&content.body)
    .bind(SqlJson(&content.faq_items))
    .bind(&content.meta_title)
    .bind(&content.meta_description)
    .bind(&content.canonical_url)
    .bind(content.noindex)
    .bind(&content.og_image_url)
    .bind(&content.cover_image_url)
    .bind(&content.cover_image_alt)
    .bind(content.author_id)
    .bind(actor)
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| match unique_violation(&e).as_deref() {
        Some("entries_translation_key") => conflict("translation_exists"),
        _ => slug_or_conflict(e),
    })?;
    add_revision(conn, id, content, actor, Origin::Save).await?;
    Ok(row)
}

/// Replaces the content of a locked entry (update or restore): new version, revision, slug
/// history once it has been public, and a `cms.published` event when it is public or scheduled.
pub(crate) async fn save_content(
    conn: &mut PgConnection,
    old: &EntryRow,
    content: &Content,
    actor: Uuid,
    origin: Origin,
) -> Result<EntryRow, ApiError> {
    if old.status().is_live() {
        check_complete(old.kind(), content)?;
    }
    let row: EntryRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "UPDATE cms.entries e SET slug = $2, title = $3, excerpt = $4, body = $5, faq_items = $6,
           meta_title = $7, meta_description = $8, canonical_url = $9, noindex = $10,
           og_image_url = $11, cover_image_url = $12, cover_image_alt = $13, author_id = $14,
           version = e.version + 1, updated_by = $15,
           updated_at = now()
         WHERE e.id = $1 RETURNING {ENTRY_COLS}"
    )))
    .bind(old.id)
    .bind(&content.slug)
    .bind(&content.title)
    .bind(&content.excerpt)
    .bind(&content.body)
    .bind(SqlJson(&content.faq_items))
    .bind(&content.meta_title)
    .bind(&content.meta_description)
    .bind(&content.canonical_url)
    .bind(content.noindex)
    .bind(&content.og_image_url)
    .bind(&content.cover_image_url)
    .bind(&content.cover_image_alt)
    .bind(content.author_id)
    .bind(actor)
    .fetch_one(&mut *conn)
    .await
    .map_err(slug_or_conflict)?;
    if old.moves_public_path(content) {
        redirects::follow_slug(conn, old, &content.slug, actor).await?;
        audit_source::record(
            conn,
            actor,
            Object::Entry,
            old.id,
            Some(json!({"slug": old.slug, "path": old.path()})),
            Some(json!({"slug": row.slug, "path": row.path()})),
        )
        .await?;
    }
    add_revision(conn, old.id, content, actor, origin).await?;
    let previous = (old.visible() && old.slug != row.slug).then_some(old.slug.as_str());
    emit_published(conn, &row, previous).await?;
    Ok(row)
}

// ------------------------------------------------------------------ outbox

async fn emit(
    conn: &mut PgConnection,
    kind: &str,
    payload: Value,
    dedupe: String,
    run_at: Option<DateTime<Utc>>,
) -> Result<(), ApiError> {
    let mut job = kit_jobs::Job::new(kind, payload).dedupe_key(dedupe);
    if let Some(t) = run_at {
        job = job.run_at(t);
    }
    kit_jobs::enqueue(&mut *conn, job).await.map_err(db_err)?;
    Ok(())
}

fn payload(e: &EntryRow) -> Value {
    json!({
        "entry_id": e.id,
        "kind": e.kind,
        "locale": e.locale,
        "slug": e.slug,
        "noindex": e.noindex,
        "version": e.version,
    })
}

/// `cms.published` for an entry that is public, or for the moment it will be; nothing for the others.
/// `previous_slug` is the address it had while public until now. One event per entry version: ids,
/// kind, locale and slugs only, never content.
pub(crate) async fn emit_published(
    conn: &mut PgConnection,
    e: &EntryRow,
    previous_slug: Option<&str>,
) -> Result<(), ApiError> {
    let run_at = match e.status() {
        Status::Published => None,
        Status::Scheduled => e.publish_at,
        _ => return Ok(()),
    };
    let mut payload = payload(e);
    if let Some(slug) = previous_slug {
        payload["previous_slug"] = json!(slug);
    }
    emit(
        conn,
        crate::PUBLISHED_EVENT,
        payload,
        format!("{}:{}:{}", crate::PUBLISHED_EVENT, e.id, e.version),
        run_at,
    )
    .await
}

/// `cms.unpublished`: a public entry went offline (same payload).
pub(crate) async fn emit_unpublished(
    conn: &mut PgConnection,
    e: &EntryRow,
) -> Result<(), ApiError> {
    emit(
        conn,
        crate::UNPUBLISHED_EVENT,
        payload(e),
        format!("{}:{}:{}", crate::UNPUBLISHED_EVENT, e.id, e.version),
        None,
    )
    .await
}

#[cfg(test)]
mod list_cols_tests {
    use super::*;

    fn cols(s: &str) -> Vec<String> {
        s.split(',')
            .map(|c| c.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect()
    }

    #[test]
    fn list_columns_mirror_entry_columns_without_the_big_ones() {
        let (full, list) = (cols(ENTRY_COLS), cols(LIST_COLS));
        assert_eq!(full.len(), list.len());
        for (f, l) in full.iter().zip(&list) {
            match f.as_str() {
                "e.body" => assert_eq!(l, "''::text AS body"),
                "e.faq_items" => assert_eq!(l, "'[]'::jsonb AS faq_items"),
                other => assert_eq!(other, l),
            }
        }
    }
}
