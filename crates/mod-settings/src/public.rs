//! The public view, built by the catalog. Cacheable: the catalog's `ETag`, 304 on
//! `If-None-Match`.

use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use kit_http::ApiError;

use crate::core::load_all;
use crate::util::{db_err, none_match};
use crate::{Settings, SettingsCatalog};

/// Short shared caching; a change shows up within a minute (maintenance flips included), so no
/// cache may serve it stale while it revalidates.
const CACHE: &str = "public, max-age=60";

pub(crate) async fn get<S, C>(
    State(state): State<S>,
    headers: HeaderMap,
) -> Result<Response, ApiError>
where
    C: SettingsCatalog,
    Settings<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let s = Settings::<C>::from_ref(&state);
    let mut conn = s.db().pool().acquire().await.map_err(db_err)?;
    let docs = load_all(&mut conn, &s.keys()).await.map_err(db_err)?;
    let view = s.catalog().public(&mut conn, docs).await?;
    let mut resp = if none_match(&headers, &view.etag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        Json(view.body).into_response()
    };
    if let Ok(v) = HeaderValue::from_str(&view.etag) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(CACHE));
    Ok(resp)
}
