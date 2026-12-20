//! Extractors and small helpers shared by the handlers.

use std::collections::{HashMap, HashSet};

use axum::{
    extract::{FromRequestParts, Query},
    http::{HeaderMap, StatusCode, header, request::Parts},
};
use kit_api::Principal;
use kit_db::Uuid;
use kit_http::ApiError;
use sqlx::PgConnection;

use crate::model::{SiteBrand, SiteBrandOut};
use serde::de::DeserializeOwned;

/// The signed-in staff member as the auth layer resolved it.
pub(crate) struct Caller {
    user: Option<Uuid>,
    perms: std::collections::BTreeSet<String>,
}

impl Caller {
    /// Whether the principal holds `perm`.
    pub fn has(&self, perm: &str) -> bool {
        self.perms.contains(perm)
    }

    /// The user id (401 otherwise; the routes already enforce a permission).
    pub fn user(&self) -> Result<Uuid, ApiError> {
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
        let principal = parts.extensions.get::<Principal>();
        let user = principal
            .and_then(|p| p.user_id.as_deref())
            .and_then(|s| Uuid::parse_str(s).ok());
        let perms = principal.map(|p| p.permissions.clone()).unwrap_or_default();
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
            Err(_) => Err(ApiError::validation().field("query", "setting_invalid")),
        }
    }
}

/// Database failures are logged without parameters (setting values are not logged).
pub(crate) fn db_err(e: sqlx::Error) -> ApiError {
    tracing::error!(error = %e, "settings database error");
    ApiError::internal()
}

pub(crate) fn precondition_failed() -> ApiError {
    ApiError::new(
        StatusCode::PRECONDITION_FAILED,
        "precondition_failed",
        "The settings changed meanwhile; reload them.",
    )
}

/// The group version in `If-Match`: absent is 428, anything that is not one of our ETags
/// (including `*`) is 412. Settings are replaced whole, so a blind overwrite is not allowed.
pub(crate) fn if_match(headers: &HeaderMap) -> Result<i32, ApiError> {
    let raw = headers.get(header::IF_MATCH).ok_or_else(|| {
        ApiError::new(
            StatusCode::PRECONDITION_REQUIRED,
            "precondition_required",
            "If-Match header is required.",
        )
    })?;
    raw.to_str()
        .ok()
        .map(|s| s.trim().trim_start_matches("W/").trim_matches('"'))
        .and_then(|s| s.parse::<i32>().ok())
        .filter(|v| *v >= 1)
        .ok_or_else(precondition_failed)
}

/// `ETag` text of a group version.
pub(crate) fn etag(version: i32) -> String {
    format!("\"{version}\"")
}

/// Does `If-None-Match` name `tag` (or `*`)? Weak validators compare equal here.
pub(crate) fn none_match(headers: &HeaderMap, tag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.trim() == "*"
                || v.split(',')
                    .any(|t| t.trim().trim_start_matches("W/") == tag)
        })
}

/// `user id -> display name` for the staff shown in a response: one directory call for the
/// unique ids, display names only (never an e-mail or phone), nothing when the port is not wired
/// or fails (the field is then absent).
pub(crate) async fn staff_names(s: &crate::Settings, ids: Vec<Uuid>) -> HashMap<Uuid, String> {
    let Some(port) = s.users() else {
        return HashMap::new();
    };
    let ids: Vec<Uuid> = ids
        .into_iter()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if ids.is_empty() {
        return HashMap::new();
    }
    let found = async {
        let mut conn = s.db().pool().acquire().await.map_err(|e| e.to_string())?;
        port.summaries(&mut conn, &ids)
            .await
            .map_err(|e| e.to_string())
    }
    .await;
    match found {
        Ok(v) => v
            .into_iter()
            .filter_map(|u| {
                let name = u.display_name?.trim().to_owned();
                (!name.is_empty()).then_some((u.id, name))
            })
            .collect(),
        Err(e) => {
            tracing::warn!(error = %e, "settings: staff names unavailable");
            HashMap::new()
        }
    }
}

/// The brand with `logo_url` / `favicon_url` resolved through the media port in one query
/// (inside the caller's connection). Absent when the port is not wired, an id is unset, the
/// object is not ready and public, or the lookup fails (logged as a warning).
pub(crate) async fn resolve_brand(
    s: &crate::Settings,
    conn: &mut PgConnection,
    brand: SiteBrand,
) -> SiteBrandOut {
    let ids: Vec<Uuid> = [brand.logo_media_id, brand.favicon_media_id]
        .into_iter()
        .flatten()
        .collect();
    let mut urls = HashMap::new();
    if let (Some(port), false) = (s.media(), ids.is_empty()) {
        match port.public_media(conn, &ids).await {
            Ok(found) => urls = found,
            Err(e) => tracing::warn!(error = %e, "settings: brand image urls unavailable"),
        }
    }
    let logo = brand.logo_media_id.and_then(|i| urls.get(&i));
    let favicon = brand.favicon_media_id.and_then(|i| urls.get(&i));
    SiteBrandOut::new(brand, logo, favicon)
}

/// Purposes whose uploads a brand image may be: public image purposes that only staff can
/// upload (`settings.manage` for `brand_image`, `cms.edit`, `catalog.edit`). `avatar` is public
/// too but any signed-in user can upload one, so it is not accepted.
const BRAND_IMAGE_PURPOSES: [&str; 3] = ["brand_image", "cms_image", "catalog_image"];

/// Field keys (`logo_media_id`, `favicon_media_id`) of `brand` whose id is not a ready upload
/// of a [`BRAND_IMAGE_PURPOSES`] purpose. Empty when the media port is not wired.
pub(crate) async fn bad_brand_media(
    s: &crate::Settings,
    conn: &mut PgConnection,
    brand: &SiteBrand,
) -> Result<Vec<&'static str>, ApiError> {
    let Some(port) = s.media() else {
        return Ok(Vec::new());
    };
    let mut bad = Vec::new();
    for (field, id) in [
        ("logo_media_id", brand.logo_media_id),
        ("favicon_media_id", brand.favicon_media_id),
    ] {
        let Some(id) = id else { continue };
        let mut ok = false;
        for purpose in BRAND_IMAGE_PURPOSES {
            match port.ready_of_purpose(conn, purpose, id).await {
                Ok(true) => {
                    ok = true;
                    break;
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::error!(error = %e, "settings: media lookup failed");
                    return Err(ApiError::internal());
                }
            }
        }
        if !ok {
            bad.push(field);
        }
    }
    Ok(bad)
}
