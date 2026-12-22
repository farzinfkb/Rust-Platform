//! Extractors and small helpers shared by the handlers.

use std::collections::{HashMap, HashSet};

use axum::{
    extract::{FromRequestParts, Query},
    http::{HeaderMap, StatusCode, header, request::Parts},
};
use kit_api::Principal;
use kit_db::Uuid;
use kit_http::ApiError;
use sqlx::{Connection, PgConnection};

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
/// or fails (the field is then absent). Runs on the caller's connection: taking a second one from
/// the pool while holding the first deadlocks a busy pool. The savepoint keeps a failed lookup
/// from aborting the caller's transaction.
pub(crate) async fn staff_names<C>(
    s: &crate::Settings<C>,
    conn: &mut PgConnection,
    ids: Vec<Uuid>,
) -> HashMap<Uuid, String> {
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
        let mut sp = conn.begin().await.map_err(|e| e.to_string())?;
        let found = port
            .summaries(&mut sp, &ids)
            .await
            .map_err(|e| e.to_string())?;
        sp.commit().await.map_err(|e| e.to_string())?;
        Ok::<_, String>(found)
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
