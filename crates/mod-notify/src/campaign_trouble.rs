//! What a campaign remembers about a provider that does not take its messages: how long that has
//! lasted, and until when it waits.

use std::time::Duration;

use kit_db::Uuid;
use kit_jobs::JobError;

use crate::Notify;
use crate::campaign_run::job_db;

/// A campaign is given up when the provider has taken none of its messages for this long.
const GIVE_UP_DAYS: i32 = 3;

impl Notify {
    /// Notes trouble that is not about one recipient, and gives the campaign up after [`GIVE_UP_DAYS`]
    /// of it: everyone still waiting fails, so that it ends. Returns how many. Only the holder of the
    /// lease calls it, so the claims are its own.
    pub(crate) async fn trouble(&self, campaign: Uuid) -> Result<u32, JobError> {
        // Between two failures up to an hour counts, the longest pause there is. A longer gap means that
        // the job did not run, and says nothing about the provider.
        let hopeless: Option<bool> = sqlx::query_scalar(
            "UPDATE notify.campaigns
                SET trouble_for = trouble_for + coalesce(least(now() - trouble_at, interval '1 hour'), '0'),
                    trouble_at = now()
              WHERE id = $1
          RETURNING trouble_for >= make_interval(days => $2)",
        )
        .bind(campaign)
        .bind(GIVE_UP_DAYS)
        .fetch_optional(self.db().pool())
        .await
        .map_err(job_db)?;
        if hopeless != Some(true) {
            return Ok(0);
        }
        let r = sqlx::query(
            "UPDATE notify.campaign_recipients
                SET status = 'failed', claim_run = NULL, updated_at = now()
              WHERE campaign_id = $1 AND status IN ('pending', 'claimed')",
        )
        .bind(campaign)
        .execute(self.db().pool())
        .await
        .map_err(job_db)?;
        let n = u32::try_from(r.rows_affected()).unwrap_or(u32::MAX);
        tracing::error!(%campaign, failed = n, "campaign given up: the provider took nothing for days");
        Ok(n)
    }

    /// The provider took a message.
    pub(crate) async fn trouble_over(&self, campaign: Uuid) -> Result<(), JobError> {
        sqlx::query(
            "UPDATE notify.campaigns
                SET trouble_at = NULL, trouble_for = '0', uncertain_count = 0, paused_until = NULL
              WHERE id = $1 AND trouble_at IS NOT NULL",
        )
        .bind(campaign)
        .execute(self.db().pool())
        .await
        .map_err(job_db)?;
        Ok(())
    }

    /// Holds the campaign back after a message without an answer: `first`, then twice as long each
    /// time, an hour at most. Without it every run would cost one more recipient the mail.
    pub(crate) async fn pause(&self, campaign: Uuid, first: Duration) -> Result<(), JobError> {
        let secs: Option<f64> = sqlx::query_scalar(
            "UPDATE notify.campaigns
                SET uncertain_count = uncertain_count + 1,
                    paused_until = now() + make_interval(secs =>
                        least($2::float8 * power(2, least(uncertain_count, 20)), 3600))
              WHERE id = $1
          RETURNING extract(epoch FROM paused_until - now())::float8",
        )
        .bind(campaign)
        .bind(first.as_secs_f64())
        .fetch_optional(self.db().pool())
        .await
        .map_err(job_db)?;
        tracing::warn!(%campaign, pause_secs = secs, "campaign mail got no answer; it may have arrived");
        Ok(())
    }
}
