//! Small helpers shared by the handlers.

use std::collections::{HashMap, HashSet};

use kit_db::Uuid;
use kit_http::ApiError;

/// Database failures are logged without parameters (template texts are not logged).
pub(crate) fn db_err(e: sqlx::Error) -> ApiError {
    ApiError::logged("notify database error", kit_db::Redacted(&e))
}

/// `user id -> display name` for the staff in one response: one directory call for the unique
/// ids, display names only (never an e-mail or phone), nothing when the port is not wired or
/// fails (the field is then absent).
pub(crate) async fn staff_names(n: &crate::Notify, ids: Vec<Uuid>) -> HashMap<Uuid, String> {
    let Some(port) = n.users() else {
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
        let mut conn = n
            .db()
            .pool()
            .acquire()
            .await
            .map_err(|e| kit_db::Redacted(&e).to_string())?;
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
            tracing::warn!(error = %e, "notify: staff names unavailable");
            HashMap::new()
        }
    }
}
