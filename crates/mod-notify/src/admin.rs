//! Staff endpoints: catalog and single template (`notifications.templates.view`), preview and
//! audit trail (`.view`), save and delete (`notifications.templates.manage`).

use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_api::{Page, PageQuery};
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody, Path, Query};
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::Notify;
use crate::catalog::{self, Channel, Entry, Issue};
use crate::model::{
    AuditAction, PreviewBody, PutTemplateBody, TemplateAuditEntry, TemplateAuditQuery,
    TemplateOverride, TemplatePreview, TemplateText, TemplateView, variables_of,
};
use crate::util::{Caller, db_err, etag, if_match, precondition_failed, staff_names};

#[derive(sqlx::FromRow)]
struct Row {
    event: String,
    channel: String,
    locale: String,
    subject: Option<String>,
    body: String,
    enabled: bool,
    version: i32,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    updated_by: Uuid,
}

const COLS: &str =
    "event, channel, locale, subject, body, enabled, version, created_at, updated_at, updated_by";

fn view(entry: &Entry, row: Option<Row>) -> TemplateView {
    let (override_, version) = match row {
        Some(r) => (
            Some(TemplateOverride {
                subject: r.subject,
                body: r.body,
                enabled: r.enabled,
                created_at: r.created_at,
                updated_at: r.updated_at,
                updated_by: r.updated_by,
            }),
            r.version,
        ),
        None => (None, 0),
    };
    TemplateView {
        event: entry.event.to_owned(),
        channel: entry.channel,
        locale: entry.locale.to_owned(),
        description: entry.description.get(kit_http::i18n::current()).to_owned(),
        variables: variables_of(entry),
        has_subject: entry.channel.has_subject(),
        max_body_length: u32::try_from(entry.channel.max_body_chars()).unwrap_or(u32::MAX),
        max_subject_length: u32::try_from(catalog::MAX_SUBJECT_CHARS).unwrap_or(u32::MAX),
        default: TemplateText {
            subject: entry.subject.map(str::to_owned),
            body: entry.body.to_owned(),
        },
        override_,
        version,
    }
}

/// The catalog entry of a path, or 404 (the catalog is fixed in code).
fn entry_of(
    n: &Notify,
    event: &str,
    channel: &str,
    locale: &str,
) -> Result<&'static Entry, ApiError> {
    Channel::parse(channel)
        .and_then(|c| n.catalog().find(event, c, locale))
        .ok_or_else(ApiError::not_found)
}

fn issues_to_error(issues: Vec<Issue>) -> ApiError {
    let mut e = ApiError::validation();
    // Offending names: all together (`variable`, kept for compatibility) and per field
    // (`body_variable`, `subject_variable`), each deduplicated and capped at 10.
    let mut all: Vec<String> = Vec::new();
    let mut body: Vec<String> = Vec::new();
    let mut subject: Vec<String> = Vec::new();
    for (field, code, variable) in issues {
        e = e.field(field, code);
        if let Some(v) = variable {
            let per_field = if field == "subject" {
                &mut subject
            } else {
                &mut body
            };
            if !per_field.contains(&v) && per_field.len() < 10 {
                per_field.push(v.clone());
            }
            if !all.contains(&v) && all.len() < 10 {
                all.push(v);
            }
        }
    }
    for v in all {
        e = e.field("variable", v);
    }
    for v in body {
        e = e.field("body_variable", v);
    }
    for v in subject {
        e = e.field("subject_variable", v);
    }
    e
}

async fn load_row(
    conn: &mut PgConnection,
    entry: &Entry,
    lock: bool,
) -> Result<Option<Row>, sqlx::Error> {
    let sql = if lock {
        format!(
            "SELECT {COLS} FROM notify.templates WHERE event = $1 AND channel = $2 AND locale = $3 FOR UPDATE"
        )
    } else {
        format!(
            "SELECT {COLS} FROM notify.templates WHERE event = $1 AND channel = $2 AND locale = $3"
        )
    };
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(entry.event)
        .bind(entry.channel.key())
        .bind(entry.locale)
        .fetch_optional(&mut *conn)
        .await
}

fn with_etag(version: i32, v: TemplateView) -> Response {
    let mut resp = (StatusCode::OK, Json(v)).into_response();
    if let Ok(h) = HeaderValue::from_str(&etag(version)) {
        resp.headers_mut().insert(header::ETAG, h);
    }
    resp
}

pub(crate) async fn list<S>(State(state): State<S>) -> Result<Json<Page<TemplateView>>, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&state);
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM notify.templates"
    )))
    .fetch_all(n.db().pool())
    .await
    .map_err(db_err)?;
    let mut by_key: std::collections::BTreeMap<(String, String, String), Row> = rows
        .into_iter()
        .map(|r| ((r.event.clone(), r.channel.clone(), r.locale.clone()), r))
        .collect();
    let results: Vec<TemplateView> = n
        .catalog()
        .all()
        .map(|e| {
            let key = (
                e.event.to_owned(),
                e.channel.key().to_owned(),
                e.locale.to_owned(),
            );
            view(e, by_key.remove(&key))
        })
        .collect();
    let count = i64::try_from(results.len()).unwrap_or(i64::MAX);
    Ok(Json(Page::new(results, count)))
}

pub(crate) async fn get_one<S>(
    State(state): State<S>,
    Path((event, channel, locale)): Path<(String, String, String)>,
) -> Result<Response, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&state);
    let entry = entry_of(&n, &event, &channel, &locale)?;
    let mut conn = n.db().pool().acquire().await.map_err(db_err)?;
    let row = load_row(&mut conn, entry, false).await.map_err(db_err)?;
    let v = view(entry, row);
    Ok(with_etag(v.version, v))
}

fn doc(subject: Option<&str>, body: &str, enabled: bool) -> Value {
    json!({"subject": subject, "body": body, "enabled": enabled})
}

async fn write_audit(
    conn: &mut PgConnection,
    entry: &Entry,
    action: AuditAction,
    actor: Uuid,
    before: Option<Value>,
    after: Option<Value>,
    version: i32,
) -> Result<(), ApiError> {
    let id = kit_db::new_id();
    sqlx::query(
        "INSERT INTO notify.audit (id, event, channel, locale, action, actor_id, before, after, version)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(id)
    .bind(entry.event)
    .bind(entry.channel.key())
    .bind(entry.locale)
    .bind(action.key())
    .bind(actor)
    .bind(before)
    .bind(after)
    .bind(version)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    // The key and the action only: never the text, never the actor.
    kit_jobs::enqueue(
        &mut *conn,
        kit_jobs::Job::new(
            crate::CHANGED_EVENT,
            json!({
                "event": entry.event,
                "channel": entry.channel.key(),
                "locale": entry.locale,
                "action": action.key(),
            }),
        )
        .dedupe_key(format!("{}:{id}", crate::CHANGED_EVENT)),
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

pub(crate) async fn put_one<S>(
    State(state): State<S>,
    caller: Caller,
    headers: HeaderMap,
    Path((event, channel, locale)): Path<(String, String, String)>,
    JsonBody(body): JsonBody<PutTemplateBody>,
) -> Result<Response, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&state);
    let actor = caller.user()?;
    let entry = entry_of(&n, &event, &channel, &locale)?;
    let expected = if_match(&headers)?;
    let checked =
        catalog::validate(entry, body.subject.as_deref(), &body.body).map_err(issues_to_error)?;
    let enabled = body.enabled.unwrap_or(true);

    let mut tx = n.db().pool().begin().await.map_err(db_err)?;
    let current = load_row(&mut tx, entry, true).await.map_err(db_err)?;
    let version = match current {
        None if expected == 0 => {
            // Versions never repeat for a key, even after a delete, so a stale If-Match from
            // before the delete cannot overwrite the new override.
            let next: i32 = sqlx::query_scalar(
                "SELECT COALESCE(max(version), 0) + 1 FROM notify.audit
                  WHERE event = $1 AND channel = $2 AND locale = $3",
            )
            .bind(entry.event)
            .bind(entry.channel.key())
            .bind(entry.locale)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
            let inserted: Option<i32> = sqlx::query_scalar(
                "INSERT INTO notify.templates (event, channel, locale, subject, body, enabled, version, updated_by)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                 ON CONFLICT DO NOTHING RETURNING version",
            )
            .bind(entry.event)
            .bind(entry.channel.key())
            .bind(entry.locale)
            .bind(&checked.subject)
            .bind(&checked.body)
            .bind(enabled)
            .bind(next)
            .bind(actor)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
            // Someone created it meanwhile.
            let version = inserted.ok_or_else(precondition_failed)?;
            write_audit(
                &mut tx,
                entry,
                AuditAction::Create,
                actor,
                None,
                Some(doc(checked.subject.as_deref(), &checked.body, enabled)),
                version,
            )
            .await?;
            version
        }
        None => return Err(precondition_failed()),
        Some(r) if r.version != expected => return Err(precondition_failed()),
        Some(r) => {
            let unchanged =
                r.subject == checked.subject && r.body == checked.body && r.enabled == enabled;
            if unchanged {
                // Identical document: nothing written, same version.
                r.version
            } else {
                let version: i32 = sqlx::query_scalar(
                    "UPDATE notify.templates
                        SET subject = $4, body = $5, enabled = $6, version = version + 1,
                            updated_at = now(), updated_by = $7
                      WHERE event = $1 AND channel = $2 AND locale = $3 RETURNING version",
                )
                .bind(entry.event)
                .bind(entry.channel.key())
                .bind(entry.locale)
                .bind(&checked.subject)
                .bind(&checked.body)
                .bind(enabled)
                .bind(actor)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
                write_audit(
                    &mut tx,
                    entry,
                    AuditAction::Update,
                    actor,
                    Some(doc(r.subject.as_deref(), &r.body, r.enabled)),
                    Some(doc(checked.subject.as_deref(), &checked.body, enabled)),
                    version,
                )
                .await?;
                version
            }
        }
    };
    let row = load_row(&mut tx, entry, false).await.map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    tracing::info!(actor = %actor, event = entry.event, channel = entry.channel.key(), locale = entry.locale, version, "notification template saved");
    Ok(with_etag(version, view(entry, row)))
}

pub(crate) async fn delete_one<S>(
    State(state): State<S>,
    caller: Caller,
    headers: HeaderMap,
    Path((event, channel, locale)): Path<(String, String, String)>,
) -> Result<Response, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&state);
    let actor = caller.user()?;
    let entry = entry_of(&n, &event, &channel, &locale)?;
    let expected = if_match(&headers)?;
    let mut tx = n.db().pool().begin().await.map_err(db_err)?;
    match load_row(&mut tx, entry, true).await.map_err(db_err)? {
        // Nothing to delete and the caller knows it: already the default, nothing to audit.
        None if expected == 0 => {}
        None => return Err(precondition_failed()),
        Some(r) if r.version != expected => return Err(precondition_failed()),
        Some(r) => {
            sqlx::query(
                "DELETE FROM notify.templates WHERE event = $1 AND channel = $2 AND locale = $3",
            )
            .bind(entry.event)
            .bind(entry.channel.key())
            .bind(entry.locale)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            write_audit(
                &mut tx,
                entry,
                AuditAction::Delete,
                actor,
                Some(doc(r.subject.as_deref(), &r.body, r.enabled)),
                None,
                r.version,
            )
            .await?;
            tracing::info!(actor = %actor, event = entry.event, channel = entry.channel.key(), locale = entry.locale, "notification template reset to default");
        }
    }
    tx.commit().await.map_err(db_err)?;
    Ok(with_etag(0, view(entry, None)))
}

pub(crate) async fn preview<S>(
    State(state): State<S>,
    Path((event, channel, locale)): Path<(String, String, String)>,
    JsonBody(body): JsonBody<PreviewBody>,
) -> Result<Json<TemplatePreview>, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&state);
    let entry = entry_of(&n, &event, &channel, &locale)?;
    let checked =
        catalog::validate(entry, body.subject.as_deref(), &body.body).map_err(issues_to_error)?;
    let samples = entry.samples();
    let values: Vec<(&str, &str)> = samples.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let render = |t: &str| {
        catalog::render(t, &values)
            .map_err(|_| ApiError::validation().field("body", "template_syntax"))
    };
    Ok(Json(TemplatePreview {
        subject: checked.subject.as_deref().map(render).transpose()?,
        body: render(&checked.body)?,
    }))
}

#[derive(sqlx::FromRow)]
struct AuditRow {
    id: Uuid,
    event: String,
    channel: String,
    locale: String,
    action: String,
    actor_id: Uuid,
    before: Option<Value>,
    after: Option<Value>,
    version: i32,
    at: DateTime<Utc>,
}

pub(crate) async fn audit<S>(
    State(state): State<S>,
    Query(q): Query<TemplateAuditQuery>,
) -> Result<Json<Page<TemplateAuditEntry>>, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&state);
    let page = PageQuery {
        page: q.page.page,
        page_size: q.page.page_size,
    };
    let order_by = match q.ordering.as_deref().unwrap_or("-at") {
        "-at" => "at DESC, id DESC",
        "at" => "at ASC, id ASC",
        _ => return Err(ApiError::validation().field("ordering", "field_invalid")),
    };
    let channel = q.channel.map(Channel::key);
    const FILTER: &str = "($1::text IS NULL OR event = $1) AND ($2::text IS NULL OR channel = $2)
         AND ($3::text IS NULL OR locale = $3) AND ($4::uuid IS NULL OR actor_id = $4)";
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM notify.audit WHERE {FILTER}"
    )))
    .bind(&q.event)
    .bind(channel)
    .bind(&q.locale)
    .bind(q.actor_id)
    .fetch_one(n.db().pool())
    .await
    .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    // `order_by` is picked from the fixed list above, never from user text.
    let rows: Vec<AuditRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id, event, channel, locale, action, actor_id, before, after, version, at
           FROM notify.audit WHERE {FILTER} ORDER BY {order_by} LIMIT $5 OFFSET $6"
    )))
    .bind(&q.event)
    .bind(channel)
    .bind(&q.locale)
    .bind(q.actor_id)
    .bind(page.limit())
    .bind(page.offset())
    .fetch_all(n.db().pool())
    .await
    .map_err(db_err)?;
    let names = staff_names(&n, rows.iter().map(|r| r.actor_id).collect()).await;
    let results = rows
        .into_iter()
        .filter_map(|r| {
            Some(TemplateAuditEntry {
                id: r.id,
                event: r.event,
                channel: Channel::parse(&r.channel)?,
                locale: r.locale,
                action: AuditAction::parse(&r.action)?,
                actor_id: r.actor_id,
                actor_name: names.get(&r.actor_id).cloned(),
                before: r.before,
                after: r.after,
                version: r.version,
                at: r.at,
            })
        })
        .collect();
    Ok(Json(Page::new(results, count)))
}
