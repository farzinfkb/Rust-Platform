//! Staff endpoints for banners. One that is or becomes active also needs `cms.publish`.

use axum::{
    Json,
    extract::{FromRef, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_api::{Caller, Page, PageQuery};
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody, Path, Query as Qs, created};
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::Cms;
use crate::audit_source::{self, Object};
use crate::entries::PUBLISH;
use crate::model::{BannerInput, BannerListQuery, BannerUpdate, BannerView, Locale};
use crate::util::{CmsRules, MAX_ALT, MAX_SORT, Problems, conflict, db_err, valid_placement};

const BANNER_COLS: &str = "id, placement, locale, image_url, mobile_image_url, link_url, alt,
    sort_order, active, active_from, active_until, version, created_at, updated_at";

#[derive(sqlx::FromRow)]
struct BannerRow {
    id: Uuid,
    placement: String,
    locale: String,
    image_url: String,
    mobile_image_url: Option<String>,
    link_url: Option<String>,
    alt: String,
    sort_order: i32,
    active: bool,
    active_from: Option<DateTime<Utc>>,
    active_until: Option<DateTime<Utc>>,
    version: i32,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl From<BannerRow> for BannerView {
    fn from(r: BannerRow) -> Self {
        BannerView {
            id: r.id,
            placement: r.placement,
            locale: Locale::parse(&r.locale).unwrap_or(Locale::Fa),
            image_url: r.image_url,
            mobile_image_url: r.mobile_image_url,
            link_url: r.link_url,
            alt: r.alt,
            sort_order: r.sort_order,
            active: r.active,
            active_from: r.active_from,
            active_until: r.active_until,
            version: r.version,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

fn check_banner(b: &BannerInput) -> Result<BannerInput, ApiError> {
    let mut p = Problems::default();
    let placement = b.placement.trim().to_owned();
    if placement.is_empty() {
        p.add("placement", "field_required");
    } else if !valid_placement(&placement) {
        p.add("placement", "field_invalid");
    }
    let image_url = p.url("image_url", &b.image_url);
    let mobile_image_url = p.opt_url("mobile_image_url", b.mobile_image_url.as_deref());
    let link_url = p.opt_url("link_url", b.link_url.as_deref());
    let alt = b.alt.trim().to_owned();
    p.raw("alt", &alt, MAX_ALT);
    if !(0..=MAX_SORT).contains(&b.sort_order) {
        p.add("sort_order", "field_invalid");
    }
    if let (Some(from), Some(until)) = (b.active_from, b.active_until)
        && from >= until
    {
        p.add("active_until", "field_invalid");
    }
    p.done()?;
    Ok(BannerInput {
        placement,
        locale: b.locale,
        image_url,
        mobile_image_url,
        link_url,
        alt,
        sort_order: b.sort_order,
        active: b.active,
        active_from: b.active_from,
        active_until: b.active_until,
    })
}

/// The fields of a trail row: everything the public site is built from.
fn banner_fields(r: &BannerRow) -> Value {
    json!({
        "placement": r.placement, "locale": r.locale, "image_url": r.image_url,
        "mobile_image_url": r.mobile_image_url, "link_url": r.link_url, "alt": r.alt,
        "sort_order": r.sort_order, "active": r.active, "active_from": r.active_from,
        "active_until": r.active_until,
    })
}

/// The banner as it is, locked until the transaction ends.
async fn lock_banner(conn: &mut PgConnection, id: Uuid) -> Result<BannerRow, ApiError> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {BANNER_COLS} FROM cms.banners WHERE id = $1 FOR UPDATE"
    )))
    .bind(id)
    .fetch_optional(conn)
    .await
    .map_err(db_err)?
    .ok_or_else(ApiError::not_found)
}

pub(crate) async fn banners_list<S>(
    State(state): State<S>,
    Qs(q): Qs<BannerListQuery>,
) -> Result<Json<Page<BannerView>>, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let page = PageQuery {
        page: q.page,
        page_size: q.page_size,
    };
    let placement = q
        .placement
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let locale = q.locale.map(Locale::as_str);
    const FILTER: &str =
        "($1::text IS NULL OR placement = $1) AND ($2::text IS NULL OR locale = $2)";
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM cms.banners WHERE {FILTER}"
    )))
    .bind(placement)
    .bind(locale)
    .fetch_one(cms.db().pool())
    .await
    .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let rows: Vec<BannerRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {BANNER_COLS} FROM cms.banners WHERE {FILTER}
         ORDER BY placement, locale, sort_order, id LIMIT $3 OFFSET $4"
    )))
    .bind(placement)
    .bind(locale)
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

pub(crate) async fn banner_get<S>(
    State(state): State<S>,
    Path(id): Path<Uuid>,
) -> Result<Json<BannerView>, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let row: BannerRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {BANNER_COLS} FROM cms.banners WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(cms.db().pool())
    .await
    .map_err(db_err)?
    .ok_or_else(ApiError::not_found)?;
    Ok(Json(row.into()))
}

pub(crate) async fn banner_create<S>(
    State(state): State<S>,
    caller: Caller,
    JsonBody(body): JsonBody<BannerInput>,
) -> Result<Response, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let actor = caller.user()?;
    if body.active {
        caller.require(PUBLISH)?;
    }
    let b = check_banner(&body)?;
    let mut tx = cms.db().pool().begin().await.map_err(db_err)?;
    let row: BannerRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO cms.banners (id, placement, locale, image_url, mobile_image_url, link_url,
           alt, sort_order, active, active_from, active_until)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) RETURNING {BANNER_COLS}"
    )))
    .bind(kit_db::new_id())
    .bind(&b.placement)
    .bind(b.locale.as_str())
    .bind(&b.image_url)
    .bind(&b.mobile_image_url)
    .bind(&b.link_url)
    .bind(&b.alt)
    .bind(b.sort_order)
    .bind(b.active)
    .bind(b.active_from)
    .bind(b.active_until)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_err)?;
    let after = Some(banner_fields(&row));
    audit_source::record(&mut tx, actor, Object::Banner, row.id, None, after).await?;
    tx.commit().await.map_err(db_err)?;
    let view = BannerView::from(row);
    Ok(created(
        &format!("/api/v1/admin/cms/banners/{}", view.id),
        view,
    ))
}

pub(crate) async fn banner_update<S>(
    State(state): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
    JsonBody(body): JsonBody<BannerUpdate>,
) -> Result<Json<BannerView>, ApiError>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let cms = Cms::from_ref(&state);
    let actor = caller.user()?;
    let (version, input) = body.input();
    if input.active {
        caller.require(PUBLISH)?;
    }
    let b = check_banner(&input)?;
    let mut tx = cms.db().pool().begin().await.map_err(db_err)?;
    let before = lock_banner(&mut tx, id).await?;
    if before.active {
        caller.require(PUBLISH)?;
    }
    let row: Option<BannerRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "UPDATE cms.banners SET placement = $3, locale = $4, image_url = $5, mobile_image_url = $6,
           link_url = $7, alt = $8, sort_order = $9, active = $10, active_from = $11,
           active_until = $12, version = version + 1, updated_at = now()
         WHERE id = $1 AND version = $2 RETURNING {BANNER_COLS}"
    )))
    .bind(id)
    .bind(version)
    .bind(&b.placement)
    .bind(b.locale.as_str())
    .bind(&b.image_url)
    .bind(&b.mobile_image_url)
    .bind(&b.link_url)
    .bind(&b.alt)
    .bind(b.sort_order)
    .bind(b.active)
    .bind(b.active_from)
    .bind(b.active_until)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?;
    let row = row.ok_or_else(|| conflict("version_conflict"))?;
    let (old, new) = (banner_fields(&before), banner_fields(&row));
    audit_source::record(&mut tx, actor, Object::Banner, id, Some(old), Some(new)).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(Json(row.into()))
}

pub(crate) async fn banner_delete<S>(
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
    let before = lock_banner(&mut tx, id).await?;
    if before.active {
        caller.require(PUBLISH)?;
    }
    sqlx::query("DELETE FROM cms.banners WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    let before = Some(banner_fields(&before));
    audit_source::record(&mut tx, actor, Object::Banner, id, before, None).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
