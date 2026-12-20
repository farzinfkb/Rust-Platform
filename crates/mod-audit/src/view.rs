//! Handlers: the merged list and its CSV twin.

use axum::{
    Json,
    extract::{FromRef, FromRequestParts, Query, State},
    http::request::Parts,
    response::Response,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, SecondsFormat, Utc};
use kit_api::Principal;
use kit_db::Uuid;
use kit_http::{ApiError, csv};
use ports::audit::{AuditCursor, AuditEntry, AuditFilter};
use serde::de::DeserializeOwned;

use crate::{
    Audit, DEFAULT_LIMIT, EXPORT_MAX_ROWS, MAX_LIMIT,
    http_log::HttpFilter,
    model::{
        AuditActor, AuditActorList, AuditExportQuery, AuditItem, AuditKinds, AuditPage, AuditQuery,
        HttpLogItem, HttpLogPage, HttpLogQuery,
    },
};

/// `axum::extract::Query` with rejections in the error envelope.
pub(crate) struct Qs<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequestParts<S> for Qs<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(v)) => Ok(Qs(v)),
            Err(_) => Err(ApiError::validation().field("query", "field_invalid")),
        }
    }
}

fn bad(field: &'static str) -> ApiError {
    ApiError::validation().field(field, "field_invalid")
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    tracing::error!(error = %e, "audit viewer failed");
    ApiError::internal()
}

fn ident(s: &str, max: usize, dots: bool) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || (dots && c == '.'))
}

/// A parsed set of filters.
pub(crate) struct Parsed {
    pub filter: AuditFilter,
    pub sources: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn parse(
    audit: &Audit,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    actor: Option<Uuid>,
    source: Option<&str>,
    action: Option<&str>,
    object: Option<&str>,
) -> Result<Parsed, ApiError> {
    if let (Some(f), Some(t)) = (from, to)
        && f >= t
    {
        return Err(bad("to"));
    }
    let known = audit.source_names();
    let mut sources = Vec::new();
    if let Some(s) = source.map(str::trim).filter(|s| !s.is_empty()) {
        for n in s.split(',').map(str::trim) {
            if !known.contains(&n) {
                return Err(bad("source"));
            }
            if !sources.iter().any(|x| x == n) {
                sources.push(n.to_owned());
            }
        }
    }
    let action_prefix = match action.map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(a) if ident(a, 60, true) => Some(a.to_owned()),
        Some(_) => return Err(bad("action")),
    };
    let (object_kind, object_id) = match object.map(str::trim).filter(|s| !s.is_empty()) {
        None => (None, None),
        Some(o) => {
            let (kind, id) = match o.split_once(':') {
                Some((k, i)) => (k, Some(i)),
                None => (o, None),
            };
            if !ident(kind, 40, false) {
                return Err(bad("object"));
            }
            let id = match id {
                None => None,
                Some(i) => Some(Uuid::parse_str(i).map_err(|_| bad("object"))?),
            };
            (Some(kind.to_owned()), id)
        }
    };
    Ok(Parsed {
        filter: AuditFilter {
            from,
            to,
            actor,
            action_prefix,
            object_kind,
            object_id,
        },
        sources,
    })
}

pub(crate) fn encode_cursor(c: &AuditCursor) -> String {
    URL_SAFE_NO_PAD.encode(format!("{}.{}", c.at.timestamp_micros(), c.id))
}

pub(crate) fn decode_cursor(s: &str) -> Result<AuditCursor, ApiError> {
    let raw = URL_SAFE_NO_PAD.decode(s).map_err(|_| bad("cursor"))?;
    let raw = String::from_utf8(raw).map_err(|_| bad("cursor"))?;
    let (micros, id) = raw.split_once('.').ok_or_else(|| bad("cursor"))?;
    let micros: i64 = micros.parse().map_err(|_| bad("cursor"))?;
    Ok(AuditCursor {
        at: DateTime::from_timestamp_micros(micros).ok_or_else(|| bad("cursor"))?,
        id: Uuid::parse_str(id).map_err(|_| bad("cursor"))?,
    })
}

fn items(
    entries: Vec<AuditEntry>,
    names: &std::collections::BTreeMap<Uuid, String>,
) -> Vec<AuditItem> {
    entries
        .into_iter()
        .map(|e| AuditItem {
            id: e.id,
            source: e.source.to_owned(),
            at: e.at,
            actor_name: e.actor_id.and_then(|a| names.get(&a).cloned()),
            actor_id: e.actor_id,
            action: e.action,
            object_kind: e.object_kind,
            object_id: e.object_id,
            summary: e.summary,
        })
        .collect()
}

fn actor_ids(entries: &[AuditEntry]) -> Vec<Uuid> {
    let mut ids: Vec<Uuid> = entries.iter().filter_map(|e| e.actor_id).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

pub(crate) async fn list<S>(
    State(state): State<S>,
    Qs(q): Qs<AuditQuery>,
) -> Result<Json<AuditPage>, ApiError>
where
    Audit: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let audit = Audit::from_ref(&state);
    let p = parse(
        &audit,
        q.from,
        q.to,
        q.actor,
        q.source.as_deref(),
        q.action.as_deref(),
        q.object.as_deref(),
    )?;
    let limit = match q.limit {
        None => DEFAULT_LIMIT,
        Some(l) if (1..=MAX_LIMIT as u32).contains(&l) => l as usize,
        Some(_) => return Err(bad("limit")),
    };
    let after = q.cursor.as_deref().map(decode_cursor).transpose()?;
    let m = audit
        .merged(&p.filter, &p.sources, after.as_ref(), limit)
        .await
        .map_err(internal)?;
    let names = audit
        .actor_names(&actor_ids(&m.entries))
        .await
        .map_err(internal)?;
    Ok(Json(AuditPage {
        results: items(m.entries, &names),
        next_cursor: m.next.as_ref().map(encode_cursor),
    }))
}

pub(crate) async fn actors<S>(State(state): State<S>) -> Result<Json<AuditActorList>, ApiError>
where
    Audit: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let audit = Audit::from_ref(&state);
    let list = audit.actors().await.map_err(internal)?;
    Ok(Json(AuditActorList {
        results: list
            .into_iter()
            .map(|(id, name)| AuditActor {
                id,
                name: Some(name),
            })
            .collect(),
    }))
}

pub(crate) async fn kinds<S>(State(state): State<S>) -> Json<AuditKinds>
where
    Audit: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let (sources, kinds) = Audit::from_ref(&state).kinds();
    Json(AuditKinds {
        sources: sources.into_iter().map(str::to_owned).collect(),
        object_kinds: kinds.into_iter().map(str::to_owned).collect(),
    })
}

/// Rows read per query while streaming the export.
const EXPORT_BATCH: usize = 500;

pub(crate) const CSV_HEADER: &str =
    "id,source,at,actor_id,actor_name,action,object_kind,object_id,summary";

pub(crate) fn csv_row(i: &AuditItem) -> Vec<String> {
    vec![
        i.id.to_string(),
        csv::text(&i.source),
        i.at.to_rfc3339_opts(SecondsFormat::Micros, true),
        i.actor_id.map(|u| u.to_string()).unwrap_or_default(),
        csv::text(i.actor_name.as_deref().unwrap_or("")),
        csv::text(&i.action),
        csv::text(&i.object_kind),
        i.object_id.map(|u| u.to_string()).unwrap_or_default(),
        csv::text(&i.summary),
    ]
}

pub(crate) async fn export<S>(
    State(state): State<S>,
    parts_principal: Option<axum::Extension<Principal>>,
    Qs(q): Qs<AuditExportQuery>,
) -> Result<Response, ApiError>
where
    Audit: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let audit = Audit::from_ref(&state);
    // Validated before streaming, like the JSON twin.
    let p = parse(
        &audit,
        q.from,
        q.to,
        q.actor,
        q.source.as_deref(),
        q.action.as_deref(),
        q.object.as_deref(),
    )?;
    let who = parts_principal
        .and_then(|e| e.0.user_id.clone())
        .unwrap_or_default();
    let today = Utc::now().format("%Y%m%d").to_string();
    Ok(csv::stream(
        "audit",
        CSV_HEADER,
        &today,
        move |mut sink| async move {
            let mut after: Option<AuditCursor> = None;
            let mut written = 0usize;
            while written < EXPORT_MAX_ROWS {
                let take = EXPORT_BATCH.min(EXPORT_MAX_ROWS - written);
                let batch = match audit
                    .merged(&p.filter, &p.sources, after.as_ref(), take)
                    .await
                {
                    Ok(m) => m,
                    Err(e) => {
                        tracing::error!(error = %e, "audit export failed");
                        sink.abort().await;
                        return;
                    }
                };
                let names = match audit.actor_names(&actor_ids(&batch.entries)).await {
                    Ok(n) => n,
                    Err(e) => {
                        tracing::error!(error = %e, "audit export failed");
                        sink.abort().await;
                        return;
                    }
                };
                written += batch.entries.len();
                for item in items(batch.entries, &names) {
                    if !sink.row(&csv_row(&item)).await {
                        return; // the client went away
                    }
                }
                match batch.next {
                    Some(c) => after = Some(c),
                    None => break,
                }
            }
            let rows = sink.finish().await;
            tracing::info!(actor = %who, rows, "audit exported");
        },
    ))
}

/// `404` is one status, `5xx` a class; anything else is refused.
fn parse_status(s: &str) -> Option<(i16, i16)> {
    let s = s.trim();
    if s.len() != 3 || !s.is_ascii() {
        return None;
    }
    if let Some(class) = s.strip_suffix("xx") {
        let c: i16 = class.parse().ok().filter(|c| (1..=5).contains(c))?;
        return Some((c * 100, c * 100 + 99));
    }
    let n: i16 = s.parse().ok().filter(|n| (100..=599).contains(n))?;
    Some((n, n))
}

fn parse_http(q: &HttpLogQuery) -> Result<HttpFilter, ApiError> {
    if let (Some(f), Some(t)) = (q.from, q.to)
        && f >= t
    {
        return Err(bad("to"));
    }
    let kind = match q.kind.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(k @ ("staff" | "customer" | "token")) => Some(k.to_owned()),
        Some(_) => return Err(bad("kind")),
    };
    let route = match q.route.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(r)
            if r.len() <= 120
                && r.starts_with('/')
                && r.chars().all(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.' | '{' | '}')
                }) =>
        {
            Some(r.to_owned())
        }
        Some(_) => return Err(bad("route")),
    };
    let method = match q.method.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(m) => {
            let m = m.to_ascii_uppercase();
            if !matches!(m.as_str(), "POST" | "PUT" | "PATCH" | "DELETE") {
                return Err(bad("method"));
            }
            Some(m)
        }
    };
    let status = match q.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => Some(parse_status(s).ok_or_else(|| bad("status"))?),
    };
    Ok(HttpFilter {
        from: q.from,
        to: q.to,
        principal: q.principal,
        kind,
        route,
        method,
        status,
    })
}

pub(crate) async fn list_http<S>(
    State(state): State<S>,
    Qs(q): Qs<HttpLogQuery>,
) -> Result<Json<HttpLogPage>, ApiError>
where
    Audit: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let audit = Audit::from_ref(&state);
    let filter = parse_http(&q)?;
    let limit = match q.limit {
        None => DEFAULT_LIMIT,
        Some(l) if (1..=MAX_LIMIT as u32).contains(&l) => l as usize,
        Some(_) => return Err(bad("limit")),
    };
    let after = q.cursor.as_deref().map(decode_cursor).transpose()?;
    let mut rows = audit
        .http_rows(&filter, after.as_ref(), limit)
        .await
        .map_err(internal)?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let next_cursor = if more {
        rows.last()
            .map(|r| AuditCursor { at: r.at, id: r.id })
            .as_ref()
            .map(encode_cursor)
    } else {
        None
    };
    let mut ids: Vec<Uuid> = rows.iter().map(|r| r.principal_id).collect();
    ids.sort_unstable();
    ids.dedup();
    let names = audit.actor_names(&ids).await.map_err(internal)?;
    Ok(Json(HttpLogPage {
        results: rows
            .into_iter()
            .map(|r| HttpLogItem {
                id: r.id,
                at: r.at,
                principal_name: names.get(&r.principal_id).cloned(),
                principal_id: r.principal_id,
                principal_kind: r.principal_kind,
                method: r.method,
                route: r.route,
                status: u16::try_from(r.status).unwrap_or(0),
                duration_ms: u32::try_from(r.duration_ms).unwrap_or(0),
                request_id: r.request_id,
                ip_prefix: r.ip_prefix,
            })
            .collect(),
        next_cursor,
    }))
}

#[cfg(test)]
mod tests {
    use super::parse_status;

    #[test]
    fn status_filter_accepts_one_status_or_a_class() {
        assert_eq!(parse_status("404"), Some((404, 404)));
        assert_eq!(parse_status("5xx"), Some((500, 599)));
        assert_eq!(parse_status("6xx"), None);
        assert_eq!(parse_status("99"), None);
        assert_eq!(parse_status("abc"), None);
    }
}
