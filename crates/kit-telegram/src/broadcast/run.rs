//! The send loop of one broadcast job run.
//!
//! **Concurrency.** Up to [`SEND_CONCURRENCY`] sends are on the way at once, all paced by the one
//! [`RateLimiter`]: one at a time, the latency of a call and not the limiter set the speed. A 429
//! holds every sender for the `retry_after` Telegram asked, also those of the job that takes over.
//!
//! **No second copy after a crash.** A recipient is claimed (`attempted_at` set, still `pending`)
//! before the call. A run that finds claims of a dead run records them as `failed` with
//! [`INTERRUPTED`]: they may or may not have arrived, and are not sent again. A call that ended
//! with a transient error releases its claim and is repeated (after a lost answer Telegram may
//! already have delivered it; there is no way to ask). An answer that says yes but cannot be read is
//! not repeated: the recipient is `failed` with the code `bad_response`, and the run stops.
//!
//! **Temporary failures.** A call is repeated within the run after the [`TRANSIENT_PAUSES`]. A
//! recipient that still fails is left for later if others got through meanwhile; if nobody did,
//! or the circuit is open, the run stops. A run that stops after getting somewhere hands over to a
//! new job, so attempts and backoff count only runs that achieved nothing; otherwise the job is
//! retried.
//!
//! **Stopping.** No recipient is claimed once the broadcast is `stopped`, and a look at its status
//! every [`STOP_POLL`] also ends the senders that are waiting (for the limiter, a 429 or a repeat).
//! Calls already on the way finish and are recorded; the job then ends successfully.

use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;

use kit_db::{Db, Redacted, Uuid};
use kit_jobs::{CancellationToken, JobCtx, JobError};
use serde_json::Value;
use sqlx::{FromRow, PgPool};
use tokio::time::{Instant, sleep, sleep_until};

use super::{RateLimiter, send_job};
use crate::client::{BotClient, SendMessage, TelegramError};
use crate::core::types::{InlineKeyboardMarkup, ParseMode, ReplyMarkup};

/// Sends on the way at once. At 25 a second this covers calls of up to 0.3 s without the latency
/// slowing the broadcast, and is small next to what a crash or a shutdown has to account for.
pub const SEND_CONCURRENCY: usize = 8;
/// `error_code` of a recipient whose send was cut off by the death of its run.
const INTERRUPTED: &str = "interrupted";
/// Pauses before the repeats of a call that failed for a temporary reason.
const TRANSIENT_PAUSES: [Duration; 3] = [
    Duration::from_millis(200),
    Duration::from_millis(800),
    Duration::from_secs(2),
];
const BATCH: i64 = 50;
/// How often a run looks whether its broadcast was stopped.
pub const STOP_POLL: Duration = Duration::from_millis(500);
/// How often one recipient may be answered with 429 before the run gives up.
const MAX_RATE_WAITS: u32 = 5;
/// Longest single wait for a Telegram `retry_after`.
const MAX_RATE_WAIT: Duration = Duration::from_secs(3600);
/// How long the job that takes over waits after temporary failures.
const FOLLOW_UP_DELAY: Duration = Duration::from_secs(2);
/// The same after the circuit refused a call: its cool-down.
const CIRCUIT_FOLLOW_UP_DELAY: Duration = Duration::from_secs(30);

#[derive(FromRow)]
struct Row {
    status: String,
    text: String,
    parse_mode: Option<String>,
    reply_markup: Option<Value>,
}

/// Why a run ended before its last recipient.
enum Stop {
    Shutdown,
    /// The broadcast was stopped.
    Stopped,
    /// Telegram failed: the error's short code.
    Telegram(String),
    CircuitOpen,
    Unauthorized,
    Db(sqlx::Error),
}

impl Stop {
    fn telegram(e: &TelegramError) -> Self {
        match e {
            TelegramError::CircuitOpen => Self::CircuitOpen,
            e => Self::Telegram(e.code()),
        }
    }

    fn follow_up_delay(&self) -> Duration {
        match self {
            Self::Shutdown | Self::Stopped => Duration::ZERO,
            Self::CircuitOpen => CIRCUIT_FOLLOW_UP_DELAY,
            _ => FOLLOW_UP_DELAY,
        }
    }

    fn into_error(self) -> JobError {
        match self {
            // Never asked for: a stopped broadcast ends its job successfully.
            Self::Stopped => JobError::fatal("broadcast stopped"),
            Self::Shutdown => JobError::retry("shutting down"),
            Self::Telegram(code) => JobError::retry(format!("telegram {code}")),
            // The host gives the attempt of such a run back; it knows it by this code.
            Self::CircuitOpen => {
                JobError::retry(format!("telegram {}", TelegramError::CircuitOpen.code()))
            }
            Self::Unauthorized => JobError::fatal("bot token rejected"),
            Self::Db(e) => e.into(),
        }
    }
}

/// What the senders of one run share.
struct Run<'a> {
    pool: &'a PgPool,
    client: &'a BotClient,
    limiter: &'a RateLimiter,
    shutdown: &'a CancellationToken,
    id: Uuid,
    text: String,
    parse_mode: Option<ParseMode>,
    markup: Option<InlineKeyboardMarkup>,
    queue: Mutex<VecDeque<i64>>,
    /// Recipients Telegram gave this run an answer about.
    recorded: AtomicU64,
    /// No call starts before this (Telegram's `retry_after`).
    hold: Mutex<Instant>,
    stop: Mutex<Option<Stop>>,
    /// Cancelled with `stop`, so that a waiting sender leaves at once.
    stopping: CancellationToken,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // Every value behind these locks is whole after any step, so a poisoned one is still good.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Run<'_> {
    fn halt(&self, why: Stop) {
        lock(&self.stop).get_or_insert(why);
        self.stopping.cancel();
    }

    fn halted(&self) -> bool {
        if self.shutdown.is_cancelled() {
            self.halt(Stop::Shutdown);
        }
        self.stopping.is_cancelled()
    }

    /// Sleeps unless the run is stopped first; `false` then.
    async fn wait(&self, sleeping: impl Future<Output = ()>) -> bool {
        tokio::select! {
            () = self.shutdown.cancelled() => self.halt(Stop::Shutdown),
            () = self.stopping.cancelled() => {}
            () = sleeping => {}
        }
        !self.halted()
    }

    /// Waits for the 429 hold and a slot of the limiter; `false` when the run is stopped.
    async fn turn(&self) -> bool {
        loop {
            let hold = *lock(&self.hold);
            if !self.wait(sleep_until(hold)).await {
                return false;
            }
            if !self.wait(self.limiter.acquire()).await {
                return false;
            }
            // A 429 may have arrived while this sender waited for its slot.
            if *lock(&self.hold) <= Instant::now() {
                return !self.halted();
            }
        }
    }

    async fn sender(&self) {
        while !self.halted() {
            let Some(chat_id) = lock(&self.queue).pop_front() else {
                return;
            };
            if let Err(e) = self.deliver(chat_id).await {
                self.halt(Stop::Db(e));
            }
        }
    }

    /// Sends to one recipient and records the result, or leaves it `pending` and unclaimed.
    async fn deliver(&self, chat_id: i64) -> Result<(), sqlx::Error> {
        let claimed = sqlx::query(
            "UPDATE tg.broadcast_recipients SET attempted_at = now()
              WHERE broadcast_id = $1 AND chat_id = $2 AND status = 'pending'
                AND attempted_at IS NULL
                AND NOT EXISTS (SELECT 1 FROM tg.broadcasts WHERE id = $1 AND status = 'stopped')",
        )
        .bind(self.id)
        .bind(chat_id)
        .execute(self.pool)
        .await?
        .rows_affected();
        if claimed == 0 {
            if is_stopped(self.pool, self.id).await? {
                self.halt(Stop::Stopped);
            }
            return Ok(());
        }
        let mut msg = SendMessage::new(chat_id, self.text.clone());
        msg.parse_mode = self.parse_mode;
        msg.reply_markup = self.markup.clone().map(ReplyMarkup::Inline);
        let (mut waits, mut repeats) = (0, 0);
        // Set at the first temporary failure: how far the run had got by then.
        let mut failed_at = None;
        loop {
            if !self.turn().await {
                break;
            }
            match self.client.send_for_id(&msg).await {
                Ok(m) => {
                    return self.settle(chat_id, "sent", None, Some(m.message_id)).await;
                }
                Err(TelegramError::Forbidden) => {
                    return self
                        .settle(chat_id, "blocked", Some("403".to_owned()), None)
                        .await;
                }
                Err(TelegramError::Unauthorized) => {
                    self.halt(Stop::Unauthorized);
                    break;
                }
                // A 429 the client did not wait out (a long `retry_after`) is waited here, by
                // every sender, as Telegram asks.
                Err(TelegramError::RateLimited { retry_after }) if waits < MAX_RATE_WAITS => {
                    waits += 1;
                    tracing::warn!(broadcast = %self.id, retry_after, "broadcast rate limited");
                    let until =
                        Instant::now() + Duration::from_secs(retry_after).min(MAX_RATE_WAIT);
                    let mut hold = lock(&self.hold);
                    *hold = (*hold).max(until);
                }
                Err(e @ (TelegramError::RateLimited { .. } | TelegramError::CircuitOpen)) => {
                    self.halt(Stop::telegram(&e));
                    break;
                }
                // It may have arrived. The next ones would fare the same, so they wait for a later run,
                // and it does not count as getting somewhere.
                Err(e @ TelegramError::BadResponse) => {
                    self.record(chat_id, "failed", Some(e.code()), None).await?;
                    self.halt(Stop::telegram(&e));
                    return Ok(());
                }
                Err(e) if e.is_transient() => {
                    let before =
                        *failed_at.get_or_insert_with(|| self.recorded.load(Ordering::SeqCst));
                    if let Some(pause) = TRANSIENT_PAUSES.get(repeats) {
                        repeats += 1;
                        if !self.wait(sleep(*pause)).await {
                            break;
                        }
                    } else {
                        tracing::warn!(broadcast = %self.id, code = %e.code(), "broadcast send put off");
                        // Nobody got through since: it is Telegram, not this recipient.
                        if self.recorded.load(Ordering::SeqCst) == before {
                            self.halt(Stop::telegram(&e));
                        }
                        break;
                    }
                }
                Err(e) => {
                    return self.settle(chat_id, "failed", Some(e.code()), None).await;
                }
            }
        }
        sqlx::query(
            "UPDATE tg.broadcast_recipients SET attempted_at = NULL
              WHERE broadcast_id = $1 AND chat_id = $2 AND status = 'pending'",
        )
        .bind(self.id)
        .bind(chat_id)
        .execute(self.pool)
        .await?;
        Ok(())
    }

    async fn record(
        &self,
        chat_id: i64,
        status: &str,
        code: Option<String>,
        message_id: Option<i64>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE tg.broadcast_recipients
                SET status = $3, error_code = $4, message_id = $5, attempted_at = now()
              WHERE broadcast_id = $1 AND chat_id = $2",
        )
        .bind(self.id)
        .bind(chat_id)
        .bind(status)
        .bind(code)
        .bind(message_id)
        .execute(self.pool)
        .await?;
        Ok(())
    }

    /// [`Run::record`] of an answer that shows Telegram works.
    async fn settle(
        &self,
        chat_id: i64,
        status: &str,
        code: Option<String>,
        message_id: Option<i64>,
    ) -> Result<(), sqlx::Error> {
        self.record(chat_id, status, code, message_id).await?;
        self.recorded.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// Halts the run once its broadcast is stopped. Never returns: it runs beside [`Run::pass`]
    /// and is dropped with it.
    async fn watch(&self) {
        while !self.stopping.is_cancelled() {
            sleep(STOP_POLL).await;
            match is_stopped(self.pool, self.id).await {
                Ok(true) => self.halt(Stop::Stopped),
                Ok(false) => {}
                // The senders meet the same database and report it.
                Err(e) => {
                    tracing::warn!(broadcast = %self.id, error = %Redacted(&e), "stop check failed")
                }
            }
        }
        std::future::pending::<()>().await;
    }

    /// One pass over the pending recipients. Those put off stay `pending` behind the cursor.
    async fn pass(&self) -> Result<(), sqlx::Error> {
        let mut after = i64::MIN;
        while !self.halted() {
            let batch: Vec<i64> = sqlx::query_scalar(
                "SELECT chat_id FROM tg.broadcast_recipients
                  WHERE broadcast_id = $1 AND status = 'pending' AND chat_id > $2
                  ORDER BY chat_id LIMIT $3",
            )
            .bind(self.id)
            .bind(after)
            .bind(BATCH)
            .fetch_all(self.pool)
            .await?;
            let Some(last) = batch.last() else {
                break;
            };
            after = *last;
            lock(&self.queue).extend(batch);
            join_all((0..SEND_CONCURRENCY).map(|_| self.sender())).await;
        }
        Ok(())
    }
}

async fn is_stopped(pool: &PgPool, id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM tg.broadcasts WHERE id = $1 AND status = 'stopped')",
    )
    .bind(id)
    .fetch_one(pool)
    .await
}

/// Runs the futures together on this task until all are done. They borrow the run, so they
/// cannot be spawned.
async fn join_all<F: Future<Output = ()>>(futures: impl Iterator<Item = F>) {
    let mut running: Vec<Pin<Box<F>>> = futures.map(Box::pin).collect();
    poll_fn(|cx| {
        running.retain_mut(|f| f.as_mut().poll(cx).is_pending());
        if running.is_empty() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

/// Sends the broadcast to its `pending` recipients (the module documentation says how). `Ok`
/// means every recipient has a result or the broadcast was stopped. An error asks for another run; a
/// rejected bot token is fatal. A job calls [`broadcast_job`](super::broadcast_job), which can also hand
/// over to a new one.
pub async fn run_broadcast(
    db: &Db,
    client: &BotClient,
    limiter: &RateLimiter,
    id: Uuid,
    shutdown: &CancellationToken,
) -> Result<(), JobError> {
    send(db, client, limiter, id, shutdown, None).await
}

/// [`run_broadcast`] as the job `job`, which ends `Ok` also when a new one has taken over.
pub(super) async fn send(
    db: &Db,
    client: &BotClient,
    limiter: &RateLimiter,
    id: Uuid,
    shutdown: &CancellationToken,
    job: Option<&JobCtx>,
) -> Result<(), JobError> {
    let pool = db.pool();
    // A 429 is waited out here, by every sender and with an eye on a stop, not inside one call.
    let client = &client.clone().with_max_retry_wait(Duration::ZERO);
    let row: Option<Row> = sqlx::query_as(
        "SELECT status, text, parse_mode, reply_markup FROM tg.broadcasts WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Err(JobError::fatal("broadcast not found"));
    };
    sqlx::query("UPDATE tg.broadcasts SET status = 'running' WHERE id = $1 AND status = 'queued'")
        .bind(id)
        .execute(pool)
        .await?;
    let cut_off = sqlx::query(
        "UPDATE tg.broadcast_recipients SET status = 'failed', error_code = $2
          WHERE broadcast_id = $1 AND status = 'pending' AND attempted_at IS NOT NULL",
    )
    .bind(id)
    .bind(INTERRUPTED)
    .execute(pool)
    .await?
    .rows_affected();
    if cut_off > 0 {
        tracing::warn!(broadcast = %id, count = cut_off, "broadcast sends cut off by a dead run");
    }
    if row.status == "stopped" {
        return Ok(());
    }

    let run = Run {
        pool,
        client,
        limiter,
        shutdown,
        id,
        text: row.text,
        parse_mode: match row.parse_mode.as_deref() {
            Some("HTML") => Some(ParseMode::Html),
            Some("MarkdownV2") => Some(ParseMode::MarkdownV2),
            _ => None,
        },
        markup: row
            .reply_markup
            .and_then(|v| serde_json::from_value(v).ok()),
        queue: Mutex::default(),
        recorded: AtomicU64::new(0),
        hold: Mutex::new(Instant::now()),
        stop: Mutex::default(),
        stopping: CancellationToken::new(),
    };
    let passed = tokio::select! {
        passed = run.pass() => passed,
        () = run.watch() => Ok(()),
    };
    if let Err(e) = passed {
        run.halt(Stop::Db(e));
    }
    let stop = lock(&run.stop).take();
    let why = match stop {
        Some(why) => why,
        None => {
            let done = sqlx::query(
                "UPDATE tg.broadcasts SET status = 'done', finished_at = now()
                  WHERE id = $1 AND status <> 'stopped' AND NOT EXISTS (
                        SELECT 1 FROM tg.broadcast_recipients
                         WHERE broadcast_id = $1 AND status = 'pending')",
            )
            .bind(id)
            .execute(pool)
            .await?;
            if done.rows_affected() > 0 || is_stopped(pool, id).await? {
                return Ok(());
            }
            // Recipients were put off.
            Stop::Telegram("unavailable".to_owned())
        }
    };
    // Whatever else ended the run, a broadcast stopped meanwhile needs no retry.
    if matches!(why, Stop::Stopped) || is_stopped(pool, id).await? {
        tracing::info!(broadcast = %id, "broadcast stopped");
        return Ok(());
    }
    let Some(job) = job
        .filter(|_| !matches!(why, Stop::Unauthorized) && run.recorded.load(Ordering::SeqCst) > 0)
    else {
        return Err(why.into_error());
    };
    // A 429 still holds for the next run, which starts without knowing of it.
    let held = lock(&run.hold).saturating_duration_since(Instant::now());
    let rest = send_job(id).delay(why.follow_up_delay().max(held));
    match kit_jobs::hand_over(job, rest).await {
        Ok(true) => {
            tracing::info!(broadcast = %id, "broadcast continues in a new job");
            Ok(())
        }
        Ok(false) => Err(why.into_error()),
        Err(e) => Err(e.into()),
    }
}
