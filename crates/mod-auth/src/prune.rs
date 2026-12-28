//! Housekeeping: rows that no request can use any more, some of which hold personal data.

use chrono::{DateTime, Utc};
use kit_db::sqlx::{self, AssertSqlSafe};
use kit_db::{Batches, Uuid};

use crate::Auth;

/// Rows one statement deletes: short locks, small transactions.
const BATCH: u32 = 1000;
/// Statements per table and run, so one run ends even after years without one.
const MAX_BATCHES: u32 = 500;

/// How many rows [`prune`] deleted, by what they were.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pruned {
    /// One-time codes that expired more than a day ago.
    pub otp_codes: u64,
    /// Telegram sign-ins that expired more than a day ago.
    pub telegram_logins: u64,
    /// Google sign-ins that expired more than a day ago.
    pub google_logins: u64,
    /// Staff sign-ins that stopped after the password step, expired more than a day ago.
    pub staff_challenges: u64,
    /// Member sign-ins that stopped after the password step, expired more than a day ago.
    pub member_challenges: u64,
    /// Requests for a new member password that expired more than a day ago.
    pub member_password_resets: u64,
    /// Trusted devices of members whose trust ended more than a day ago.
    pub member_devices: u64,
    /// Passkey ceremonies that expired more than a day ago.
    pub passkey_ceremonies: u64,
    /// Sessions that expired more than 90 days ago. The latest session of every user stays: the
    /// user lists show it as "last seen".
    pub sessions: u64,
    /// Rate-limit counters whose window started more than 7 days ago.
    pub rate_limits: u64,
    /// Contact-change notices nobody handled for 30 days. The address is erased, the row stays.
    pub notice_addresses: u64,
}

/// Deletes the dead rows of this module. Schedule it once an hour (with `kit_jobs`, for example): once a
/// day is enough below 500,000 new rate-limit counters or codes a day, what one run deletes. It is safe to
/// run at any time, twice at once, and next to live traffic.
///
/// It works in batches of 1,000 rows, each its own transaction, and deletes at most 500
/// batches per table and run; what is left waits for the next run. Of the sessions it also reads, once
/// per run and in the same steps, the last expired one of every user who stayed away: that one is kept. A host whose own [`rate_limit_hit`] windows are
/// longer than 7 days must not schedule this, or those windows restart early.
///
/// [`rate_limit_hit`]: crate::rate_limit_hit
///
/// # Errors
/// A database error. The batches before it stay deleted; running again continues.
pub async fn prune(auth: &Auth) -> Result<Pruned, sqlx::Error> {
    let day = "expires_at < now() - interval '1 day'";
    Ok(Pruned {
        otp_codes: delete(auth, "auth.otp_challenges", day).await?,
        telegram_logins: delete(auth, "auth.telegram_logins", day).await?,
        google_logins: delete(auth, "auth.google_logins", day).await?,
        staff_challenges: delete(auth, "auth.staff_challenges", day).await?,
        member_challenges: delete(auth, "auth.member_challenges", day).await?,
        member_password_resets: delete(auth, "auth.member_password_resets", day).await?,
        member_devices: delete(auth, "auth.member_devices", day).await?,
        passkey_ceremonies: delete(auth, "auth.webauthn_challenges", day).await?,
        rate_limits: delete(
            auth,
            "auth.rate_limits",
            "window_start < now() - interval '7 days'",
        )
        .await?,
        notice_addresses: batches(
            auth,
            "UPDATE auth.contact_notices SET email = NULL, done_at = COALESCE(done_at, now())
              WHERE ctid = ANY (ARRAY(
                SELECT ctid FROM auth.contact_notices
                 WHERE email IS NOT NULL AND created_at < now() - interval '30 days'
                 LIMIT $1 FOR UPDATE SKIP LOCKED))",
        )
        .await?,
        // Last: it reads the most, and nothing after it should wait for that.
        sessions: sessions(auth).await?,
    })
}

/// Deletes the dead sessions, except the latest of each kind (customer, staff) of every user. The kept ones stay in the range for
/// ever, so the pages walk over them once instead of every batch starting at the oldest again. A page
/// is only read; nothing but the rows to delete is locked or written, and a row somebody else holds
/// (an account erasure deletes them all) is left for the next run.
async fn sessions(auth: &Auth) -> Result<u64, sqlx::Error> {
    let mut after = (DateTime::<Utc>::UNIX_EPOCH, Uuid::nil());
    let mut total = 0;
    while total < u64::from(MAX_BATCHES) * u64::from(BATCH) {
        let (read, deleted, at, id): (i64, i64, Option<DateTime<Utc>>, Option<Uuid>) =
            sqlx::query_as(
                "WITH page AS (
                   SELECT id, user_id, kind, last_seen_at, expires_at FROM auth.sessions
                    WHERE expires_at < now() - interval '90 days' AND (expires_at, id) > ($1, $2)
                    ORDER BY expires_at, id LIMIT $3),
                 dead AS (
                   SELECT s.id FROM auth.sessions s JOIN page p ON p.id = s.id
                    WHERE EXISTS (SELECT 1 FROM auth.sessions n
                                   WHERE n.user_id = p.user_id AND n.kind = p.kind
                                     AND n.last_seen_at > p.last_seen_at)
                      FOR UPDATE OF s SKIP LOCKED),
                 gone AS (
                   DELETE FROM auth.sessions WHERE id IN (SELECT id FROM dead) RETURNING id),
                 last AS (SELECT expires_at, id FROM page ORDER BY expires_at DESC, id DESC LIMIT 1)
                 SELECT (SELECT count(*) FROM page), (SELECT count(*) FROM gone),
                        (SELECT expires_at FROM last), (SELECT id FROM last)",
            )
            .bind(after.0)
            .bind(after.1)
            .bind(i64::from(BATCH))
            .fetch_one(auth.db().pool())
            .await?;
        total += deleted.unsigned_abs();
        match (at, id) {
            (Some(at), Some(id)) if read == i64::from(BATCH) => after = (at, id),
            _ => break,
        }
    }
    Ok(total)
}

/// Deletes the rows of `table` (`t` in the condition) that meet `dead`. Both are constants of this
/// file.
async fn delete(auth: &Auth, table: &'static str, dead: &'static str) -> Result<u64, sqlx::Error> {
    batches(
        auth,
        &format!(
            "DELETE FROM {table} WHERE ctid = ANY (ARRAY(
                SELECT t.ctid FROM {table} t WHERE {dead} LIMIT $1 FOR UPDATE SKIP LOCKED))"
        ),
    )
    .await
}

async fn batches(auth: &Auth, sql: &str) -> Result<u64, sqlx::Error> {
    let done = Batches::new(BATCH, MAX_BATCHES)
        .run(|limit| {
            let step = sqlx::query(AssertSqlSafe(sql.to_owned()))
                .bind(limit)
                .execute(auth.db().pool());
            async { Ok::<_, sqlx::Error>(step.await?.rows_affected()) }
        })
        .await?;
    Ok(done.rows)
}
