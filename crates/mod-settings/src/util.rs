//! Small helpers shared by the handlers.

use std::collections::{HashMap, HashSet};

use axum::http::{HeaderMap, header};
use kit_db::Uuid;
use kit_http::ApiError;
use sqlx::{Connection, PgConnection};

/// Database failures are logged without parameters (setting values are not logged).
pub(crate) fn db_err(e: sqlx::Error) -> ApiError {
    ApiError::logged("settings database error", e)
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
