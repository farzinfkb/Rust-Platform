//! The audience of a campaign and the background job that sends it (decisions §100).
//!
//! * **Audience**: customers whose `(marketing, email)` preference was explicitly switched on,
//!   active, with a verified e-mail address, optionally narrowed by preferred language and by
//!   "paid an invoice in the last N days". Everything goes through ports; this module reads only
//!   its own preference table.
//! * **Job** `notify.campaigns_run` (every minute, and once right after a send request): starts
//!   campaigns whose time has come (the audience is frozen as user ids), then sends in small
//!   batches at a limited rate, then closes campaigns with nothing left to send. A message is
//!   claimed before it is handed to the provider, so a crash loses at most that one message and
//!   never doubles it. Consent is read again for every batch.
//! * **Cancel** flips the campaign status; the claim query and a per-message check both look at
//!   it, so nothing more is sent after the flip except the message already being handed over.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use kit_db::Uuid;
use kit_jobs::JobError;
use serde_json::json;
use sqlx::{PgConnection, PgPool};

use crate::campaign::{Content, MarketingFormat, render_mail};
use crate::preferences::{CAT_MARKETING, DeliveryChannel};
use crate::{Notify, NotifyError};

/// The scheduled job that starts and sends campaigns.
pub const CAMPAIGNS_JOB: &str = "notify.campaigns_run";

/// Most recipients one campaign may freeze (a safety bound, not a product limit).
pub const MAX_AUDIENCE: usize = 500_000;
const CHUNK: i64 = 500;

/// How fast the job sends.
#[derive(Debug, Clone, Copy)]
pub struct RunConfig {
    /// Messages claimed at once.
    pub batch_size: i64,
    /// Messages per second at most (0 = no pause, for tests).
    pub per_second: u32,
    /// One job run stops starting new batches after this long (the next run continues).
    pub budget: Duration,
    /// Sends tried per recipient before it counts as failed (temporary provider trouble only).
    pub max_attempts: i16,
}

impl Default for RunConfig {
    fn default() -> Self {
        RunConfig {
            batch_size: 25,
            per_second: 10,
            budget: Duration::from_secs(45),
            max_attempts: 3,
        }
    }
}

/// What one run did (counts only).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TickReport {
    pub started: u32,
    pub sent: u32,
    pub failed: u32,
    pub skipped: u32,
    pub finished: u32,
}

#[derive(Debug)]
pub(crate) enum AudienceError {
    /// A port the filter needs is not wired.
    Unavailable,
    TooLarge,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for AudienceError {
    fn from(e: sqlx::Error) -> Self {
        AudienceError::Db(e)
    }
}

pub(crate) struct Evaluated {
    pub consented: i64,
    pub recipients: i64,
    /// Filled only when asked for.
    pub ids: Vec<Uuid>,
}

/// `fa`, `en` or `ar`; a customer who never chose is Persian.
fn norm_locale(l: Option<&str>) -> &'static str {
    match l.map(|l| l.trim().to_ascii_lowercase()).as_deref() {
        Some("en") => "en",
        Some("ar") => "ar",
        _ => "fa",
    }
}

/// Counts (and optionally collects) the audience described by the filters, right now.
pub(crate) async fn evaluate(
    n: &Notify,
    conn: &mut PgConnection,
    locale: Option<&str>,
    paid_days: Option<i32>,
    collect: bool,
) -> Result<Evaluated, AudienceError> {
    let users = n.users().ok_or(AudienceError::Unavailable)?;
    let paid = match paid_days {
        Some(_) => Some(
            n.campaign_deps()
                .and_then(|d| d.paid.clone())
                .ok_or(AudienceError::Unavailable)?,
        ),
        None => None,
    };
    let since = paid_days.map(|d| chrono::Utc::now() - chrono::Duration::days(i64::from(d)));
    let consented: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notify.notification_preferences
          WHERE category = $1 AND channel = $2 AND enabled",
    )
    .bind(CAT_MARKETING)
    .bind(DeliveryChannel::Email.key())
    .fetch_one(&mut *conn)
    .await?;

    let mut out = Evaluated {
        consented,
        recipients: 0,
        ids: Vec::new(),
    };
    let mut after = Uuid::nil();
    loop {
        let chunk: Vec<Uuid> = sqlx::query_scalar(
            "SELECT user_id FROM notify.notification_preferences
              WHERE category = $1 AND channel = $2 AND enabled AND user_id > $3
              ORDER BY user_id LIMIT $4",
        )
        .bind(CAT_MARKETING)
        .bind(DeliveryChannel::Email.key())
        .bind(after)
        .bind(CHUNK)
        .fetch_all(&mut *conn)
        .await?;
        let Some(last) = chunk.last().copied() else {
            break;
        };
        after = last;
        let port_err = |e: ports::PortError| {
            tracing::error!(error = %e, "campaign audience lookup failed");
            AudienceError::Unavailable
        };
        let mut keep: Vec<Uuid> = users
            .summaries(&mut *conn, &chunk)
            .await
            .map_err(port_err)?
            .into_iter()
            .filter(|u| {
                u.is_active()
                    && u.verified_email
                        .as_deref()
                        .is_some_and(|e| !e.trim().is_empty())
            })
            .map(|u| u.id)
            .collect();
        if let Some(want) = locale {
            let locales: HashMap<Uuid, Option<String>> = users
                .locales(&mut *conn, &keep)
                .await
                .map_err(port_err)?
                .into_iter()
                .collect();
            keep.retain(|id| {
                locales
                    .get(id)
                    .is_some_and(|l| norm_locale(l.as_deref()) == want)
            });
        }
        if let (Some(port), Some(since)) = (&paid, since) {
            let buyers: HashSet<Uuid> = port
                .with_paid_invoice_since(&mut *conn, &keep, since)
                .await
                .map_err(port_err)?
                .into_iter()
                .collect();
            keep.retain(|id| buyers.contains(id));
        }
        out.recipients += i64::try_from(keep.len()).unwrap_or(i64::MAX);
        if collect {
            out.ids.extend(keep);
            if out.ids.len() > MAX_AUDIENCE {
                return Err(AudienceError::TooLarge);
            }
        }
    }
    Ok(out)
}

/// The unsubscribe link of one recipient.
pub(crate) fn unsubscribe_url(n: &Notify, user: Uuid, campaign: Uuid) -> Option<String> {
    let d = n.campaign_deps()?;
    Some(format!(
        "{}/api/v1/public/unsubscribe/{}",
        d.public_url,
        d.signer.sign(user, campaign)
    ))
}

#[derive(sqlx::FromRow)]
struct Loaded {
    id: Uuid,
    subject: String,
    body: String,
    format: String,
    locale: String,
    audience_locale: Option<String>,
    audience_paid_days: Option<i32>,
}

async fn audit(
    pool: &PgPool,
    campaign: Uuid,
    action: &str,
    meta: serde_json::Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO notify.campaign_audit (id, campaign_id, action, actor_id, meta)
         VALUES ($1, $2, $3, NULL, $4)",
    )
    .bind(kit_db::new_id())
    .bind(campaign)
    .bind(action)
    .bind(meta)
    .execute(pool)
    .await?;
    Ok(())
}

fn job_db(e: sqlx::Error) -> JobError {
    tracing::error!(error = %e, "campaign job database error");
    JobError::retry("database error")
}

impl Notify {
    /// One run of the campaigns job. Safe to run concurrently with itself (rows are claimed with
    /// `SKIP LOCKED`).
    pub async fn run_campaigns(&self) -> Result<TickReport, JobError> {
        let mut report = TickReport::default();
        let Some(deps) = self.campaign_deps() else {
            return Ok(report);
        };
        let deadline = Instant::now() + deps.run.budget;
        // A campaign that cannot start now must not hold back the ones already sending.
        let mut start_error = None;
        match self.start_due_campaigns().await {
            Ok(n) => report.started = n,
            Err(e) => {
                tracing::error!("campaign start failed: {e}");
                start_error = Some(e);
            }
        }
        // A claim older than an hour belongs to a crashed run: it is not retried (at most once).
        sqlx::query(
            "UPDATE notify.campaign_recipients SET status = 'failed', updated_at = now()
              WHERE status = 'claimed' AND claimed_at < now() - interval '1 hour'",
        )
        .execute(self.db().pool())
        .await
        .map_err(job_db)?;

        let mut stalled: HashSet<Uuid> = HashSet::new();
        'outer: loop {
            let ids: Vec<Uuid> = sqlx::query_scalar(
                "SELECT id FROM notify.campaigns WHERE status = 'sending' ORDER BY started_at, id",
            )
            .fetch_all(self.db().pool())
            .await
            .map_err(job_db)?;
            let mut worked = false;
            for id in ids {
                if stalled.contains(&id) {
                    continue;
                }
                if Instant::now() >= deadline {
                    break 'outer;
                }
                match self.send_batch(id, &mut report).await? {
                    BatchEnd::Empty => {}
                    BatchEnd::Sent => worked = true,
                    // Provider trouble or a rate limit: leave this campaign for the next run.
                    BatchEnd::Stalled => {
                        stalled.insert(id);
                    }
                }
            }
            if !worked {
                break;
            }
        }
        report.finished = self.finish_done_campaigns().await?;
        if let Some(e) = start_error {
            return Err(e);
        }
        if report != TickReport::default() {
            tracing::info!(
                started = report.started,
                sent = report.sent,
                failed = report.failed,
                skipped = report.skipped,
                finished = report.finished,
                "campaigns run"
            );
        }
        Ok(report)
    }

    /// Freezes the audience of every scheduled campaign whose time has come.
    async fn start_due_campaigns(&self) -> Result<u32, JobError> {
        let mut started = 0;
        loop {
            let mut tx = self.db().pool().begin().await.map_err(job_db)?;
            let Some(c): Option<Loaded> = sqlx::query_as(
                "SELECT id, subject, body, format, locale, audience_locale, audience_paid_days
                   FROM notify.campaigns
                  WHERE status = 'scheduled' AND scheduled_at <= now()
                  ORDER BY scheduled_at, id LIMIT 1 FOR UPDATE SKIP LOCKED",
            )
            .fetch_optional(&mut *tx)
            .await
            .map_err(job_db)?
            else {
                return Ok(started);
            };
            // On the transaction's own connection: a second one from the pool could deadlock it.
            let audience = match evaluate(
                self,
                &mut tx,
                c.audience_locale.as_deref(),
                c.audience_paid_days,
                true,
            )
            .await
            {
                Ok(a) => a,
                Err(AudienceError::Db(e)) => return Err(job_db(e)),
                // A port is missing or the audience is absurdly large: retry later, nothing is
                // sent, an operator sees the failing job.
                Err(AudienceError::Unavailable) => {
                    return Err(JobError::retry("campaign audience unavailable"));
                }
                // The audience grew past the bound after the send was accepted: stop it for good.
                Err(AudienceError::TooLarge) => {
                    sqlx::query(
                        "UPDATE notify.campaigns
                            SET status = 'canceled', canceled_at = now(), updated_at = now(),
                                version = version + 1
                          WHERE id = $1",
                    )
                    .bind(c.id)
                    .execute(&mut *tx)
                    .await
                    .map_err(job_db)?;
                    sqlx::query(
                        "INSERT INTO notify.campaign_audit (id, campaign_id, action, actor_id, meta)
                         VALUES ($1, $2, 'cancel', NULL, $3)",
                    )
                    .bind(kit_db::new_id())
                    .bind(c.id)
                    .bind(json!({"reason": "audience_too_large"}))
                    .execute(&mut *tx)
                    .await
                    .map_err(job_db)?;
                    tx.commit().await.map_err(job_db)?;
                    continue;
                }
            };
            for chunk in audience.ids.chunks(5000) {
                sqlx::query(
                    "INSERT INTO notify.campaign_recipients (campaign_id, user_id)
                     SELECT $1, unnest($2::uuid[]) ON CONFLICT DO NOTHING",
                )
                .bind(c.id)
                .bind(chunk)
                .execute(&mut *tx)
                .await
                .map_err(job_db)?;
            }
            sqlx::query(
                "UPDATE notify.campaigns
                    SET status = 'sending', started_at = now(), updated_at = now(), version = version + 1
                  WHERE id = $1",
            )
            .bind(c.id)
            .execute(&mut *tx)
            .await
            .map_err(job_db)?;
            sqlx::query(
                "INSERT INTO notify.campaign_audit (id, campaign_id, action, actor_id, meta)
                 VALUES ($1, $2, 'start', NULL, $3)",
            )
            .bind(kit_db::new_id())
            .bind(c.id)
            .bind(json!({"recipients": audience.recipients}))
            .execute(&mut *tx)
            .await
            .map_err(job_db)?;
            tx.commit().await.map_err(job_db)?;
            started += 1;
        }
    }

    async fn campaign_still_sending(&self, id: Uuid) -> Result<bool, JobError> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM notify.campaigns WHERE id = $1 AND status = 'sending')",
        )
        .bind(id)
        .fetch_one(self.db().pool())
        .await
        .map_err(job_db)
    }

    /// Claims one batch of a campaign and sends it.
    async fn send_batch(&self, id: Uuid, report: &mut TickReport) -> Result<BatchEnd, JobError> {
        let (Some(deps), Some(users)) = (self.campaign_deps(), self.users()) else {
            return Ok(BatchEnd::Stalled);
        };
        let Some(sink) = deps.sink.clone() else {
            return Ok(BatchEnd::Stalled);
        };
        let pool = self.db().pool();
        let claimed: Vec<(Uuid, i16)> = sqlx::query_as(
            "WITH picked AS (
                 SELECT r.user_id FROM notify.campaign_recipients r
                   JOIN notify.campaigns c ON c.id = r.campaign_id
                  WHERE r.campaign_id = $1 AND r.status = 'pending' AND c.status = 'sending'
                  ORDER BY r.user_id LIMIT $2 FOR UPDATE OF r SKIP LOCKED)
             UPDATE notify.campaign_recipients r
                SET status = 'claimed', claimed_at = now(), attempts = r.attempts + 1, updated_at = now()
               FROM picked WHERE r.campaign_id = $1 AND r.user_id = picked.user_id
             RETURNING r.user_id, r.attempts",
        )
        .bind(id)
        .bind(deps.run.batch_size)
        .fetch_all(pool)
        .await
        .map_err(job_db)?;
        if claimed.is_empty() {
            return Ok(BatchEnd::Empty);
        }
        let mut claimed = claimed;
        claimed.sort();
        let c: Loaded = sqlx::query_as(
            "SELECT id, subject, body, format, locale, audience_locale, audience_paid_days
               FROM notify.campaigns WHERE id = $1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .map_err(job_db)?;
        let format = MarketingFormat::parse(&c.format).unwrap_or(MarketingFormat::Plain);
        let ids: Vec<Uuid> = claimed.iter().map(|(u, _)| *u).collect();
        // Consent and address are read again now: the audience may be hours old.
        let consent: HashSet<Uuid> = sqlx::query_scalar(
            "SELECT user_id FROM notify.notification_preferences
              WHERE user_id = ANY($1) AND category = $2 AND channel = $3 AND enabled",
        )
        .bind(&ids)
        .bind(CAT_MARKETING)
        .bind(DeliveryChannel::Email.key())
        .fetch_all(pool)
        .await
        .map_err(job_db)?
        .into_iter()
        .collect();
        let summaries = {
            let mut conn = pool.acquire().await.map_err(job_db)?;
            users
                .summaries(&mut conn, &ids)
                .await
                .map_err(|_| JobError::retry("user lookup failed"))?
        };
        let by_id: HashMap<Uuid, _> = summaries.into_iter().map(|u| (u.id, u)).collect();
        let pause = if deps.run.per_second == 0 {
            Duration::ZERO
        } else {
            Duration::from_millis(1000 / u64::from(deps.run.per_second))
        };

        let mut stalled = false;
        // Not attempted: the claim is undone, attempt included.
        let mut pending_release: Vec<Uuid> = Vec::new();
        // Attempted and failed for now: pending again, the attempt counts towards the maximum.
        let mut retry: Vec<Uuid> = Vec::new();
        for (user, attempts) in claimed {
            if stalled || !self.campaign_still_sending(id).await? {
                // Cancelled (or provider trouble): give the rest back, send nothing more.
                pending_release.push(user);
                stalled = true;
                continue;
            }
            let email = by_id
                .get(&user)
                .filter(|u| u.is_active())
                .and_then(|u| u.verified_email.clone())
                .filter(|e| !e.trim().is_empty());
            let (Some(email), true) = (email, consent.contains(&user)) else {
                self.set_recipient(id, user, "skipped").await?;
                report.skipped += 1;
                continue;
            };
            let Some(url) = unsubscribe_url(self, user, id) else {
                pending_release.push(user);
                stalled = true;
                continue;
            };
            let mail = render_mail(
                &Content {
                    subject: &c.subject,
                    body: &c.body,
                    format,
                    locale: &c.locale,
                },
                &url,
                false,
            );
            match sink.send_marketing_in(&email, &mail, &url, &c.locale).await {
                Ok(()) => {
                    self.set_recipient(id, user, "sent").await?;
                    report.sent += 1;
                }
                Err(NotifyError::Unreachable | NotifyError::RateLimited { .. }) => {
                    if attempts >= deps.run.max_attempts {
                        self.set_recipient(id, user, "failed").await?;
                        report.failed += 1;
                    } else {
                        retry.push(user);
                    }
                    stalled = true;
                }
                Err(_) => {
                    self.set_recipient(id, user, "failed").await?;
                    report.failed += 1;
                }
            }
            if !pause.is_zero() {
                tokio::time::sleep(pause).await;
            }
        }
        if !retry.is_empty() {
            sqlx::query(
                "UPDATE notify.campaign_recipients SET status = 'pending', updated_at = now()
                  WHERE campaign_id = $1 AND user_id = ANY($2) AND status = 'claimed'",
            )
            .bind(id)
            .bind(&retry)
            .execute(pool)
            .await
            .map_err(job_db)?;
        }
        if !pending_release.is_empty() {
            // Back to pending; the attempt that was not made does not count.
            sqlx::query(
                "UPDATE notify.campaign_recipients
                    SET status = 'pending', attempts = GREATEST(attempts - 1, 0), updated_at = now()
                  WHERE campaign_id = $1 AND user_id = ANY($2) AND status = 'claimed'",
            )
            .bind(id)
            .bind(&pending_release)
            .execute(pool)
            .await
            .map_err(job_db)?;
        }
        Ok(if stalled {
            BatchEnd::Stalled
        } else {
            BatchEnd::Sent
        })
    }

    async fn set_recipient(
        &self,
        campaign: Uuid,
        user: Uuid,
        status: &str,
    ) -> Result<(), JobError> {
        sqlx::query(
            "UPDATE notify.campaign_recipients SET status = $3, updated_at = now()
              WHERE campaign_id = $1 AND user_id = $2",
        )
        .bind(campaign)
        .bind(user)
        .bind(status)
        .execute(self.db().pool())
        .await
        .map_err(job_db)?;
        Ok(())
    }

    /// Closes the `sending` campaigns that have nothing left to send.
    async fn finish_done_campaigns(&self) -> Result<u32, JobError> {
        let pool = self.db().pool();
        let done: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE notify.campaigns c
                SET status = 'sent', finished_at = now(), updated_at = now(), version = version + 1
              WHERE c.status = 'sending' AND NOT EXISTS (
                    SELECT 1 FROM notify.campaign_recipients r
                     WHERE r.campaign_id = c.id AND r.status IN ('pending', 'claimed'))
          RETURNING c.id",
        )
        .fetch_all(pool)
        .await
        .map_err(job_db)?;
        for id in &done {
            let stats = crate::campaign_admin::stats_of(pool, &[*id])
                .await
                .map_err(job_db)?
                .remove(id)
                .unwrap_or_default();
            audit(
                pool,
                *id,
                "finish",
                json!({"recipients": stats.total, "sent": stats.sent, "failed": stats.failed, "skipped": stats.skipped}),
            )
            .await
            .map_err(job_db)?;
        }
        Ok(u32::try_from(done.len()).unwrap_or(u32::MAX))
    }
}

enum BatchEnd {
    /// Nothing was left to claim.
    Empty,
    /// A batch went through; there may be more.
    Sent,
    /// Stop for this run (provider trouble, rate limit, cancel, missing wiring).
    Stalled,
}
