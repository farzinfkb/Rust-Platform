//! The public view: brand, contact and the public part of commerce. Cacheable: the `ETag` is
//! built from the group versions and the resolved logo/favicon URLs; `If-None-Match` answers 304.

use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use kit_http::ApiError;

use crate::Settings;
use crate::core::load_all;
use crate::util::{db_err, none_match, resolve_brand};

/// Short shared caching; a change shows up within a minute (maintenance flips included).
const CACHE: &str = "public, max-age=60, stale-while-revalidate=300";

pub(crate) async fn get<S>(State(state): State<S>, headers: HeaderMap) -> Result<Response, ApiError>
where
    Settings: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let s = Settings::from_ref(&state);
    let mut conn = s.db().pool().acquire().await.map_err(db_err)?;
    let all = load_all(&mut conn).await.map_err(db_err)?;
    let brand = resolve_brand(&s, &mut conn, all.brand.value.clone()).await;
    let rates = display_rates(&s, &mut conn, &all).await;
    let tag = all.public_etag(&brand, &rates);
    let mut resp = if none_match(&headers, &tag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        Json(all.public_view(brand, rates)).into_response()
    };
    if let Ok(v) = HeaderValue::from_str(&tag) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(CACHE));
    Ok(resp)
}

/// Active pricing rates of the non-IRR currencies chosen in `locale_currencies` (decisions §92).
/// A lookup error or a missing rate leaves that currency out: the page still renders in toman.
async fn display_rates(
    s: &Settings,
    conn: &mut sqlx::PgConnection,
    all: &crate::core::AllGroups,
) -> std::collections::BTreeMap<String, i64> {
    let mut out = std::collections::BTreeMap::new();
    let (Some(lc), Some(rates)) = (all.commerce.value.locale_currencies.as_ref(), s.rates()) else {
        return out;
    };
    for (_, code) in lc.entries() {
        let Some(cur) = kit_money::Currency::from_code(code) else {
            continue;
        };
        if cur == kit_money::Currency::Irr || out.contains_key(code) {
            continue;
        }
        match rates.rials_per_unit(&mut *conn, cur).await {
            Ok(Some(q)) if q.rials_per_unit > 0 => {
                out.insert(code.to_owned(), q.rials_per_unit);
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e.0, "settings display rate lookup"),
        }
    }
    out
}
