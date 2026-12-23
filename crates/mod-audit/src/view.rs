//! Handlers: the merged list and its CSV twin.

use axum::{
    Json,
    extract::{FromRef, State},
    response::Response,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, SecondsFormat, Utc};
use kit_api::{Principal, cursor::in_range};
use kit_db::Uuid;
use kit_http::{ApiError, Query, csv};
use ports::audit::{AuditCursor, AuditEntry, AuditFilter};

use crate::{
    Audit, DEFAULT_LIMIT, EXPORT_MAX_ROWS, MAX_LIMIT,
    http_log::HttpFilter,
    model::{
        AuditActor, AuditActorList, AuditExportQuery, AuditItem, AuditKinds, AuditPage, AuditQuery,
        HttpLogItem, HttpLogPage, HttpLogQuery,
    },
    trail::Trail,
};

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

/// Refuses times the database cannot hold and an empty or reversed range.
fn check_range(from: Option<DateTime<Utc>>, to: Option<DateTime<Utc>>) -> Result<(), ApiError> {
    if from.is_some_and(|t| !in_range(t)) {
        return Err(bad("from"));
    }
    if to.is_some_and(|t| !in_range(t) || from.is_some_and(|f| f >= t)) {
        return Err(bad("to"));
    }
    Ok(())
}

/// A parsed set of filters.
pub(crate) struct Parsed {
    pub filter: AuditFilter,
    pub sources: Vec<String>,
}

#[allow(clippy::too_many_arguments, reason = "one argument per query filter")]
pub(crate) fn parse(
    audit: &Audit,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    actor: Option<Uuid>,
    source: Option<&str>,
    action: Option<&str>,
    object: Option<&str>,
) -> Result<Parsed, ApiError> {
    check_range(from, to)?;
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

/// No text of [`encode_cursor`] is longer: a sign, at most 18 digits, a dot and a uuid.
const CURSOR_CHARS: usize = (1 + 18 + 1 + 36_usize).div_ceil(3) * 4;

pub(crate) fn decode_cursor(s: &str) -> Result<AuditCursor, ApiError> {
    if s.len() > CURSOR_CHARS {
        return Err(bad("cursor"));
    }
    let raw = URL_SAFE_NO_PAD.decode(s).map_err(|_| bad("cursor"))?;
    let raw = String::from_utf8(raw).map_err(|_| bad("cursor"))?;
    let (micros, id) = raw.split_once('.').ok_or_else(|| bad("cursor"))?;
    let micros: i64 = micros.parse().map_err(|_| bad("cursor"))?;
    Ok(AuditCursor {
        at: DateTime::from_timestamp_micros(micros)
            .filter(|at| in_range(*at))
            .ok_or_else(|| bad("cursor"))?,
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
    Query(q): Query<AuditQuery>,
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
    let (list, truncated) = audit.actors_or_cut().await.map_err(internal)?;
    Ok(Json(AuditActorList {
        results: list
            .into_iter()
            .map(|(id, name)| AuditActor {
                id,
                name: Some(name),
            })
            .collect(),
        truncated,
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

/// Rows handed on at a time while streaming the export.
const EXPORT_BATCH: usize = 500;

pub(crate) const CSV_HEADER: &str =
    "id,source,at,actor_id,actor_name,action,object_kind,object_id,summary";

/// The last row of an export that stopped at [`EXPORT_MAX_ROWS`] with older rows left.
fn cut_row() -> Vec<String> {
    let mut row = vec![String::new(); CSV_HEADER.split(',').count() - 1];
    row.push(csv::text(&format!(
        "Not complete: only the newest {EXPORT_MAX_ROWS} rows are in this file. For more export again with `to` one microsecond after the oldest time above; rows of that time may repeat."
    )));
    row
}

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

/// How an export stopped.
#[derive(Clone, Copy)]
enum End {
    Complete,
    /// [`EXPORT_MAX_ROWS`] written with older rows left.
    RowLimit,
    /// The client went away or stopped reading.
    ClientGone,
    Failed,
}

impl End {
    fn name(self) -> &'static str {
        match self {
            End::Complete => "complete",
            End::RowLimit => "row_limit",
            End::ClientGone => "client_gone",
            End::Failed => "failed",
        }
    }
}

/// Writes the matching rows, newest first, at most [`EXPORT_MAX_ROWS`].
async fn write_rows(audit: &Audit, p: &Parsed, sink: &mut csv::Sink) -> End {
    let failed = |e: String| {
        tracing::error!(error = %e, "audit export failed");
        End::Failed
    };
    let mut trail = Trail::new(audit, &p.filter, &p.sources);
    let mut written = 0usize;
    // Few people act in many rows: ask for each name once per export.
    let mut names = std::collections::BTreeMap::new();
    loop {
        let batch = match trail.next(EXPORT_BATCH).await {
            Ok(rows) if rows.is_empty() => return End::Complete,
            Ok(rows) => rows,
            Err(e) => return failed(e),
        };
        let mut unknown = actor_ids(&batch);
        unknown.retain(|id| !names.contains_key(id));
        match audit.actor_names(&unknown).await {
            Ok(n) => names.extend(n),
            Err(e) => return failed(e),
        }
        for item in items(batch, &names) {
            if written == EXPORT_MAX_ROWS {
                return End::RowLimit;
            }
            if !sink.row(&csv_row(&item)).await {
                return End::ClientGone;
            }
            written += 1;
        }
    }
}

pub(crate) async fn export<S>(
    State(state): State<S>,
    parts_principal: Option<axum::Extension<Principal>>,
    Query(q): Query<AuditExportQuery>,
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
    // Each export reads up to 50,000 rows from every source: a few at a time per process.
    let slot = audit.exports.clone().try_acquire_owned().map_err(|_| {
        ApiError::new(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "Too many exports are running",
        )
        .retry_after(30)
    })?;
    let who = parts_principal
        .and_then(|e| e.0.user_id.clone())
        .unwrap_or_default();
    let today = Utc::now().format("%Y%m%d").to_string();
    Ok(csv::stream(
        "audit",
        CSV_HEADER,
        &today,
        move |mut sink| async move {
            let _slot = slot;
            let mut end = write_rows(&audit, &p, &mut sink).await;
            let rows = sink.rows();
            match end {
                End::Complete => {
                    sink.finish().await;
                }
                End::RowLimit => {
                    if !sink.row(&cut_row()).await {
                        end = End::ClientGone;
                    }
                    sink.finish().await;
                }
                End::ClientGone => drop(sink),
                End::Failed => sink.abort().await,
            }
            tracing::info!(actor = %who, rows, outcome = end.name(), "audit export ended");
        },
    ))
}

/// `404` is one status, `5xx` a class; anything else is refused.
fn parse_status(s: &str) -> Option<(i16, i16)> {
    // OpenAPI writes the class in capitals.
    let s = s.trim().to_ascii_lowercase();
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
    check_range(q.from, q.to)?;
    let kind = match q.kind.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(k @ ("staff" | "customer" | "token")) => Some(k.to_owned()),
        Some(_) => return Err(bad("kind")),
    };
    let route = match q.route.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(r)
            if r.len() <= 200
                && r.starts_with('/')
                && r.chars().all(|c| {
                    c.is_ascii_alphanumeric()
                        || matches!(c, '/' | '_' | '-' | '.' | '{' | '}' | '*')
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
    Query(q): Query<HttpLogQuery>,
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
    use super::*;

    #[test]
    fn status_filter_accepts_one_status_or_a_class() {
        assert_eq!(parse_status("404"), Some((404, 404)));
        assert_eq!(parse_status("5xx"), Some((500, 599)));
        assert_eq!(parse_status("5XX"), Some((500, 599)));
        assert_eq!(parse_status("6xx"), None);
        assert_eq!(parse_status("99"), None);
        assert_eq!(parse_status("abc"), None);
    }

    #[test]
    fn every_cursor_we_give_is_taken_back_and_a_longer_one_is_not() {
        for at in [
            "0001-01-01T00:00:00Z",
            "2026-12-19T10:00:00.123456Z",
            "9999-12-31T23:59:59.999999Z",
        ] {
            let c = AuditCursor {
                at: at.parse().unwrap(),
                id: Uuid::from_u128(u128::MAX),
            };
            assert_eq!(decode_cursor(&encode_cursor(&c)).unwrap(), c, "{at}");
        }
        let long = URL_SAFE_NO_PAD.encode(format!("{:0>60}.{}", 1, Uuid::nil()));
        assert!(decode_cursor(&long).is_err());
    }
}
