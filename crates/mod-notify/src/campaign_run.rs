//! The background job that sends campaigns.
//!
//! * **Job** `notify.campaigns_run` (every minute, and once right after a send request): starts
//!   campaigns whose time has come (the audience is frozen as user ids), then sends in small
//!   batches at a limited rate, then closes campaigns with nothing left to send. A recipient is
//!   marked right before the message goes to the provider and is never tried again when the outcome
//!   is unknown (a crash, a connection lost while sending): such a message may be lost, but nobody
//!   gets it twice. Everyone else who was claimed goes back to waiting. Consent is read again for
//!   every batch.
//! * **One sender at a time**: a run sends only while it holds the lease in `notify.campaign_run`,
//!   on whatever server, so runs that overlap do not multiply the rate. Every message renews the
//!   lease and is refused without it. A lease, not an advisory lock: it keeps no connection.
//! * **Cancel** flips the campaign status; the claim query and a per-message check both look at
//!   it, so nothing more is sent after the flip except the message already being handed over.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::campaign::{Content, MarketingFormat, render_body, render_mail_with};
use crate::campaign_admin::stats_of;
use crate::campaign_audience::{AudienceError, drop_withdrawn, evaluate};
use crate::mail::MailSink;
use crate::mail_failover::{is_about_address, is_recipient_rejection};
use crate::preferences::{CAT_MARKETING, DeliveryChannel};
use crate::{Notify, NotifyError};
use kit_db::Uuid;
use kit_jobs::{CancellationToken, JobError};
use ports::users::UserDirectoryPort;
use serde_json::json;

/// The scheduled job that starts and sends campaigns.
pub const CAMPAIGNS_JOB: &str = "notify.campaigns_run";

/// Refused addresses in a row after which a run leaves the campaign and does not believe the
/// refusals: a provider that refuses the sender with an address code must not use up the audience.
const MAX_REJECTIONS: usize = 5;
/// Temporary refusals in a row after which the provider, not the recipients, is the likely cause.
const MAX_DEFERRALS: u32 = 3;
/// Delivery claims older than this are deleted; no job is retried or replayed after so long.
const DELIVERY_RETENTION_DAYS: i32 = 180;
/// How long a lease lasts without being renewed. Longer than one message can take on two
/// transports; a run that died holds up the next one this long.
const LEASE_SECS: f64 = 180.0;
/// Longest wait for one message. Below the lease, which is renewed right before: the next run settles what
/// this one has handed over.
const SEND_WITHIN: Duration = Duration::from_secs(150);

/// A message whose sending is given up may have arrived.
async fn within_lease(
    sending: impl Future<Output = Result<(), NotifyError>>,
) -> Result<(), NotifyError> {
    tokio::time::timeout(SEND_WITHIN, sending)
        .await
        .unwrap_or(Err(NotifyError::Uncertain))
}

/// How fast the job sends.
#[derive(Debug, Clone, Copy)]
pub struct RunConfig {
    /// Messages claimed at once.
    pub batch_size: i64,
    /// Messages per second at most (0 = no pause, for tests). Only one run sends at a time, on all
    /// servers together, so this is the rate the provider sees.
    pub per_second: u32,
    /// One job run stops starting new batches after this long (the next run continues).
    pub budget: Duration,
    /// Sends tried per recipient before it counts as failed: after temporary refusals of the address,
    /// and after refusals that may have been about the sender. Trouble that hits everyone (a refused
    /// login, a TLS error, a rate limit, a provider that is down) counts for nobody; after three days of
    /// it without one accepted message a campaign is given up, its waiting recipients as failed.
    ///
    /// A message that ends without an answer may have arrived, so its recipient counts as failed at
    /// once. The campaign then pauses before the next one: a tenth of `retry_delay`, twice as long after
    /// each further one in a row, an hour at most.
    pub max_attempts: i16,
    /// How long a recipient waits after the first temporary failure; twice as long after the
    /// second, three times as long after the third, and so on. Greylisting servers want several
    /// minutes.
    pub retry_delay: Duration,
}

impl Default for RunConfig {
    fn default() -> Self {
        RunConfig {
            batch_size: 25,
            per_second: 10,
            budget: Duration::from_secs(45),
            max_attempts: 3,
            retry_delay: Duration::from_secs(10 * 60),
        }
    }
}

/// What one run did (counts only).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TickReport {
    /// Scheduled campaigns that began sending.
    pub started: u32,
    /// Messages accepted by the mail provider.
    pub sent: u32,
    /// Recipients marked failed after a send attempt (stale claims swept by the run are not
    /// counted).
    pub failed: u32,
    /// Recipients dropped: consent withdrawn, account not active or no verified e-mail.
    pub skipped: u32,
    /// Campaigns closed as `sent`.
    pub finished: u32,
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

pub(crate) fn job_db(e: sqlx::Error) -> JobError {
    tracing::error!(error = %kit_db::Redacted(&e), "campaign job database error");
    JobError::retry("database error")
}

impl Notify {
    /// [`Notify::run_campaigns_until`] for a host without a shutdown signal. A deploy then cuts the
    /// run off: the message under way is given up and sending pauses for up to three minutes.
    ///
    /// # Errors
    ///
    /// Those of [`Notify::run_campaigns_until`].
    pub async fn run_campaigns(&self) -> Result<TickReport, JobError> {
        self.run_campaigns_until(&CancellationToken::new()).await
    }

    /// One run of the campaigns job. Pass the `shutdown` token of the job's
    /// [`JobCtx`](kit_jobs::JobCtx): once it is cancelled the message under way is finished, the
    /// recipients still waiting are given back at once, and the run ends with `Ok`; the next one
    /// goes on.
    ///
    /// Safe to call at any time, on any server. While another run is sending, this one only starts
    /// the campaigns that are due and returns; the other one or the next scheduled run sends them.
    ///
    /// # Errors
    ///
    /// Always [`JobError::Retry`]: the database or a port failed, or the audience of a due campaign
    /// could not be read. What was sent until then is recorded, and a retry goes on after it. Mail
    /// provider trouble is not an error.
    pub async fn run_campaigns_until(
        &self,
        shutdown: &CancellationToken,
    ) -> Result<TickReport, JobError> {
        let mut report = TickReport::default();
        self.prune_deliveries().await?;
        let Some(deps) = self.campaign_deps() else {
            return Ok(report);
        };
        let run = Run {
            id: kit_db::new_id(),
            config: deps.run,
            deadline: Instant::now() + deps.run.budget,
            shutdown,
        };
        // A campaign that cannot start now must not hold back the ones already sending.
        let (started, start) = self.start_due_campaigns(shutdown).await;
        report.started = started;
        if let Err(e) = &start {
            tracing::error!("campaign start failed: {e}");
        }
        let mut streaks = HashMap::new();
        while self.take_lease(run.id).await? {
            let sent = self.send_campaigns(&run, &mut streaks, &mut report).await;
            let released = self.release_lease(run.id).await;
            sent.and(released)?;
            // Another run may have started a campaign after the last look and left it to this one,
            // because the lease was still taken.
            if run.is_over() || !self.has_other_campaigns(&streaks).await? {
                break;
            }
        }
        start?;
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

    /// `false` while another run holds the lease.
    async fn take_lease(&self, run: Uuid) -> Result<bool, JobError> {
        let r = sqlx::query(
            "INSERT INTO notify.campaign_run AS l (holder, leased_until)
             VALUES ($1, now() + make_interval(secs => $2))
             ON CONFLICT (singleton) DO UPDATE
                SET holder = EXCLUDED.holder, leased_until = EXCLUDED.leased_until
              WHERE l.holder IS NULL OR l.leased_until <= now()",
        )
        .bind(run)
        .bind(LEASE_SECS)
        .execute(self.db().pool())
        .await
        .map_err(job_db)?;
        Ok(r.rows_affected() == 1)
    }

    async fn release_lease(&self, run: Uuid) -> Result<(), JobError> {
        sqlx::query("UPDATE notify.campaign_run SET holder = NULL WHERE holder = $1")
            .bind(run)
            .execute(self.db().pool())
            .await
            .map_err(job_db)?;
        Ok(())
    }

    /// Whether a campaign is being sent that this run has not looked at.
    async fn has_other_campaigns(&self, seen: &HashMap<Uuid, Streak>) -> Result<bool, JobError> {
        let seen: Vec<Uuid> = seen.keys().copied().collect();
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM notify.campaigns WHERE status = 'sending' AND id <> ALL($1))",
        )
        .bind(seen)
        .fetch_one(self.db().pool())
        .await
        .map_err(job_db)
    }

    /// Everything the holder of the lease does.
    async fn send_campaigns(
        &self,
        run: &Run<'_>,
        streaks: &mut HashMap<Uuid, Streak>,
        report: &mut TickReport,
    ) -> Result<(), JobError> {
        self.sweep_claims(run).await?;
        let sent = self.send_batches(run, streaks, report).await;
        // Also after an error: these recipients must not stay failed because of it.
        let returned = self.settle_refusals(run, streaks).await;
        sent?;
        report.failed = report.failed.saturating_sub(returned?);
        report.finished += self.finish_done_campaigns().await?;
        self.count_closed_campaigns().await
    }

    /// Settles the claims of runs that died. The lease is ours, so the claims of every other run are
    /// settled at once: it lasts longer than a message can take. One not handed over yet waits again.
    /// One handed over may have been sent, so it is not repeated; should its run be alive after all, it
    /// still records that the message was accepted. The same goes for a claim without `claim_run`: a
    /// process of a version before that column made it, and such a process never recorded the handing
    /// over. It took no lease either, so only the time tells that it is gone.
    async fn sweep_claims(&self, run: &Run<'_>) -> Result<(), JobError> {
        sqlx::query(
            "UPDATE notify.campaign_recipients
                SET status = CASE WHEN handed_at IS NULL AND claim_run IS NOT NULL
                                  THEN 'pending' ELSE 'failed' END,
                    claim_run = NULL, updated_at = now()
              WHERE status = 'claimed'
                AND (claim_run <> $1
                     OR (claim_run IS NULL AND claimed_at < now() - interval '1 hour'))",
        )
        .bind(run.id)
        .execute(self.db().pool())
        .await
        .map_err(job_db)?;
        // Refusals nobody looked at again (see `settle_refusals`): the run died before.
        sqlx::query(
            "UPDATE notify.campaign_recipients r
                SET status = CASE WHEN c.status = 'sending' AND r.attempts < $2
                                  THEN 'pending' ELSE 'failed' END,
                    refused_by = NULL, handed_at = NULL, claim_run = NULL, updated_at = now()
               FROM notify.campaigns c
              WHERE c.id = r.campaign_id AND r.refused_by <> $1",
        )
        .bind(run.id)
        .bind(run.config.max_attempts)
        .execute(self.db().pool())
        .await
        .map_err(job_db)?;
        Ok(())
    }

    async fn send_batches(
        &self,
        run: &Run<'_>,
        streaks: &mut HashMap<Uuid, Streak>,
        report: &mut TickReport,
    ) -> Result<(), JobError> {
        let mut stalled: HashSet<Uuid> = HashSet::new();
        loop {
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
                if run.is_over() {
                    return Ok(());
                }
                let streak = streaks.entry(id).or_default();
                match self.send_batch(run, id, streak, report).await? {
                    BatchEnd::Empty => {}
                    BatchEnd::Sent => worked = true,
                    // Provider trouble or a rate limit: leave this campaign for the next run.
                    BatchEnd::Stalled => {
                        stalled.insert(id);
                    }
                }
            }
            if !worked {
                return Ok(());
            }
        }
    }

    /// Looks again at the addresses refused since the last accepted message. They are believed when
    /// the provider took other mail of the campaign in this run and only a few were refused after
    /// it. Otherwise the sender may be what it refuses: they wait and are tried again, but no more
    /// than `max_attempts` times, so a list of bad addresses still ends. Returns how many wait.
    async fn settle_refusals(
        &self,
        run: &Run<'_>,
        streaks: &mut HashMap<Uuid, Streak>,
    ) -> Result<u32, JobError> {
        let mut returned = 0;
        for (campaign, s) in streaks.iter_mut() {
            let refused = std::mem::take(&mut s.refused);
            if refused.is_empty() {
                continue;
            }
            let believed = s.accepted && refused.len() < MAX_REJECTIONS;
            let waiting: Vec<bool> = sqlx::query_scalar(
                "UPDATE notify.campaign_recipients r
                    SET status = CASE WHEN $4 OR c.status <> 'sending' OR r.attempts >= $5
                                      THEN 'failed' ELSE 'pending' END,
                        refused_by = NULL, handed_at = NULL, claim_run = NULL, updated_at = now(),
                        next_attempt_at = now() + make_interval(secs => $6::float8 * r.attempts)
                   FROM notify.campaigns c
                  WHERE c.id = $1 AND r.campaign_id = $1 AND r.user_id = ANY($2)
                    AND r.refused_by = $3
              RETURNING r.status = 'pending'",
            )
            .bind(campaign)
            .bind(refused)
            .bind(run.id)
            .bind(believed)
            .bind(run.config.max_attempts)
            .bind(run.config.retry_delay.as_secs_f64())
            .fetch_all(self.db().pool())
            .await
            .map_err(job_db)?;
            if believed {
                continue;
            }
            let n = u32::try_from(waiting.iter().filter(|w| **w).count()).unwrap_or(u32::MAX);
            tracing::warn!(%campaign, returned = n, "campaign addresses refused in a row, trying again later");
            returned += n;
        }
        Ok(returned)
    }

    /// Freezes the audience of every scheduled campaign whose time has come.
    /// One whose audience cannot be read now is left for the next run and does not hold back the
    /// others; the error is reported after them.
    async fn start_due_campaigns(
        &self,
        shutdown: &CancellationToken,
    ) -> (u32, Result<(), JobError>) {
        let mut started = 0;
        let mut unavailable = Vec::new();
        while !shutdown.is_cancelled() {
            match self.start_next(&mut unavailable).await {
                Ok(StartEnd::None) => break,
                Ok(StartEnd::Started) => started += 1,
                Ok(StartEnd::Skipped) => {}
                Err(e) => return (started, Err(e)),
            }
        }
        let result = if unavailable.is_empty() {
            Ok(())
        } else {
            Err(JobError::retry("campaign audience unavailable"))
        };
        (started, result)
    }

    async fn start_next(&self, unavailable: &mut Vec<Uuid>) -> Result<StartEnd, JobError> {
        let mut tx = self.db().pool().begin().await.map_err(job_db)?;
        let Some(c): Option<Loaded> = sqlx::query_as(
            "SELECT id, subject, body, format, locale, audience_locale, audience_paid_days
                   FROM notify.campaigns
                  WHERE status = 'scheduled' AND scheduled_at <= now() AND id <> ALL($1)
                  ORDER BY scheduled_at, id LIMIT 1 FOR UPDATE SKIP LOCKED",
        )
        .bind(&*unavailable)
        .fetch_optional(&mut *tx)
        .await
        .map_err(job_db)?
        else {
            return Ok(StartEnd::None);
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
                unavailable.push(c.id);
                return Ok(StartEnd::Skipped);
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
                return Ok(StartEnd::Skipped);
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
        let gone = drop_withdrawn(&mut tx, c.id).await.map_err(job_db)?;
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
        .bind(json!({"recipients": audience.recipients - gone}))
        .execute(&mut *tx)
        .await
        .map_err(job_db)?;
        tx.commit().await.map_err(job_db)?;
        Ok(StartEnd::Started)
    }

    /// Marks one claimed recipient as being handed to the provider and counts the attempt. `None`:
    /// the campaign was cancelled or the account erased meanwhile, or the lease is no longer ours.
    async fn hand_over(
        &self,
        run: Uuid,
        campaign: Uuid,
        user: Uuid,
    ) -> Result<Option<i16>, JobError> {
        sqlx::query_scalar(
            "WITH held AS (
                 UPDATE notify.campaign_run SET leased_until = now() + make_interval(secs => $4)
                  WHERE holder = $3 RETURNING holder)
             UPDATE notify.campaign_recipients r
                SET handed_at = now(), attempts = r.attempts + 1, updated_at = now()
               FROM notify.campaigns c, held
              WHERE c.id = $1 AND c.status = 'sending' AND r.campaign_id = $1 AND r.user_id = $2
                AND r.status = 'claimed' AND r.handed_at IS NULL AND r.claim_run = held.holder
          RETURNING r.attempts",
        )
        .bind(campaign)
        .bind(user)
        .bind(run)
        .bind(LEASE_SECS)
        .fetch_optional(self.db().pool())
        .await
        .map_err(job_db)
    }

    /// Whether the campaign still sends and this run still holds the lease.
    async fn may_go_on(&self, run: Uuid, campaign: Uuid) -> Result<bool, JobError> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM notify.campaigns c, notify.campaign_run l
                             WHERE c.id = $1 AND c.status = 'sending' AND l.holder = $2)",
        )
        .bind(campaign)
        .bind(run)
        .fetch_one(self.db().pool())
        .await
        .map_err(job_db)
    }

    /// Claims one batch of a campaign and sends it. Whatever ends the batch early, the recipients
    /// not handed over go back to waiting.
    async fn send_batch(
        &self,
        run: &Run<'_>,
        id: Uuid,
        streak: &mut Streak,
        report: &mut TickReport,
    ) -> Result<BatchEnd, JobError> {
        let (Some(deps), Some(users)) = (self.campaign_deps(), self.users()) else {
            return Ok(BatchEnd::Stalled);
        };
        let Some(sink) = deps.sink.clone() else {
            return Ok(BatchEnd::Stalled);
        };
        let mut claimed: Vec<Uuid> = sqlx::query_scalar(
            "WITH picked AS (
                 SELECT r.user_id FROM notify.campaign_recipients r
                   JOIN notify.campaigns c ON c.id = r.campaign_id
                  WHERE r.campaign_id = $1 AND r.status = 'pending' AND c.status = 'sending'
                    AND r.next_attempt_at <= now()
                    AND (c.paused_until IS NULL OR c.paused_until <= now())
                  ORDER BY r.next_attempt_at, r.user_id LIMIT $2 FOR UPDATE OF r SKIP LOCKED)
             UPDATE notify.campaign_recipients r
                SET status = 'claimed', claimed_at = now(), handed_at = NULL, claim_run = $3,
                    updated_at = now()
               FROM picked WHERE r.campaign_id = $1 AND r.user_id = picked.user_id
             RETURNING r.user_id",
        )
        .bind(id)
        .bind(run.config.batch_size)
        .bind(run.id)
        .fetch_all(self.db().pool())
        .await
        .map_err(job_db)?;
        if claimed.is_empty() {
            return Ok(BatchEnd::Empty);
        }
        claimed.sort_unstable();
        let batch = Batch {
            campaign: id,
            claimed: &claimed,
            run,
        };
        let end = self
            .deliver(&batch, users, sink.as_ref(), streak, report)
            .await;
        // Skipped, sent and failed ones have left the state, so only the untouched ones match.
        sqlx::query(
            "UPDATE notify.campaign_recipients
                SET status = 'pending', claim_run = NULL, updated_at = now()
              WHERE campaign_id = $1 AND user_id = ANY($2) AND status = 'claimed'
                AND handed_at IS NULL AND claim_run = $3",
        )
        .bind(id)
        .bind(&claimed)
        .bind(run.id)
        .execute(self.db().pool())
        .await
        .map_err(job_db)?;
        end
    }

    async fn deliver(
        &self,
        batch: &Batch<'_>,
        users: &dyn UserDirectoryPort,
        sink: &dyn MailSink,
        streak: &mut Streak,
        report: &mut TickReport,
    ) -> Result<BatchEnd, JobError> {
        let pool = self.db().pool();
        let id = batch.campaign;
        let c: Loaded = sqlx::query_as(
            "SELECT id, subject, body, format, locale, audience_locale, audience_paid_days
               FROM notify.campaigns WHERE id = $1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .map_err(job_db)?;
        let content = Content {
            subject: &c.subject,
            body: &c.body,
            format: MarketingFormat::parse(&c.format).unwrap_or(MarketingFormat::Plain),
            locale: &c.locale,
        };
        let body = render_body(&content);
        let addresses = self.current_addresses(users, batch.claimed).await?;
        let run = batch.run;
        for user in batch.claimed {
            if run.shutdown.is_cancelled() {
                return Ok(BatchEnd::Stalled);
            }
            let Some(email) = addresses.get(user) else {
                self.set_recipient(id, *user, "skipped").await?;
                report.skipped += 1;
                continue;
            };
            let Some(url) = unsubscribe_url(self, *user, id) else {
                return Ok(BatchEnd::Stalled);
            };
            let mail = render_mail_with(&body, &content, &url, false);
            let Some(attempts) = self.hand_over(run.id, id, *user).await? else {
                if self.may_go_on(run.id, id).await? {
                    // Only this recipient is gone: the account was erased meanwhile.
                    continue;
                }
                return Ok(BatchEnd::Stalled);
            };
            let result =
                within_lease(sink.send_marketing_in(email, &mail, &url, content.locale)).await;
            let go_on = match result {
                Ok(()) => {
                    self.set_recipient(id, *user, "sent").await?;
                    report.sent += 1;
                    if !streak.accepted || streak.troubled {
                        self.trouble_over(id).await?;
                    }
                    self.believe(run.id, id, &streak.refused).await?;
                    *streak = Streak {
                        accepted: true,
                        ..Streak::default()
                    };
                    true
                }
                // About this address only: the next recipient may well work. Failed for now; see
                // `settle_refusals`.
                Err(e) if e == NotifyError::BadRecipient || is_recipient_rejection(&e) => {
                    self.refused(run.id, id, *user).await?;
                    report.failed += 1;
                    streak.refused.push(*user);
                    streak.refused.len() < MAX_REJECTIONS
                }
                // It may have arrived: a second copy is worse than a missing one.
                Err(NotifyError::Uncertain) => {
                    self.set_recipient(id, *user, "failed").await?;
                    report.failed += 1;
                    self.pause(id, run.config.retry_delay / 10).await?;
                    report.failed += self.trouble(id).await?;
                    false
                }
                Err(e) => {
                    tracing::warn!(campaign = %id, error = %e, "campaign mail not accepted");
                    // A server that took other mail in this run is not down.
                    let own =
                        is_about_address(&e) || (e == NotifyError::Unreachable && streak.accepted);
                    if own && attempts >= run.config.max_attempts {
                        self.set_recipient(id, *user, "failed").await?;
                        report.failed += 1;
                    } else {
                        let delay = run.config.retry_delay * attempts.unsigned_abs().into();
                        self.retry_later(id, *user, delay, own).await?;
                    }
                    if !own {
                        streak.troubled = true;
                        report.failed += self.trouble(id).await?;
                    }
                    streak.deferred += 1;
                    // One server may refuse for now (greylisting), or one domain not resolve. Anything
                    // else (rate limit, refused login, TLS) would hit everyone: stop the batch at once.
                    (e == NotifyError::Unreachable || is_about_address(&e))
                        && streak.deferred < MAX_DEFERRALS
                }
            };
            if !go_on {
                return Ok(BatchEnd::Stalled);
            }
            if run.config.per_second > 0 {
                let pause = tokio::time::sleep(Duration::from_secs(1) / run.config.per_second);
                let _ = run.shutdown.run_until_cancelled(pause).await;
            }
        }
        Ok(BatchEnd::Sent)
    }

    /// The verified addresses of those who may still get the mail. Consent and address are read
    /// again here: the audience may be hours old.
    async fn current_addresses(
        &self,
        users: &dyn UserDirectoryPort,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, String>, JobError> {
        let mut conn = self.db().pool().acquire().await.map_err(job_db)?;
        let consent: Vec<Uuid> = sqlx::query_scalar(
            "SELECT user_id FROM notify.notification_preferences
              WHERE user_id = ANY($1) AND category = $2 AND channel = $3 AND enabled",
        )
        .bind(ids)
        .bind(CAT_MARKETING)
        .bind(DeliveryChannel::Email.key())
        .fetch_all(&mut *conn)
        .await
        .map_err(job_db)?;
        let found = users.summaries(&mut conn, &consent).await.map_err(|e| {
            tracing::error!(error = %e, "campaign recipient lookup failed");
            JobError::retry("user lookup failed")
        })?;
        Ok(found
            .into_iter()
            .filter(|u| u.is_active())
            .filter_map(|u| Some((u.id, u.verified_email.filter(|e| !e.trim().is_empty())?)))
            .collect())
    }

    /// `counted`: the attempt was about this recipient; otherwise it is taken back.
    async fn retry_later(
        &self,
        campaign: Uuid,
        user: Uuid,
        delay: Duration,
        counted: bool,
    ) -> Result<(), JobError> {
        sqlx::query(
            "UPDATE notify.campaign_recipients
                SET status = 'pending', handed_at = NULL, claim_run = NULL, updated_at = now(),
                    next_attempt_at = now() + make_interval(secs => $3),
                    attempts = attempts - CASE WHEN $4 THEN 0 ELSE 1 END
              WHERE campaign_id = $1 AND user_id = $2 AND status = 'claimed'",
        )
        .bind(campaign)
        .bind(user)
        .bind(delay.as_secs_f64())
        .bind(counted)
        .execute(self.db().pool())
        .await
        .map_err(job_db)?;
        Ok(())
    }

    /// Marks a recipient failed whose address the provider refused, until `settle_refusals`.
    async fn refused(&self, run: Uuid, campaign: Uuid, user: Uuid) -> Result<(), JobError> {
        sqlx::query(
            "UPDATE notify.campaign_recipients
                SET status = 'failed', refused_by = $3, updated_at = now()
              WHERE campaign_id = $1 AND user_id = $2",
        )
        .bind(campaign)
        .bind(user)
        .bind(run)
        .execute(self.db().pool())
        .await
        .map_err(job_db)?;
        Ok(())
    }

    /// Refusals before an accepted message are about the addresses: they stay failed for good, and no
    /// later run looks at them again.
    async fn believe(&self, run: Uuid, campaign: Uuid, users: &[Uuid]) -> Result<(), JobError> {
        if users.is_empty() {
            return Ok(());
        }
        sqlx::query(
            "UPDATE notify.campaign_recipients SET refused_by = NULL
              WHERE campaign_id = $1 AND user_id = ANY($2) AND refused_by = $3",
        )
        .bind(campaign)
        .bind(users)
        .bind(run)
        .execute(self.db().pool())
        .await
        .map_err(job_db)?;
        Ok(())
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

    /// Closes the `sending` campaigns that have nothing left to send, each with its audit row.
    async fn finish_done_campaigns(&self) -> Result<u32, JobError> {
        let mut finished = 0;
        loop {
            let mut tx = self.db().pool().begin().await.map_err(job_db)?;
            // Two checks: each has a partial index, `IN` would have none.
            let done: Option<Uuid> = sqlx::query_scalar(
                "UPDATE notify.campaigns
                    SET status = 'sent', finished_at = now(), updated_at = now(), version = version + 1
                  WHERE id = (SELECT c.id FROM notify.campaigns c
                               WHERE c.status = 'sending'
                                 AND NOT EXISTS (SELECT 1 FROM notify.campaign_recipients r
                                      WHERE r.campaign_id = c.id AND r.status = 'pending')
                                 AND NOT EXISTS (SELECT 1 FROM notify.campaign_recipients r
                                      WHERE r.campaign_id = c.id AND r.status = 'claimed')
                               LIMIT 1 FOR UPDATE SKIP LOCKED)
              RETURNING id",
            )
            .fetch_optional(&mut *tx)
            .await
            .map_err(job_db)?;
            let Some(id) = done else {
                return Ok(finished);
            };
            let s = stats_of(&mut tx, &[id])
                .await
                .map_err(job_db)?
                .remove(&id)
                .unwrap_or_default();
            sqlx::query(
                "INSERT INTO notify.campaign_audit (id, campaign_id, action, actor_id, meta)
                 VALUES ($1, $2, 'finish', NULL, $3)",
            )
            .bind(kit_db::new_id())
            .bind(id)
            .bind(json!({"recipients": s.total, "sent": s.sent, "failed": s.failed, "skipped": s.skipped}))
            .execute(&mut *tx)
            .await
            .map_err(job_db)?;
            tx.commit().await.map_err(job_db)?;
            finished += 1;
        }
    }

    /// Stores the final counts of closed campaigns, a few per run. A cancelled one waits until the
    /// message that was under way is settled.
    async fn count_closed_campaigns(&self) -> Result<(), JobError> {
        sqlx::query(
            "UPDATE notify.campaigns c
                SET total_count = s.total, sent_count = s.sent, failed_count = s.failed,
                    skipped_count = s.skipped
               FROM (SELECT p.id, count(r.user_id) AS total,
                            count(*) FILTER (WHERE r.status = 'sent') AS sent,
                            count(*) FILTER (WHERE r.status = 'failed') AS failed,
                            count(*) FILTER (WHERE r.status = 'skipped') AS skipped
                       FROM (SELECT id FROM notify.campaigns q
                              WHERE status IN ('sent', 'canceled') AND total_count IS NULL
                                AND NOT EXISTS (SELECT 1 FROM notify.campaign_recipients w
                                                 WHERE w.campaign_id = q.id AND w.status = 'claimed')
                              ORDER BY id LIMIT 10) p
                       LEFT JOIN notify.campaign_recipients r ON r.campaign_id = p.id
                      GROUP BY p.id) s
              WHERE c.id = s.id AND c.total_count IS NULL",
        )
        .execute(self.db().pool())
        .await
        .map_err(job_db)?;
        Ok(())
    }

    async fn prune_deliveries(&self) -> Result<(), JobError> {
        sqlx::query(
            "DELETE FROM notify.deliveries WHERE (dedupe_key, channel) IN (
                 SELECT dedupe_key, channel FROM notify.deliveries
                  WHERE created_at < now() - make_interval(days => $1)
                  ORDER BY created_at LIMIT 1000)",
        )
        .bind(DELIVERY_RETENTION_DAYS)
        .execute(self.db().pool())
        .await
        .map_err(job_db)?;
        Ok(())
    }
}

/// One call of the job.
struct Run<'a> {
    /// Marks the lease and the claims as this run's.
    id: Uuid,
    config: RunConfig,
    deadline: Instant,
    shutdown: &'a CancellationToken,
}

impl Run<'_> {
    /// Out of time or told to stop: no new batch.
    fn is_over(&self) -> bool {
        Instant::now() >= self.deadline || self.shutdown.is_cancelled()
    }
}

/// What came back in a row from the provider, per campaign and run; a delivery resets it.
#[derive(Default)]
struct Streak {
    /// The provider took a message of this campaign in this run.
    accepted: bool,
    /// Whose addresses were refused since then.
    refused: Vec<Uuid>,
    /// Trouble was noted since then.
    troubled: bool,
    deferred: u32,
}

struct Batch<'a> {
    campaign: Uuid,
    claimed: &'a [Uuid],
    run: &'a Run<'a>,
}

enum StartEnd {
    /// No other campaign is due.
    None,
    Started,
    /// Not startable now, or stopped for good; there may be more.
    Skipped,
}

enum BatchEnd {
    /// Nothing was left to claim.
    Empty,
    /// A batch went through; there may be more.
    Sent,
    /// Stop for this run (provider trouble, rate limit, cancel, shutdown, missing wiring).
    Stalled,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_mail_sink_that_never_answers_is_given_up_before_the_lease_ends() {
        let started = tokio::time::Instant::now();
        let end = within_lease(std::future::pending()).await;
        assert_eq!(end, Err(NotifyError::Uncertain));
        assert!(started.elapsed() < Duration::from_secs_f64(LEASE_SECS));
        assert_eq!(within_lease(async { Ok(()) }).await, Ok(()));
    }
}
