//! Broadcast primitive: send one message to many chats, rate limited, resumable (kit-jobs).
//!
//! `create` stores the broadcast and its recipients and enqueues the job in one transaction.
//! The job goes to [`BULK_QUEUE`]: it holds its worker slot until the last recipient, so it must
//! not share slots with short jobs.
//! The job sends to `pending` recipients in `chat_id` order and records every result, so a
//! retried or restarted job continues where it stopped; how it sends, and what it does when
//! Telegram fails, is in [`run_broadcast`]. [`Broadcasts::stop`] ends one for good. Message text
//! is stored in `tg.broadcasts` and never logged.

mod run;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use kit_db::{Db, Uuid};
use kit_jobs::{Job, JobCtx, JobError, Worker};
use serde_json::{Value, json};
use sqlx::{FromRow, PgConnection};

pub use run::{SEND_CONCURRENCY, STOP_POLL, run_broadcast};

use crate::client::BotClient;
use crate::core::types::{InlineKeyboardMarkup, ParseMode};

/// Job kind of a broadcast send; the dedupe key `tg.broadcast:{id}` keeps one job per broadcast.
pub const BROADCAST_JOB: &str = "tg.broadcast";
/// The kit-jobs queue of long sends (a broadcast, and whatever else a host paces like one). A
/// worker claims only the queues it is given (`Worker::queues`), so the host must run one for this.
pub const BULK_QUEUE: &str = "bulk";
/// Telegram allows about 30 messages per second overall; stay below it.
pub const DEFAULT_RATE_PER_SEC: u32 = 25;
/// Finished broadcasts (and their recipients) are kept this long: a campaign reads its counters
/// from them until it is marked done, which a staff view does, so the window is generous.
pub const RETENTION_DAYS: i64 = 180;
/// Rows removed per statement by [`Broadcasts::prune`].
pub const PRUNE_BATCH: i64 = 5_000;
/// Statements per run (a backlog is cleared over several daily runs rather than in one go).
const PRUNE_MAX_BATCHES: u32 = 200;
const MAX_ATTEMPTS: i32 = 50;

/// Global send pacing: at most `rate` sends per second across all callers of one limiter.
pub struct RateLimiter {
    interval: Duration,
    next: tokio::sync::Mutex<Instant>,
}

impl RateLimiter {
    /// A limiter for `per_second` sends (0 is treated as 1).
    pub fn new(per_second: u32) -> Self {
        Self {
            interval: Duration::from_secs_f64(1.0 / f64::from(per_second.max(1))),
            next: tokio::sync::Mutex::new(Instant::now()),
        }
    }

    /// Waits for the next free slot. Callers queue on one lock, so the limit holds across tasks
    /// sharing the limiter (per process, not across processes).
    pub async fn acquire(&self) {
        let mut next = self.next.lock().await;
        let now = Instant::now();
        if *next > now {
            tokio::time::sleep(*next - now).await;
        }
        *next = (*next).max(now) + self.interval;
    }
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new(DEFAULT_RATE_PER_SEC)
    }
}

crate::core::debug_only! {
    BroadcastSpec { parse_mode, created_by }
}

/// What to send to every recipient.
#[derive(Clone)]
#[non_exhaustive]
pub struct BroadcastSpec {
    /// At most 4,096 characters after the markup is parsed (Telegram).
    pub text: String,
    /// How Telegram reads the text; plain when absent.
    pub parse_mode: Option<ParseMode>,
    /// The buttons under every copy.
    pub reply_markup: Option<InlineKeyboardMarkup>,
    /// Staff user who sent it; `None` for a system send.
    pub created_by: Option<Uuid>,
}

impl BroadcastSpec {
    /// Plain text without a keyboard, sent by the system.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            parse_mode: None,
            reply_markup: None,
            created_by: None,
        }
    }

    /// Interprets the text as Telegram HTML; every interpolated value must already be escaped.
    #[must_use]
    pub fn html(mut self) -> Self {
        self.parse_mode = Some(ParseMode::Html);
        self
    }

    /// Attaches an inline keyboard.
    #[must_use]
    pub fn markup(mut self, markup: InlineKeyboardMarkup) -> Self {
        self.reply_markup = Some(markup);
        self
    }

    /// The staff user who sends it.
    #[must_use]
    pub fn created_by(mut self, user: Uuid) -> Self {
        self.created_by = Some(user);
        self
    }
}

/// Progress of a broadcast. `status` is `queued`, `running`, `done` or `stopped`; the four
/// counters are recipients and add up to `total` (a stopped one keeps its `pending` recipients).
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct BroadcastStatus {
    /// Id of the broadcast.
    pub id: Uuid,
    /// `queued`, `running`, `done` or `stopped`.
    pub status: String,
    /// All recipients.
    pub total: i64,
    /// Not sent to yet.
    pub pending: i64,
    /// Telegram took the message.
    pub sent: i64,
    /// The person blocked the bot, or the bot was removed.
    pub blocked: i64,
    /// Refused for another reason, or cut off by a crash.
    pub failed: i64,
    /// When it was stored.
    pub created_at: DateTime<Utc>,
    /// Set when the last recipient was handled or the broadcast was stopped; retention counts
    /// from here.
    pub finished_at: Option<DateTime<Utc>>,
}

/// Outcome for one chat: `pending`, `sent`, `blocked` (403) or `failed` with Telegram's error code;
/// `message_id` is set only when sent.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct Recipient {
    /// The chat the message goes to.
    pub chat_id: i64,
    /// `pending`, `sent`, `blocked` or `failed`.
    pub status: String,
    /// [`TelegramError::code`](crate::TelegramError::code), or `interrupted` when the run died during the call.
    pub error_code: Option<String>,
    /// Id of the message in that chat.
    pub message_id: Option<i64>,
}

/// Storage of broadcasts (`tg.broadcasts`, `tg.broadcast_recipients`). Creating and starting are
/// transactional with the job queue, so a committed broadcast is never left without its job.
#[derive(Clone)]
pub struct Broadcasts {
    db: Db,
}

impl Broadcasts {
    /// Over the given database.
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Stores the broadcast (duplicate chat ids are sent once) and queues its job.
    pub async fn create(
        &self,
        spec: &BroadcastSpec,
        chat_ids: &[i64],
    ) -> Result<Uuid, sqlx::Error> {
        let mut tx = self.db.pool().begin().await?;
        let id = insert_broadcast(&mut tx, spec).await?;
        insert_recipients(&mut tx, id, chat_ids).await?;
        enqueue_job(&mut tx, id).await?;
        tx.commit().await?;
        Ok(id)
    }

    /// Stores a broadcast with no recipients and no job: a large audience is added in chunks
    /// with [`Broadcasts::add_recipients`] and the send is queued with [`Broadcasts::start`].
    pub async fn begin(&self, spec: &BroadcastSpec) -> Result<Uuid, sqlx::Error> {
        let mut tx = self.db.pool().begin().await?;
        let id = insert_broadcast(&mut tx, spec).await?;
        tx.commit().await?;
        Ok(id)
    }

    /// Adds recipients (already present chat ids are kept); safe to repeat.
    pub async fn add_recipients(&self, id: Uuid, chat_ids: &[i64]) -> Result<(), sqlx::Error> {
        let mut tx = self.db.pool().begin().await?;
        insert_recipients(&mut tx, id, chat_ids).await?;
        tx.commit().await
    }

    /// Queues the send job of a broadcast made with [`Broadcasts::begin`]; safe to repeat. A job that gave up,
    /// because the token was rejected or Telegram did not answer for days, gets all its attempts again.
    pub async fn start(&self, id: Uuid) -> Result<(), sqlx::Error> {
        let mut tx = self.db.pool().begin().await?;
        self.start_on(&mut tx, id).await?;
        tx.commit().await
    }

    /// [`Broadcasts::start`] on the caller's connection, so that the job is queued with the
    /// caller's own changes or not at all.
    pub async fn start_on(&self, conn: &mut PgConnection, id: Uuid) -> Result<(), sqlx::Error> {
        enqueue_job(conn, id).await
    }

    /// Stops a `queued` or `running` broadcast for good, on the caller's connection (so it can
    /// commit with the caller's own changes); safe to repeat, and a `done` one stays `done`.
    /// The sender notices within [`STOP_POLL`]: sends already on the way finish and are
    /// recorded, everyone else stays `pending`. Its job, queued or still to be queued, ends
    /// successfully without sending.
    pub async fn stop(&self, conn: &mut PgConnection, id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE tg.broadcasts SET status = 'stopped', finished_at = now()
              WHERE id = $1 AND status IN ('queued', 'running')",
        )
        .bind(id)
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Deletes the recipients of broadcasts done or stopped more than [`RETENTION_DAYS`] ago, in
    /// batches of [`PRUNE_BATCH`], then those broadcasts and empty `queued` ones (a hand-over
    /// that never got recipients) of the same age. Returns the rows removed.
    pub async fn prune(&self) -> Result<u64, sqlx::Error> {
        self.prune_with(RETENTION_DAYS, PRUNE_BATCH).await
    }

    /// [`Broadcasts::prune`] with another retention in days and delete batch size; for tests.
    pub async fn prune_with(&self, days: i64, batch: i64) -> Result<u64, sqlx::Error> {
        let mut removed = 0;
        for _ in 0..PRUNE_MAX_BATCHES {
            let n = sqlx::query(
                "DELETE FROM tg.broadcast_recipients
                  WHERE (broadcast_id, chat_id) IN (
                        SELECT r.broadcast_id, r.chat_id FROM tg.broadcast_recipients r
                          JOIN tg.broadcasts b ON b.id = r.broadcast_id
                         WHERE b.status IN ('done', 'stopped')
                           AND b.finished_at < now() - make_interval(days => $1::int)
                         LIMIT $2)",
            )
            .bind(i32::try_from(days).unwrap_or(i32::MAX))
            .bind(batch)
            .execute(self.db.pool())
            .await?
            .rows_affected();
            removed += n;
            if i64::try_from(n).unwrap_or(i64::MAX) < batch {
                break;
            }
        }
        removed += sqlx::query(
            "DELETE FROM tg.broadcasts b
              WHERE ((b.status IN ('done', 'stopped') AND b.finished_at < now() - make_interval(days => $1::int))
                  OR (b.status = 'queued' AND b.created_at < now() - make_interval(days => $1::int)))
                AND NOT EXISTS (SELECT 1 FROM tg.broadcast_recipients r WHERE r.broadcast_id = b.id)",
        )
        .bind(i32::try_from(days).unwrap_or(i32::MAX))
        .execute(self.db.pool())
        .await?
        .rows_affected();
        Ok(removed)
    }

    /// The counters of a broadcast, computed from its recipients; `None` when there is no such
    /// broadcast (or it was pruned).
    pub async fn status(&self, id: Uuid) -> Result<Option<BroadcastStatus>, sqlx::Error> {
        sqlx::query_as(
            "SELECT b.id, b.status, b.created_at, b.finished_at,
                    count(r.*) AS total,
                    count(*) FILTER (WHERE r.status = 'pending') AS pending,
                    count(*) FILTER (WHERE r.status = 'sent') AS sent,
                    count(*) FILTER (WHERE r.status = 'blocked') AS blocked,
                    count(*) FILTER (WHERE r.status = 'failed') AS failed
               FROM tg.broadcasts b
               LEFT JOIN tg.broadcast_recipients r ON r.broadcast_id = b.id
              WHERE b.id = $1 GROUP BY b.id",
        )
        .bind(id)
        .fetch_optional(self.db.pool())
        .await
    }

    /// Every recipient with its outcome, by chat id. Unpaged: meant for tests and small sends.
    pub async fn recipients(&self, id: Uuid) -> Result<Vec<Recipient>, sqlx::Error> {
        sqlx::query_as(
            "SELECT chat_id, status, error_code, message_id FROM tg.broadcast_recipients
              WHERE broadcast_id = $1 ORDER BY chat_id",
        )
        .bind(id)
        .fetch_all(self.db.pool())
        .await
    }
}

async fn insert_broadcast(
    tx: &mut sqlx::PgConnection,
    spec: &BroadcastSpec,
) -> Result<Uuid, sqlx::Error> {
    let id = kit_db::new_id();
    let parse_mode = match spec.parse_mode {
        Some(ParseMode::Html) => Some("HTML"),
        Some(ParseMode::MarkdownV2) => Some("MarkdownV2"),
        None => None,
    };
    let markup = spec
        .reply_markup
        .as_ref()
        .and_then(|m| serde_json::to_value(m).ok());
    sqlx::query(
        "INSERT INTO tg.broadcasts (id, text, parse_mode, reply_markup, created_by)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(&spec.text)
    .bind(parse_mode)
    .bind(markup)
    .bind(spec.created_by)
    .execute(tx)
    .await?;
    Ok(id)
}

async fn insert_recipients(
    tx: &mut sqlx::PgConnection,
    id: Uuid,
    chat_ids: &[i64],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO tg.broadcast_recipients (broadcast_id, chat_id)
         SELECT $1, c FROM unnest($2::bigint[]) AS c ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(chat_ids)
    .execute(tx)
    .await?;
    Ok(())
}

/// The send job of a broadcast. One dedupe key per broadcast: at most one job can send it.
fn send_job(id: Uuid) -> Job {
    Job::new(BROADCAST_JOB, json!({ "broadcast_id": id }))
        .queue(BULK_QUEUE)
        .max_attempts(MAX_ATTEMPTS)
        .dedupe_key(dedupe_key(id))
}

fn dedupe_key(id: Uuid) -> String {
    format!("{BROADCAST_JOB}:{id}")
}

async fn enqueue_job(tx: &mut sqlx::PgConnection, id: Uuid) -> Result<(), sqlx::Error> {
    if kit_jobs::enqueue(&mut *tx, send_job(id)).await?.is_none() {
        kit_jobs::requeue_dead_key(tx, &dedupe_key(id), MAX_ATTEMPTS).await?;
    }
    Ok(())
}

/// The handler of one [`BROADCAST_JOB`], for a caller that registers it itself (to count the
/// runs, for example).
pub async fn broadcast_job(
    db: &Db,
    client: &BotClient,
    limiter: &RateLimiter,
    ctx: &JobCtx,
    payload: &Value,
) -> Result<(), JobError> {
    let id = payload
        .get("broadcast_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| JobError::fatal("bad broadcast payload"))?;
    run::send(db, client, limiter, id, &ctx.shutdown, Some(ctx)).await
}

/// Registers the broadcast job handler on a worker, which must claim [`BULK_QUEUE`].
pub fn register(worker: Worker, db: Db, client: BotClient, limiter: Arc<RateLimiter>) -> Worker {
    worker.register(BROADCAST_JOB, move |ctx: JobCtx, payload: Value| {
        let (db, client, limiter) = (db.clone(), client.clone(), limiter.clone());
        async move { broadcast_job(&db, &client, &limiter, &ctx, &payload).await }
    })
}
