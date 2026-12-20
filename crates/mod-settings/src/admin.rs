//! Staff endpoints: read all groups (`settings.view`), replace one (`settings.manage`), audit.

use axum::{
    Json,
    extract::{FromRef, Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_api::{Page, PageQuery};
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody};
use kit_money::Currency;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::core::{AllGroups, load_all, replace_group};
use crate::model::{
    AdminSiteSettings, SiteAuditEntry, SiteAuditQuery, SiteBrand, SiteBrandOut, SiteCommerce,
    SiteContact, SiteGroup,
};
use crate::util::{
    Caller, Qs, bad_brand_media, db_err, etag, if_match, resolve_brand, staff_names,
};
use crate::{Settings, validate};

pub(crate) async fn get_all<S>(State(state): State<S>) -> Result<Json<AdminSiteSettings>, ApiError>
where
    Settings: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let s = Settings::from_ref(&state);
    let mut conn = s.db().pool().acquire().await.map_err(db_err)?;
    let all = load_all(&mut conn).await.map_err(db_err)?;
    let brand = resolve_brand(&s, &mut conn, all.brand.value.clone()).await;
    Ok(Json(named_view(&s, all, brand).await))
}

/// The admin document with `updated_by_name` filled by one directory lookup for the (at most
/// three) unique ids.
async fn named_view(s: &Settings, all: AllGroups, brand: SiteBrandOut) -> AdminSiteSettings {
    let ids = [
        all.brand.updated_by,
        all.contact.updated_by,
        all.commerce.updated_by,
    ]
    .into_iter()
    .flatten()
    .collect();
    let names = staff_names(s, ids).await;
    let mut v = all.admin_view(brand);
    v.brand.updated_by_name = v.brand.updated_by.and_then(|u| names.get(&u).cloned());
    v.contact.updated_by_name = v.contact.updated_by.and_then(|u| names.get(&u).cloned());
    v.commerce.updated_by_name = v.commerce.updated_by.and_then(|u| names.get(&u).cloned());
    v
}

/// A body that does not fit the group's type (wrong shape, unknown field) is 422 on `body`.
fn parse<T: DeserializeOwned>(body: Value) -> Result<T, ApiError> {
    serde_json::from_value(body)
        .map_err(|_| ApiError::validation().field("body", "setting_invalid"))
}

pub(crate) async fn put_group<S>(
    State(state): State<S>,
    caller: Caller,
    headers: HeaderMap,
    Path(group): Path<String>,
    JsonBody(body): JsonBody<Value>,
) -> Result<Response, ApiError>
where
    Settings: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let s = Settings::from_ref(&state);
    let actor = caller.user()?;
    let group = SiteGroup::parse(&group).ok_or_else(ApiError::not_found)?;
    let expected = if_match(&headers)?;

    let mut tx = s.db().pool().begin().await.map_err(db_err)?;
    // Validate before taking the row lock; the version check happens under the lock.
    let replaced = match group {
        SiteGroup::Brand => {
            let v = validate::brand(parse::<SiteBrand>(body)?)?;
            let bad = bad_brand_media(&s, &mut tx, &v).await?;
            if !bad.is_empty() {
                return Err(bad
                    .into_iter()
                    .fold(ApiError::validation(), |e, f| e.field(f, "setting_invalid")));
            }
            replace_group(&mut tx, group, actor, expected, &v).await?
        }
        SiteGroup::Contact => {
            let v = validate::contact(parse::<SiteContact>(body)?)?;
            replace_group(&mut tx, group, actor, expected, &v).await?
        }
        SiteGroup::Commerce => {
            let v = validate::commerce(parse::<SiteCommerce>(body)?)?;
            unavailable_currencies(&s, &mut tx, &v).await?;
            replace_group(&mut tx, group, actor, expected, &v).await?
        }
    };
    let all = load_all(&mut tx).await.map_err(db_err)?;
    let brand = resolve_brand(&s, &mut tx, all.brand.value.clone()).await;
    tx.commit().await.map_err(db_err)?;
    if replaced.changed {
        tracing::info!(actor = %actor, group = group.key(), version = replaced.version, "settings changed");
    }
    let mut resp = (StatusCode::OK, Json(named_view(&s, all, brand).await)).into_response();
    if let Ok(v) = HeaderValue::from_str(&etag(replaced.version)) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    Ok(resp)
}

/// Every chosen display currency must be `IRR` or have an active pricing rate (422
/// `setting_currency_unavailable` per locale). Without the rate port only `IRR` passes.
async fn unavailable_currencies(
    s: &Settings,
    conn: &mut sqlx::PgConnection,
    c: &SiteCommerce,
) -> Result<(), ApiError> {
    let Some(lc) = c.locale_currencies.as_ref() else {
        return Ok(());
    };
    let mut err = ApiError::validation();
    let mut bad = false;
    for (locale, code) in lc.entries() {
        let Some(cur) = Currency::from_code(code) else {
            continue; // already refused by the pure validation
        };
        let ok = if cur == Currency::Irr {
            true
        } else if let Some(rates) = s.rates() {
            match rates.rials_per_unit(&mut *conn, cur).await {
                Ok(q) => q.is_some(),
                Err(e) => {
                    tracing::error!(error = %e.0, "settings rate lookup");
                    return Err(ApiError::internal());
                }
            }
        } else {
            false
        };
        if !ok {
            err = err.field(
                format!("locale_currencies.{locale}"),
                "setting_currency_unavailable",
            );
            bad = true;
        }
    }
    if bad { Err(err) } else { Ok(()) }
}

#[derive(sqlx::FromRow)]
struct AuditRow {
    id: Uuid,
    group_key: String,
    actor_id: Uuid,
    before: Value,
    after: Value,
    at: DateTime<Utc>,
}

pub(crate) async fn audit<S>(
    State(state): State<S>,
    Qs(q): Qs<SiteAuditQuery>,
) -> Result<Json<Page<SiteAuditEntry>>, ApiError>
where
    Settings: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let s = Settings::from_ref(&state);
    let page = PageQuery {
        page: q.page.page,
        page_size: q.page.page_size,
    };
    let order_by = match q.ordering.as_deref().unwrap_or("-at") {
        "-at" => "at DESC, id DESC",
        "at" => "at ASC, id ASC",
        _ => return Err(ApiError::validation().field("ordering", "setting_invalid")),
    };
    let group = q.group.map(SiteGroup::key);
    const FILTER: &str =
        "($1::text IS NULL OR group_key = $1) AND ($2::uuid IS NULL OR actor_id = $2)";
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM settings.audit WHERE {FILTER}"
    )))
    .bind(group)
    .bind(q.actor_id)
    .fetch_one(s.db().pool())
    .await
    .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    // `order_by` is picked from the fixed list above, never from user text.
    let rows: Vec<AuditRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id, group_key, actor_id, before, after, at FROM settings.audit
          WHERE {FILTER} ORDER BY {order_by} LIMIT $3 OFFSET $4"
    )))
    .bind(group)
    .bind(q.actor_id)
    .bind(page.limit())
    .bind(page.offset())
    .fetch_all(s.db().pool())
    .await
    .map_err(db_err)?;
    let names = staff_names(&s, rows.iter().map(|r| r.actor_id).collect()).await;
    let results = rows
        .into_iter()
        .filter_map(|r| {
            Some(SiteAuditEntry {
                id: r.id,
                group: SiteGroup::parse(&r.group_key)?,
                actor_id: r.actor_id,
                actor_name: names.get(&r.actor_id).cloned(),
                before: r.before,
                after: r.after,
                at: r.at,
            })
        })
        .collect();
    Ok(Json(Page::new(results, count)))
}
