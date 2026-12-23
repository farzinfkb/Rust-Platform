//! Small helpers shared by the handlers.

use std::collections::{HashMap, HashSet};

use axum::http::{HeaderMap, header};
use kit_db::Uuid;
use kit_http::ApiError;
use sqlx::{Connection, PgConnection};

/// Database failures are logged without parameters (setting values are not logged).
pub(crate) fn db_err(e: sqlx::Error) -> ApiError {
    ApiError::logged("settings database error", kit_db::Redacted(&e))
}

/// An entity tag without its weakness mark.
fn opaque(tag: &str) -> &str {
    tag.strip_prefix("W/").unwrap_or(tag)
}

/// Does `If-None-Match`, in any of its lines, name `tag` (or `*`)? A weak validator on either side
/// compares equal here.
pub(crate) fn none_match(headers: &HeaderMap, tag: &str) -> bool {
    let tag = opaque(tag);
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|t| t == "*" || opaque(t) == tag)
}

/// `user id -> display name` for the staff shown in a response: one directory call for the
/// unique ids, display names only (never an e-mail or phone), nothing when the port is not wired
/// or fails (the field is then absent). Runs on the caller's connection: taking a second one from
/// the pool while holding the first deadlocks a busy pool. Inside a transaction a savepoint keeps a
/// failed lookup from aborting it; without one there is nothing to protect.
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
        if !conn.is_in_transaction() {
            return port.summaries(conn, &ids).await.map_err(|e| e.to_string());
        }
        let mut sp = conn
            .begin()
            .await
            .map_err(|e| kit_db::Redacted(&e).to_string())?;
        let found = port
            .summaries(&mut sp, &ids)
            .await
            .map_err(|e| e.to_string())?;
        sp.commit()
            .await
            .map_err(|e| kit_db::Redacted(&e).to_string())?;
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

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn a_tag_is_found_in_every_line_weak_or_strong() {
        let sent = |lines: &[&'static str]| {
            let mut h = HeaderMap::new();
            for l in lines {
                h.append(header::IF_NONE_MATCH, HeaderValue::from_static(l));
            }
            h
        };
        for lines in [
            &["\"a\""][..],
            &["W/\"a\""],
            &["\"x\", W/\"a\""],
            &["\"x\"", "\"a\""],
            &[" * "],
        ] {
            assert!(none_match(&sent(lines), "\"a\""), "{lines:?}");
            assert!(none_match(&sent(lines), "W/\"a\""), "{lines:?}");
        }
        for lines in [&[][..], &["\"x\""], &["a"], &["\"x\"", "\"y\""]] {
            assert!(!none_match(&sent(lines), "\"a\""), "{lines:?}");
        }
    }
}
