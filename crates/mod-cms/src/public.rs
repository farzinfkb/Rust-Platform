//! Public, cacheable endpoints. Only visible entries appear: `published`, or `scheduled` once
//! `publish_at` has passed. Drafts and archived entries answer 404, exactly like a missing slug.
//! Every answer with content carries an `ETag` (hash of the body) and a short `Cache-Control`; a matching
//! `If-None-Match` answers 304. Errors carry neither.

use std::collections::HashMap;

use axum::{
    extract::{FromRef, State},
    http::HeaderMap,
    response::Response,
};
use chrono::{DateTime, Utc};
use kit_api::{Page, PageQuery};
use kit_db::Uuid;
use kit_http::{ApiError, Path, Query as Qs};
use sqlx::PgConnection;

use crate::Cms;
use crate::model::{
    AuthorRef, Kind, Locale, PageOnly, PublicAuthor, PublicBanner, PublicBannerQuery, PublicEntry,
    PublicListQuery, PublicLocaleQuery, PublicMeta, PublicRedirect, PublicRedirectQuery,
    PublicSummary, Sitemap, SitemapItem, SitemapQuery, TranslationRef, path_for,
};
use crate::redirects;
use crate::store::{EFFECTIVE_AT, ENTRY_COLS, EntryRow, LIST_COLS, VISIBLE};
use crate::util::{
    SITEMAP_LIMIT, cached_json, db_err, locale_or_default, normalize_path, valid_path, valid_slug,
};

/// An entry plus its author's public fields.
#[derive(sqlx::FromRow)]
struct PubRow {
    #[sqlx(flatten)]
    e: EntryRow,
    author_slug: Option<String>,
    author_name: Option<String>,
    author_avatar: Option<String>,
}

const PUB_COLS: &str =
    "a.slug AS author_slug, a.name AS author_name, a.avatar_url AS author_avatar";

impl PubRow {
    fn author(&self) -> Option<AuthorRef> {
        Some(AuthorRef {
            slug: self.author_slug.clone()?,
            name: self.author_name.clone()?,
            avatar_url: self.author_avatar.clone(),
        })
    }

    fn summary(&self) -> PublicSummary {
        PublicSummary {
            id: self.e.id,
            locale: self.e.locale(),
            slug: self.e.slug.clone(),
            path: self.e.path(),
            title: self.e.title.clone(),
            excerpt: self.e.excerpt.clone(),
            author: self.author(),
            og_image_url: self.e.og_image_url.clone(),
            cover_image_url: self.e.cover_image_url.clone(),
            cover_image_alt: self.e.cover_image_alt.clone(),
            published_at: self.e.effective_at(),
            updated_at: self.e.updated_at,
        }
    }

    fn entry(&self, translations: Vec<TranslationRef>) -> PublicEntry {
        let e = &self.e;
        PublicEntry {
            id: e.id,
            kind: e.kind(),
            locale: e.locale(),
            slug: e.slug.clone(),
            path: e.path(),
            title: e.title.clone(),
            excerpt: e.excerpt.clone(),
            body: e.body.clone(),
            faq_items: e.faq_items.0.clone(),
            meta: PublicMeta {
                title: e.meta_title.clone(),
                description: e.meta_description.clone(),
                canonical_url: e.canonical_url.clone(),
                noindex: e.noindex,
                og_image_url: e.og_image_url.clone(),
                cover_image_url: e.cover_image_url.clone(),
                cover_image_alt: e.cover_image_alt.clone(),
            },
            author: self.author(),
            published_at: e.effective_at(),
            updated_at: e.updated_at,
            translations,
        }
    }
}

/// Visible translations of each group, keyed by group id (the entry's own locale is removed by
/// the caller).
async fn translations(
    conn: &mut PgConnection,
    groups: &[Uuid],
) -> Result<HashMap<Uuid, Vec<(Uuid, TranslationRef)>>, ApiError> {
    let rows: Vec<(Uuid, Uuid, String, String, String)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT e.translation_group, e.id, e.kind, e.locale, e.slug FROM cms.entries e
             WHERE e.translation_group = ANY($1) AND {VISIBLE} ORDER BY e.locale"
        )))
        .bind(groups)
        .fetch_all(&mut *conn)
        .await
        .map_err(db_err)?;
    let mut out: HashMap<Uuid, Vec<(Uuid, TranslationRef)>> = HashMap::new();
    for (group, id, kind, locale, slug) in rows {
        if let (Some(kind), Some(locale)) = (Kind::parse(&kind), Locale::parse(&locale)) {
            out.entry(group).or_default().push((
                id,
                TranslationRef {
                    locale,
                    path: path_for(kind, locale, &slug),
                    slug,
                },
            ));
        }
    }
    Ok(out)
}

fn others(
    map: &mut HashMap<Uuid, Vec<(Uuid, TranslationRef)>>,
    e: &EntryRow,
) -> Vec<TranslationRef> {
    map.remove(&e.translation_group)
        .unwrap_or_default()
        .into_iter()
        .filter(|(id, _)| *id != e.id)
        .map(|(_, t)| t)
        .collect()
}

fn page_of(q: &PageOnly) -> PageQuery {
    PageQuery {
        page: q.page,
        page_size: q.page_size,
    }
}

// ------------------------------------------------------------------ articles

pub(crate) async fn articles<S>(
    State(state): State<S>,
    headers: HeaderMap,
    Qs(q): Qs<PublicListQuery>,
) -> Result<Response, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let locale = locale_or_default(q.locale).as_str();
    let author = q.author.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let page = page_of(&PageOnly {
        page: q.page,
        page_size: q.page_size,
    });
    let filter = format!(
        "e.kind = 'article' AND e.locale = $1 AND {VISIBLE} AND ($2::text IS NULL OR a.slug = $2)"
    );
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM cms.entries e LEFT JOIN cms.authors a ON a.id = e.author_id
         WHERE {filter}"
    )))
    .bind(locale)
    .bind(author)
    .fetch_one(cms.db().pool())
    .await
    .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let rows: Vec<PubRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {LIST_COLS}, {PUB_COLS} FROM cms.entries e
         LEFT JOIN cms.authors a ON a.id = e.author_id WHERE {filter}
         ORDER BY {EFFECTIVE_AT} DESC, e.id DESC LIMIT $3 OFFSET $4"
    )))
    .bind(locale)
    .bind(author)
    .bind(page.limit())
    .bind(page.offset())
    .fetch_all(cms.db().pool())
    .await
    .map_err(db_err)?;
    let body = Page::new(rows.iter().map(PubRow::summary).collect(), count);
    cached_json(&headers, &body)
}

/// One visible entry of `kind` by slug in a locale, with its published translations.
async fn one(cms: &Cms, kind: Kind, slug: &str, locale: Locale) -> Result<PublicEntry, ApiError> {
    if !valid_slug(slug) {
        return Err(ApiError::not_found());
    }
    let mut conn = cms.db().pool().acquire().await.map_err(db_err)?;
    let row: PubRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTRY_COLS}, {PUB_COLS} FROM cms.entries e
         LEFT JOIN cms.authors a ON a.id = e.author_id
         WHERE e.kind = $1 AND e.locale = $2 AND e.slug = $3 AND {VISIBLE}"
    )))
    .bind(kind.as_str())
    .bind(locale.as_str())
    .bind(slug)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?
    .ok_or_else(ApiError::not_found)?;
    let mut map = translations(&mut conn, &[row.e.translation_group]).await?;
    let t = others(&mut map, &row.e);
    Ok(row.entry(t))
}

async fn by_slug<S>(
    state: S,
    headers: HeaderMap,
    kind: Kind,
    slug: String,
    q: PublicLocaleQuery,
) -> Result<Response, ApiError>
where
    Cms: FromRef<S>,
{
    let cms = Cms::from_ref(&state);
    let entry = one(&cms, kind, &slug, locale_or_default(q.locale)).await?;
    cached_json(&headers, &entry)
}

pub(crate) async fn article<S>(
    State(state): State<S>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Qs(q): Qs<PublicLocaleQuery>,
) -> Result<Response, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    by_slug(state, headers, Kind::Article, slug, q).await
}

pub(crate) async fn page<S>(
    State(state): State<S>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Qs(q): Qs<PublicLocaleQuery>,
) -> Result<Response, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    by_slug(state, headers, Kind::Page, slug, q).await
}

pub(crate) async fn faq_group<S>(
    State(state): State<S>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Qs(q): Qs<PublicLocaleQuery>,
) -> Result<Response, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    by_slug(state, headers, Kind::FaqGroup, slug, q).await
}

/// All visible FAQ groups of a locale with their questions, in a stable (slug) order.
pub(crate) async fn faq_groups<S>(
    State(state): State<S>,
    headers: HeaderMap,
    Qs(q): Qs<PublicListQuery>,
) -> Result<Response, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let locale = locale_or_default(q.locale).as_str();
    let page = page_of(&PageOnly {
        page: q.page,
        page_size: q.page_size,
    });
    let mut conn = cms.db().pool().acquire().await.map_err(db_err)?;
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM cms.entries e WHERE e.kind = 'faq_group' AND e.locale = $1 AND {VISIBLE}"
    )))
    .bind(locale)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let rows: Vec<PubRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTRY_COLS}, {PUB_COLS} FROM cms.entries e
         LEFT JOIN cms.authors a ON a.id = e.author_id
         WHERE e.kind = 'faq_group' AND e.locale = $1 AND {VISIBLE}
         ORDER BY e.slug, e.id LIMIT $2 OFFSET $3"
    )))
    .bind(locale)
    .bind(page.limit())
    .bind(page.offset())
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let groups: Vec<Uuid> = rows.iter().map(|r| r.e.translation_group).collect();
    let map = translations(&mut conn, &groups).await?;
    let results = rows
        .iter()
        .map(|r| {
            // A group's list is shared by its members: clone for each.
            let list = map.get(&r.e.translation_group).cloned().unwrap_or_default();
            let t = list
                .into_iter()
                .filter(|(id, _)| *id != r.e.id)
                .map(|(_, t)| t)
                .collect();
            r.entry(t)
        })
        .collect();
    cached_json(&headers, &Page::new(results, count))
}

// ------------------------------------------------------------------ banners

/// Most banners one placement shows.
const MAX_BANNERS: i64 = 100;

#[derive(sqlx::FromRow)]
struct BannerRow {
    placement: String,
    image_url: String,
    mobile_image_url: Option<String>,
    link_url: Option<String>,
    alt: String,
    sort_order: i32,
}

pub(crate) async fn banners<S>(
    State(state): State<S>,
    headers: HeaderMap,
    Qs(q): Qs<PublicBannerQuery>,
) -> Result<Response, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let locale = locale_or_default(q.locale);
    let rows: Vec<BannerRow> = sqlx::query_as(
        "SELECT placement, image_url, mobile_image_url, link_url, alt, sort_order
         FROM cms.banners
         WHERE placement = $1 AND locale = $2 AND active
           AND (active_from IS NULL OR active_from <= now())
           AND (active_until IS NULL OR active_until > now())
         ORDER BY sort_order, created_at, id LIMIT $3",
    )
    .bind(q.placement.trim())
    .bind(locale.as_str())
    .bind(MAX_BANNERS)
    .fetch_all(cms.db().pool())
    .await
    .map_err(db_err)?;
    let items: Vec<PublicBanner> = rows
        .into_iter()
        .map(|r| PublicBanner {
            placement: r.placement,
            locale,
            image_url: r.image_url,
            mobile_image_url: r.mobile_image_url,
            link_url: r.link_url,
            alt: r.alt,
            sort_order: r.sort_order,
        })
        .collect();
    let count = items.len() as i64;
    cached_json(&headers, &Page::new(items, count))
}

// ------------------------------------------------------------------ authors

#[derive(sqlx::FromRow)]
struct AuthorRow {
    slug: String,
    name: String,
    bio: String,
    avatar_url: Option<String>,
    article_count: i64,
    locales: Vec<String>,
}

impl From<AuthorRow> for PublicAuthor {
    fn from(r: AuthorRow) -> Self {
        PublicAuthor {
            slug: r.slug,
            name: r.name,
            bio: r.bio,
            avatar_url: r.avatar_url,
            article_count: r.article_count,
            locales: r.locales.iter().filter_map(|l| Locale::parse(l)).collect(),
        }
    }
}

/// The authors `from` yields, with what each has published.
fn author_select(from: &str) -> String {
    format!(
        "SELECT a.slug, a.name, a.bio, a.avatar_url, p.article_count, p.locales
           FROM {from} a CROSS JOIN LATERAL
             (SELECT count(*) AS article_count,
                     COALESCE(array_agg(DISTINCT e.locale ORDER BY e.locale), '{{}}') AS locales
                FROM cms.entries e
               WHERE e.author_id = a.id AND e.kind = 'article' AND {VISIBLE}) p"
    )
}

pub(crate) async fn authors<S>(
    State(state): State<S>,
    headers: HeaderMap,
    Qs(q): Qs<PageOnly>,
) -> Result<Response, ApiError>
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
    // The page is cut before the articles are counted.
    let paged = author_select("(SELECT * FROM cms.authors ORDER BY name, id LIMIT $1 OFFSET $2)");
    let rows: Vec<AuthorRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{paged} ORDER BY a.name, a.id"
    )))
    .bind(page.limit())
    .bind(page.offset())
    .fetch_all(cms.db().pool())
    .await
    .map_err(db_err)?;
    cached_json(
        &headers,
        &Page::new(rows.into_iter().map(PublicAuthor::from).collect(), count),
    )
}

pub(crate) async fn author<S>(
    State(state): State<S>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Result<Response, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let row: AuthorRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{} WHERE a.slug = $1",
        author_select("cms.authors")
    )))
    .bind(&slug)
    .fetch_optional(cms.db().pool())
    .await
    .map_err(db_err)?
    .ok_or_else(ApiError::not_found)?;
    cached_json(&headers, &PublicAuthor::from(row))
}

// ------------------------------------------------------------------ redirects, sitemap

/// `GET /public/redirects?path=`: where an old path now lives (404 when nowhere).
pub(crate) async fn redirect<S>(
    State(state): State<S>,
    headers: HeaderMap,
    Qs(q): Qs<PublicRedirectQuery>,
) -> Result<Response, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let path = normalize_path(&q.path);
    if !valid_path(&path) {
        return Err(ApiError::validation().field("path", "field_invalid"));
    }
    let mut conn = cms.db().pool().acquire().await.map_err(db_err)?;
    let row = redirects::lookup(&mut conn, &path)
        .await?
        .ok_or_else(ApiError::not_found)?;
    cached_json(
        &headers,
        &PublicRedirect {
            from_path: row.0,
            to_path: row.1,
            status_code: row.2,
        },
    )
}

/// `GET /public/sitemap`: slug and real lastmod per visible, indexable entry and locale.
/// `noindex` entries are left out; articles and pages unless `kind` says otherwise.
pub(crate) async fn sitemap<S>(
    State(state): State<S>,
    headers: HeaderMap,
    Qs(q): Qs<SitemapQuery>,
) -> Result<Response, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let rows: Vec<(String, String, String, Uuid, DateTime<Utc>)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT e.kind, e.locale, e.slug, e.translation_group,
                    GREATEST(e.updated_at, COALESCE(e.publish_at, e.updated_at)) AS lastmod
             FROM cms.entries e
             WHERE {VISIBLE} AND NOT e.noindex
               AND ($1::text IS NULL OR e.locale = $1)
               AND (($2::text IS NULL AND e.kind IN ('article', 'page')) OR e.kind = $2)
             ORDER BY e.kind, e.locale, e.slug LIMIT {SITEMAP_LIMIT}"
        )))
        .bind(q.locale.map(Locale::as_str))
        .bind(q.kind.map(Kind::as_str))
        .fetch_all(cms.db().pool())
        .await
        .map_err(db_err)?;
    let items = rows
        .into_iter()
        .filter_map(|(kind, locale, slug, group, lastmod)| {
            let (kind, locale) = (Kind::parse(&kind)?, Locale::parse(&locale)?);
            Some(SitemapItem {
                path: path_for(kind, locale, &slug),
                kind,
                locale,
                slug,
                lastmod,
                translation_group: group,
            })
        })
        .collect();
    cached_json(&headers, &Sitemap { items })
}
