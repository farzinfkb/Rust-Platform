//! Staff endpoints of the marketing campaigns (decisions §100): `campaigns.manage` for drafts, the
//! audience count and the test mail, `campaigns.send` for sending and cancelling.

use std::collections::HashMap;

use axum::{
    Json,
    extract::{FromRef, Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_api::{Page, PageQuery};
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::Notify;
use crate::campaign::{
    Content, MarketingAudience, MarketingAudienceCount, MarketingCampaign, MarketingCampaignInput,
    MarketingCampaignQuery, MarketingCampaignStats, MarketingCampaignSummary, MarketingFormat,
    MarketingSendBody, MarketingStatus, MarketingTestResult, Problems, render_mail, validate,
    validate_audience,
};
use crate::campaign_run::{AudienceError, MAX_AUDIENCE, evaluate, unsubscribe_url};
use crate::util::{Caller, Qs, db_err, etag, if_match, precondition_failed};
use crate::{CAMPAIGNS_JOB, NotifyError};

/// Test mails one staff member may send per hour.
const TEST_MAILS_PER_HOUR: i64 = 10;
/// How far ahead a send may be scheduled.
const MAX_SCHEDULE_DAYS: i64 = 90;
const MAX_KEY: usize = 128;

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    subject: String,
    body: String,
    format: String,
    locale: String,
    audience_locale: Option<String>,
    audience_paid_days: Option<i32>,
    status: String,
    version: i32,
    send_key: Option<String>,
    scheduled_at: Option<DateTime<Utc>>,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    canceled_at: Option<DateTime<Utc>>,
    created_by: Uuid,
    sent_by: Option<Uuid>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

const COLS: &str = "id, subject, body, format, locale, audience_locale, audience_paid_days, status,
    version, send_key, scheduled_at, started_at, finished_at, canceled_at, created_by, sent_by,
    created_at, updated_at";

impl Row {
    fn audience(&self) -> MarketingAudience {
        MarketingAudience {
            locale: self.audience_locale.clone(),
            paid_within_days: self.audience_paid_days,
        }
    }

    fn format(&self) -> MarketingFormat {
        MarketingFormat::parse(&self.format).unwrap_or(MarketingFormat::Plain)
    }

    fn status(&self) -> MarketingStatus {
        MarketingStatus::parse(&self.status).unwrap_or(MarketingStatus::Draft)
    }

    fn view(self, stats: MarketingCampaignStats) -> MarketingCampaign {
        MarketingCampaign {
            audience: self.audience(),
            format: self.format(),
            status: self.status(),
            id: self.id,
            subject: self.subject,
            body: self.body,
            locale: self.locale,
            version: self.version,
            scheduled_at: self.scheduled_at,
            started_at: self.started_at,
            finished_at: self.finished_at,
            canceled_at: self.canceled_at,
            created_by: self.created_by,
            sent_by: self.sent_by,
            created_at: self.created_at,
            updated_at: self.updated_at,
            stats,
        }
    }

    fn summary(self, stats: MarketingCampaignStats) -> MarketingCampaignSummary {
        MarketingCampaignSummary {
            audience: self.audience(),
            format: self.format(),
            status: self.status(),
            id: self.id,
            subject: self.subject,
            locale: self.locale,
            version: self.version,
            scheduled_at: self.scheduled_at,
            started_at: self.started_at,
            finished_at: self.finished_at,
            created_by: self.created_by,
            created_at: self.created_at,
            stats,
        }
    }
}

/// Delivery counts per campaign, one grouped query.
pub(crate) async fn stats_of(
    pool: &PgPool,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, MarketingCampaignStats>, sqlx::Error> {
    let rows: Vec<(Uuid, i64, i64, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT campaign_id,
                count(*),
                count(*) FILTER (WHERE status IN ('pending', 'claimed')),
                count(*) FILTER (WHERE status = 'sent'),
                count(*) FILTER (WHERE status = 'failed'),
                count(*) FILTER (WHERE status = 'skipped'),
                count(unsubscribed_at)
           FROM notify.campaign_recipients WHERE campaign_id = ANY($1) GROUP BY campaign_id",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, total, pending, sent, failed, skipped, unsubscribed)| {
                (
                    id,
                    MarketingCampaignStats {
                        total,
                        pending,
                        sent,
                        failed,
                        skipped,
                        unsubscribed,
                    },
                )
            },
        )
        .collect())
}

fn with_etag(status: StatusCode, version: i32, v: impl serde::Serialize) -> Response {
    let mut resp = (status, Json(v)).into_response();
    if let Ok(h) = HeaderValue::from_str(&etag(version)) {
        resp.headers_mut().insert(header::ETAG, h);
    }
    resp
}

fn conflict(code: &'static str, msg: &'static str) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, code, msg)
}

fn audience_error(e: AudienceError) -> ApiError {
    match e {
        AudienceError::Db(e) => db_err(e),
        AudienceError::Unavailable => conflict(
            "audience_unavailable",
            "The audience cannot be counted: a required service is not available",
        ),
        AudienceError::TooLarge => ApiError::validation().field("audience", "audience_too_large"),
    }
}

async fn load(
    conn: &mut sqlx::PgConnection,
    id: Uuid,
    lock: bool,
) -> Result<Option<Row>, sqlx::Error> {
    let sql = format!(
        "SELECT {COLS} FROM notify.campaigns WHERE id = $1{}",
        if lock { " FOR UPDATE" } else { "" }
    );
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
}

async fn audit(
    conn: &mut sqlx::PgConnection,
    campaign: Uuid,
    action: &str,
    actor: Uuid,
    meta: Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO notify.campaign_audit (id, campaign_id, action, actor_id, meta)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(kit_db::new_id())
    .bind(campaign)
    .bind(action)
    .bind(actor)
    .bind(meta)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The full view of one campaign, with its stats, as the response of a mutation.
async fn full(n: &Notify, id: Uuid) -> Result<MarketingCampaign, ApiError> {
    let mut conn = n.db().pool().acquire().await.map_err(db_err)?;
    let row = load(&mut conn, id, false)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)?;
    drop(conn);
    let stats = stats_of(n.db().pool(), &[id])
        .await
        .map_err(db_err)?
        .remove(&id)
        .unwrap_or_default();
    Ok(row.view(stats))
}

pub(crate) async fn list<S>(
    State(s): State<S>,
    Qs(q): Qs<MarketingCampaignQuery>,
) -> Result<Json<Page<MarketingCampaignSummary>>, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&s);
    let page = PageQuery {
        page: q.page.page,
        page_size: q.page.page_size,
    };
    let status = q.status.map(MarketingStatus::key);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notify.campaigns WHERE ($1::text IS NULL OR status = $1)",
    )
    .bind(status)
    .fetch_one(n.db().pool())
    .await
    .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM notify.campaigns WHERE ($1::text IS NULL OR status = $1)
          ORDER BY created_at DESC, id DESC LIMIT $2 OFFSET $3"
    )))
    .bind(status)
    .bind(page.limit())
    .bind(page.offset())
    .fetch_all(n.db().pool())
    .await
    .map_err(db_err)?;
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    let mut stats = stats_of(n.db().pool(), &ids).await.map_err(db_err)?;
    let results = rows
        .into_iter()
        .map(|r| {
            let st = stats.remove(&r.id).unwrap_or_default();
            r.summary(st)
        })
        .collect();
    Ok(Json(Page::new(results, count)))
}

pub(crate) async fn get_one<S>(
    State(s): State<S>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&s);
    let c = full(&n, id).await?;
    Ok(with_etag(StatusCode::OK, c.version, c))
}

pub(crate) async fn create<S>(
    State(s): State<S>,
    caller: Caller,
    JsonBody(body): JsonBody<MarketingCampaignInput>,
) -> Result<Response, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&s);
    let actor = caller.user()?;
    let c = validate(&body)?;
    let id = kit_db::new_id();
    let mut tx = n.db().pool().begin().await.map_err(db_err)?;
    sqlx::query(
        "INSERT INTO notify.campaigns
           (id, subject, body, format, locale, audience_locale, audience_paid_days, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(id)
    .bind(&c.subject)
    .bind(&c.body)
    .bind(c.format.key())
    .bind(&c.locale)
    .bind(&c.audience_locale)
    .bind(c.paid_days)
    .bind(actor)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    audit(
        &mut tx,
        id,
        "create",
        actor,
        json!({"format": c.format.key(), "locale": c.locale}),
    )
    .await
    .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    let view = full(&n, id).await?;
    Ok(with_etag(StatusCode::CREATED, view.version, view))
}

pub(crate) async fn update<S>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    JsonBody(body): JsonBody<MarketingCampaignInput>,
) -> Result<Response, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&s);
    let actor = caller.user()?;
    let version = if_match(&headers)?;
    let c = validate(&body)?;
    let mut tx = n.db().pool().begin().await.map_err(db_err)?;
    let row = load(&mut tx, id, true)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)?;
    if row.status() != MarketingStatus::Draft {
        return Err(conflict("campaign_not_draft", "Only a draft can be edited"));
    }
    if row.version != version {
        return Err(precondition_failed());
    }
    let mut changed: Vec<&str> = Vec::new();
    if row.subject != c.subject {
        changed.push("subject");
    }
    if row.body != c.body {
        changed.push("body");
    }
    if row.format != c.format.key() {
        changed.push("format");
    }
    if row.locale != c.locale {
        changed.push("locale");
    }
    if row.audience_locale != c.audience_locale || row.audience_paid_days != c.paid_days {
        changed.push("audience");
    }
    sqlx::query(
        "UPDATE notify.campaigns
            SET subject = $2, body = $3, format = $4, locale = $5, audience_locale = $6,
                audience_paid_days = $7, version = version + 1, updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(&c.subject)
    .bind(&c.body)
    .bind(c.format.key())
    .bind(&c.locale)
    .bind(&c.audience_locale)
    .bind(c.paid_days)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    audit(&mut tx, id, "update", actor, json!({"changed": changed}))
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    let view = full(&n, id).await?;
    Ok(with_etag(StatusCode::OK, view.version, view))
}

async fn count_for(
    n: &Notify,
    locale: Option<&str>,
    paid: Option<i32>,
) -> Result<Json<MarketingAudienceCount>, ApiError> {
    let mut conn = n.db().pool().acquire().await.map_err(db_err)?;
    let e = evaluate(n, &mut conn, locale, paid, false)
        .await
        .map_err(audience_error)?;
    Ok(Json(MarketingAudienceCount {
        consented: e.consented,
        recipients: e.recipients,
    }))
}

/// `POST /admin/campaigns/audience-count`: the count for a filter that is not saved yet.
pub(crate) async fn count_filter<S>(
    State(s): State<S>,
    JsonBody(body): JsonBody<MarketingAudience>,
) -> Result<Json<MarketingAudienceCount>, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&s);
    let mut p = Problems::default();
    let (locale, paid) = validate_audience(&mut p, &body);
    p.done()?;
    count_for(&n, locale.as_deref(), paid).await
}

/// `GET /admin/campaigns/{id}/audience-count`: the count for the saved filter.
pub(crate) async fn count_saved<S>(
    State(s): State<S>,
    Path(id): Path<Uuid>,
) -> Result<Json<MarketingAudienceCount>, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&s);
    let mut conn = n.db().pool().acquire().await.map_err(db_err)?;
    let row = load(&mut conn, id, false)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)?;
    drop(conn);
    count_for(&n, row.audience_locale.as_deref(), row.audience_paid_days).await
}

/// `POST /admin/campaigns/{id}/test`: the campaign as a mail to the caller's own address only.
pub(crate) async fn test_send<S>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<MarketingTestResult>, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&s);
    let actor = caller.user()?;
    let Some(deps) = n.campaign_deps() else {
        return Err(mail_not_configured());
    };
    let Some(sink) = deps.sink.clone() else {
        return Err(mail_not_configured());
    };
    let mut conn = n.db().pool().acquire().await.map_err(db_err)?;
    let row = load(&mut conn, id, false)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)?;
    // Where the test goes: the caller's own verified address, never one typed in the request.
    let address = match n.users() {
        Some(users) => users
            .summaries(&mut conn, &[actor])
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "campaign test address lookup failed");
                ApiError::internal()
            })?
            .into_iter()
            .next()
            .and_then(|u| u.verified_email)
            .filter(|e| !e.trim().is_empty()),
        None => None,
    };
    let Some(address) = address else {
        return Err(conflict(
            "no_test_address",
            "Your account has no verified e-mail address to send the test to",
        ));
    };
    let recent: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notify.campaign_audit
          WHERE action = 'test_sent' AND actor_id = $1 AND at > now() - interval '1 hour'",
    )
    .bind(actor)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_err)?;
    if recent >= TEST_MAILS_PER_HOUR {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "Too many test mails; try again later",
        )
        .retry_after(3600));
    }
    let url = unsubscribe_url(&n, actor, id).ok_or_else(mail_not_configured)?;
    let mail = render_mail(
        &Content {
            subject: &row.subject,
            body: &row.body,
            format: row.format(),
            locale: &row.locale,
        },
        &url,
        true,
    );
    // The provider may take many seconds: do not hold a pooled connection meanwhile.
    drop(conn);
    match sink
        .send_marketing_in(&address, &mail, &url, &row.locale)
        .await
    {
        Ok(()) => {}
        Err(NotifyError::Unreachable | NotifyError::RateLimited { .. }) => {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "mail_unavailable",
                "The mail provider is not reachable; try again",
            ));
        }
        Err(_) => {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "mail_unavailable",
                "The mail provider refused the message",
            ));
        }
    }
    let mut conn = n.db().pool().acquire().await.map_err(db_err)?;
    audit(&mut conn, id, "test_sent", actor, json!({}))
        .await
        .map_err(db_err)?;
    tracing::info!(campaign = %id, "campaign test mail sent");
    Ok(Json(MarketingTestResult { sent: true }))
}

fn mail_not_configured() -> ApiError {
    conflict(
        "mail_not_configured",
        "No e-mail provider is configured for campaigns",
    )
}

/// `Idempotency-Key`, required, 1 to 128 characters.
fn required_key(headers: &HeaderMap) -> Result<String, ApiError> {
    let Some(v) = headers.get("idempotency-key") else {
        return Err(ApiError::validation().field("Idempotency-Key", "field_required"));
    };
    match v.to_str().map(str::trim) {
        Ok(s) if !s.is_empty() && s.len() <= MAX_KEY => Ok(s.to_owned()),
        _ => Err(ApiError::validation().field("Idempotency-Key", "field_invalid")),
    }
}

/// `POST /admin/campaigns/{id}/send`: draft to scheduled (now or later). One send per campaign;
/// the same `Idempotency-Key` again answers the same campaign and changes nothing.
pub(crate) async fn send<S>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&s);
    let actor = caller.user()?;
    let key = required_key(&headers)?;
    let version = if_match(&headers)?;
    // The body is optional: none (or an empty one) means "now".
    let wanted = if body.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        serde_json::from_slice::<MarketingSendBody>(&body)
            .map_err(|_| ApiError::validation().field("body", "Invalid or missing fields"))?
            .scheduled_at
    };
    let now = Utc::now();
    // A time up to a minute in the past is "now" (clock skew); further back is a mistake.
    let when = match wanted {
        None => now,
        Some(t) if t < now - chrono::Duration::seconds(60) => {
            return Err(ApiError::validation().field("scheduled_at", "schedule_in_past"));
        }
        Some(t) if t > now + chrono::Duration::days(MAX_SCHEDULE_DAYS) => {
            return Err(ApiError::validation().field("scheduled_at", "schedule_too_far"));
        }
        Some(t) => t.max(now),
    };
    let mut tx = n.db().pool().begin().await.map_err(db_err)?;
    let row = load(&mut tx, id, true)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)?;
    if row.send_key.as_deref() == Some(key.as_str()) {
        // A replay: the first send already happened.
        drop(tx);
        let view = full(&n, id).await?;
        return Ok(with_etag(StatusCode::OK, view.version, view));
    }
    if row.status() != MarketingStatus::Draft {
        return Err(conflict("campaign_not_draft", "Only a draft can be sent"));
    }
    if row.version != version {
        return Err(precondition_failed());
    }
    if n.campaign_deps().and_then(|d| d.sink.as_ref()).is_none() {
        return Err(mail_not_configured());
    }
    // The audience must be countable and within bounds before the send is accepted.
    let count = evaluate(
        &n,
        &mut tx,
        row.audience_locale.as_deref(),
        row.audience_paid_days,
        false,
    )
    .await
    .map_err(audience_error)?;
    if usize::try_from(count.recipients).unwrap_or(usize::MAX) > MAX_AUDIENCE {
        return Err(ApiError::validation().field("audience", "audience_too_large"));
    }
    let immediate = when <= now + chrono::Duration::seconds(1);
    sqlx::query(
        "UPDATE notify.campaigns
            SET status = 'scheduled', scheduled_at = COALESCE($2, now()), send_key = $3, sent_by = $4,
                version = version + 1, updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    // "Now" takes the database clock: the run compares `scheduled_at` with the database's `now()`,
    // and an app server clock ahead of it would hold an immediate send back.
    .bind((!immediate).then_some(when))
    .bind(&key)
    .bind(actor)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    audit(
        &mut tx,
        id,
        "send",
        actor,
        json!({"immediate": immediate, "recipients": count.recipients}),
    )
    .await
    .map_err(db_err)?;
    if immediate {
        // Start now instead of at the next minute; the scheduled run is the safety net.
        kit_jobs::enqueue(
            &mut *tx,
            kit_jobs::Job::new(CAMPAIGNS_JOB, json!({"campaign_id": id}))
                .dedupe_key(format!("{CAMPAIGNS_JOB}:{id}")),
        )
        .await
        .map_err(db_err)?;
    }
    tx.commit().await.map_err(db_err)?;
    tracing::info!(campaign = %id, immediate, "campaign send accepted");
    let view = full(&n, id).await?;
    Ok(with_etag(StatusCode::OK, view.version, view))
}

/// `POST /admin/campaigns/{id}/cancel`: draft, scheduled or sending to canceled. Messages not yet
/// handed to the provider are not sent. Cancelling a canceled campaign answers the same.
pub(crate) async fn cancel<S>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&s);
    let actor = caller.user()?;
    let mut tx = n.db().pool().begin().await.map_err(db_err)?;
    let row = load(&mut tx, id, true)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)?;
    match row.status() {
        MarketingStatus::Canceled => {
            drop(tx);
            let view = full(&n, id).await?;
            return Ok(with_etag(StatusCode::OK, view.version, view));
        }
        MarketingStatus::Sent => {
            return Err(conflict(
                "campaign_not_cancelable",
                "A campaign that finished sending cannot be cancelled",
            ));
        }
        MarketingStatus::Draft | MarketingStatus::Scheduled | MarketingStatus::Sending => {}
    }
    sqlx::query(
        "UPDATE notify.campaigns
            SET status = 'canceled', canceled_at = now(), version = version + 1, updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    audit(
        &mut tx,
        id,
        "cancel",
        actor,
        json!({"from": row.status().key()}),
    )
    .await
    .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    tracing::info!(campaign = %id, "campaign cancelled");
    let view = full(&n, id).await?;
    Ok(with_etag(StatusCode::OK, view.version, view))
}
