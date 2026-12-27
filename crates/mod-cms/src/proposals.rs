//! Proposal handlers: agents (MCP tokens) and AI may *propose* CMS content and a
//! different staff member approves it. Neither kind can publish: a new article is created as a
//! draft, and a text change never reaches live text.
//!
//! * `cms.article_draft`: target id = the id the new draft will get (the proposer picks a fresh
//!   uuid, so the proposal can be found by target and a replay cannot create two drafts).
//! * `cms.article_text`: target id = the article. A draft or archived article is edited in
//!   place (new version, new revision); a published or scheduled one only gets a new revision
//!   marked `proposed`, the live row is untouched, and staff with `cms.publish` restore that revision when ready.

use async_trait::async_trait;
use kit_db::Uuid;
use kit_http::ApiError;
use ports::proposals::{ProposalError, ProposalHandler, ProposalRejection};
use ports::{PgConnection, PortError};
use serde::Deserialize;
use serde_json::Value;

use crate::core::{check_complete, check_content};
use crate::model::{Content, Kind, Locale};
use crate::store::{
    EntryRow, Origin, add_revision, author_exists, insert_entry, load_entry, lock_entry,
    save_content,
};

/// Proposes a new article as a draft. Payload `{locale, slug, title, body, excerpt?,
/// meta_title?, meta_description?, author_id?, translation_of?}`; unknown keys are refused (there
/// are no categories or tags in the CMS, and status, cover and URLs are not reachable).
pub const ARTICLE_DRAFT_KIND: &str = "cms.article_draft";
/// Proposes text changes of an existing article. Payload `{expected_version, title?, excerpt?,
/// body?, meta_title?, meta_description?}`, at least one text; unknown keys are refused, so the
/// slug, status and URLs cannot ride along.
pub const ARTICLE_TEXT_KIND: &str = "cms.article_text";

const KINDS: &[&str] = &[ARTICLE_DRAFT_KIND, ARTICLE_TEXT_KIND];

/// Stateless: runs on the caller's connection, inside the decision transaction.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProposalService;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArticleDraft {
    locale: Locale,
    slug: String,
    title: String,
    body: String,
    #[serde(default)]
    excerpt: String,
    meta_title: Option<String>,
    meta_description: Option<String>,
    author_id: Option<Uuid>,
    /// An entry this one translates (an article of another locale): joins its group.
    translation_of: Option<Uuid>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArticleText {
    /// The article `version` the author looked at; required, the edit is refused when it moved.
    expected_version: i32,
    title: Option<String>,
    excerpt: Option<String>,
    body: Option<String>,
    /// An empty string clears the meta field.
    meta_title: Option<String>,
    meta_description: Option<String>,
}

fn invalid(field: &str, code: &str) -> ProposalError {
    ProposalRejection::new("payload_invalid")
        .field(field, code)
        .into()
}

fn parse<T: serde::de::DeserializeOwned>(payload: &Value) -> Result<T, ProposalError> {
    serde_json::from_value(payload.clone()).map_err(|_| invalid("_", "field_invalid"))
}

/// A refusal of the CMS rules becomes a domain refusal; anything else is infrastructure
/// (the text never carries content).
fn lift(e: ApiError) -> ProposalError {
    match e.status.as_u16() {
        404 => ProposalRejection::new("target_not_found")
            .field("target", "cms_unknown_reference")
            .into(),
        409 | 422 => {
            let code = if e.status.as_u16() == 409 {
                e.code
            } else {
                "payload_invalid"
            };
            let mut r = ProposalRejection::new(code);
            r.fields = e.fields;
            r.into()
        }
        _ => ProposalError::Port(PortError(format!("cms proposal: {}", e.code))),
    }
}

fn stale() -> ProposalError {
    ProposalRejection::new("stale_version")
        .field("expected_version", "cms_stale_version")
        .into()
}

/// The same checks as the admin create and update (slug rules, lengths, trimming; the body is
/// raw Markdown and is never rendered or sanitized by the API), plus: a proposed article
/// needs a body.
fn checked(c: &Content) -> Result<Content, ProposalError> {
    let (content, problems) = check_content(Kind::Article, c);
    let mut r = ProposalRejection::new("payload_invalid");
    for (f, code) in problems.into_fields() {
        r = r.field(f, code);
    }
    if content.body.trim().is_empty() {
        r = r.field("body", "field_required");
    }
    if r.fields.is_empty() {
        Ok(content)
    } else {
        Err(r.into())
    }
}

async fn exists(
    conn: &mut PgConnection,
    sql: &'static str,
    a: Uuid,
) -> Result<bool, ProposalError> {
    let found: Option<i32> = sqlx::query_scalar(sql)
        .bind(a)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(found.is_some())
}

// ------------------------------------------------------------------ article_draft

/// Everything a new draft needs, checked on the given connection (no writes).
async fn check_draft(
    conn: &mut PgConnection,
    target: Uuid,
    p: &ArticleDraft,
) -> Result<(Content, Option<Uuid>), ProposalError> {
    let content = checked(&Content {
        slug: p.slug.clone(),
        title: p.title.clone(),
        excerpt: p.excerpt.clone(),
        body: p.body.clone(),
        faq_items: Vec::new(),
        meta_title: p.meta_title.clone(),
        meta_description: p.meta_description.clone(),
        canonical_url: None,
        noindex: false,
        og_image_url: None,
        cover_image_url: None,
        cover_image_alt: None,
        author_id: p.author_id,
    })?;
    if !author_exists(conn, &content).await.map_err(lift)? {
        return Err(invalid("author_id", "field_invalid"));
    }
    if exists(conn, "SELECT 1 FROM cms.entries WHERE id = $1", target).await? {
        return Err(ProposalRejection::new("target_exists")
            .field("target", "cms_entry_id_taken")
            .into());
    }
    let taken: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM cms.entries WHERE kind = 'article' AND locale = $1 AND slug = $2",
    )
    .bind(p.locale.as_str())
    .bind(&content.slug)
    .fetch_optional(&mut *conn)
    .await?;
    if taken.is_some() {
        return Err(ProposalRejection::new("slug_taken")
            .field("slug", "slug_taken")
            .into());
    }
    let mut group = None;
    if let Some(src) = p.translation_of {
        let found: Option<(Uuid, String)> =
            sqlx::query_as("SELECT translation_group, kind FROM cms.entries WHERE id = $1")
                .bind(src)
                .fetch_optional(&mut *conn)
                .await?;
        let Some((g, _)) = found.filter(|(_, k)| k == Kind::Article.as_str()) else {
            return Err(invalid("translation_of", "field_invalid"));
        };
        let dup: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM cms.entries WHERE translation_group = $1 AND locale = $2",
        )
        .bind(g)
        .bind(p.locale.as_str())
        .fetch_optional(&mut *conn)
        .await?;
        if dup.is_some() {
            return Err(ProposalRejection::new("translation_exists")
                .field("translation_of", "translation_exists")
                .into());
        }
        group = Some(g);
    }
    Ok((content, group))
}

// ------------------------------------------------------------------ article_text

/// The article as it stands (locked when `lock`), a refusal when it is gone, not an article, or
/// not at the version the author saw.
async fn article(
    conn: &mut PgConnection,
    id: Uuid,
    expected: i32,
    lock: bool,
) -> Result<EntryRow, ProposalError> {
    let row = if lock {
        lock_entry(conn, id).await
    } else {
        load_entry(conn, id).await
    }
    .map_err(lift)?;
    if row.kind() != Kind::Article {
        return Err(ProposalRejection::new("target_not_article")
            .field("target", "cms_not_article")
            .into());
    }
    if row.version != expected {
        return Err(stale());
    }
    Ok(row)
}

/// The article content with the proposed texts laid over it, validated like an admin update.
fn merged(row: &EntryRow, p: &ArticleText) -> Result<Content, ProposalError> {
    if p.title.is_none()
        && p.excerpt.is_none()
        && p.body.is_none()
        && p.meta_title.is_none()
        && p.meta_description.is_none()
    {
        return Err(invalid("_", "field_required"));
    }
    let mut c = row.content();
    if let Some(t) = &p.title {
        c.title.clone_from(t);
    }
    if let Some(t) = &p.excerpt {
        c.excerpt.clone_from(t);
    }
    if let Some(t) = &p.body {
        c.body.clone_from(t);
    }
    if let Some(t) = &p.meta_title {
        c.meta_title = Some(t.clone());
    }
    if let Some(t) = &p.meta_description {
        c.meta_description = Some(t.clone());
    }
    let content = checked(&c)?;
    if row.status().is_live() {
        check_complete(Kind::Article, &content).map_err(|p| lift(p.into()))?;
    }
    Ok(content)
}

#[async_trait]
impl ProposalHandler for ProposalService {
    fn module(&self) -> &'static str {
        "cms"
    }

    fn kinds(&self) -> &'static [&'static str] {
        KINDS
    }

    /// What the admin routes ask for creating a draft and for editing an unpublished article.
    /// A live article is never edited by a proposal (only a revision is stored), so
    /// `cms.publish` is not needed to approve; restoring that revision needs it.
    fn decide_permission(&self, _kind: &str) -> &'static str {
        "cms.edit"
    }

    async fn validate(
        &self,
        conn: &mut PgConnection,
        kind: &str,
        target_id: Uuid,
        payload: &Value,
    ) -> Result<(), ProposalError> {
        if kind == ARTICLE_DRAFT_KIND {
            check_draft(conn, target_id, &parse(payload)?).await?;
        } else {
            let p: ArticleText = parse(payload)?;
            let row = article(conn, target_id, p.expected_version, false).await?;
            merged(&row, &p)?;
        }
        Ok(())
    }

    async fn apply(
        &self,
        conn: &mut PgConnection,
        kind: &str,
        target_id: Uuid,
        payload: &Value,
        approver: Uuid,
    ) -> Result<(), ProposalError> {
        if kind == ARTICLE_DRAFT_KIND {
            let p: ArticleDraft = parse(payload)?;
            let (content, group) = check_draft(conn, target_id, &p).await?;
            insert_entry(
                conn,
                Some(target_id),
                Kind::Article,
                p.locale,
                group,
                &content,
                approver,
            )
            .await
            .map_err(lift)?;
            return Ok(());
        }
        let p: ArticleText = parse(payload)?;
        // Lock the row, then re-check the version the author saw.
        let row = article(conn, target_id, p.expected_version, true).await?;
        let content = merged(&row, &p)?;
        if row.status().is_live() {
            // Live text is never replaced by a proposal: keep the proposed text as a revision
            // (the entry, its version and the public page do not change) for staff to restore.
            add_revision(conn, row.id, &content, approver, Origin::Proposed)
                .await
                .map_err(lift)?;
        } else {
            save_content(conn, &row, &content, approver, Origin::Save)
                .await
                .map_err(lift)?;
        }
        Ok(())
    }
}
