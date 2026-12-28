use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use croner::Cron;
use serde_json::Value;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::job::{Job, enqueue};

/// Pause before a tick that could not be enqueued is tried again.
const RETRY: chrono::Duration = chrono::Duration::seconds(2);
/// Missed ticks looked at one by one before jumping ahead.
const MAX_CATCH_UP: usize = 1_000;

/// A tick this late may have been enqueued, run and archived by another process meanwhile.
const LATE: chrono::Duration = chrono::Duration::minutes(1);

/// Longest sleep: after a clock step or a paused machine a tick is late by no more than this.
const MAX_SLEEP: Duration = Duration::from_secs(30);

/// Why a task could not be registered.
#[derive(Debug, thiserror::Error)]
pub enum ScheduleError {
    /// The cron expression did not parse, or no date ever matches it (30 February); holds the reason.
    #[error("invalid cron expression: {0}")]
    Cron(String),
    /// The interval is shorter than 1 ms, or so long that its next tick has no date.
    #[error("interval must be at least 1 millisecond and end within the supported years")]
    Interval,
}

enum Schedule {
    Cron(Box<Cron>),
    Every(Duration),
}

struct Task {
    kind: String,
    queue: String,
    payload: Value,
    max_attempts: i32,
    priority: i16,
    /// How long ago a missed tick may be and still run.
    catch_up: Option<Duration>,
    schedule: Schedule,
    /// Earlier tasks with the same kind.
    nth: usize,
}

impl Task {
    /// First scheduled instant strictly after `after`. Deterministic (wall-clock aligned) so every
    /// instance computes the same instants.
    fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match &self.schedule {
            Schedule::Cron(c) => c.find_next_occurrence(&after, false).ok(),
            Schedule::Every(d) => {
                let step = i64::try_from(d.as_millis()).ok()?.max(1);
                let next = after
                    .timestamp_millis()
                    .div_euclid(step)
                    .checked_add(1)?
                    .checked_mul(step)?;
                Utc.timestamp_millis_opt(next).single()
            }
        }
    }

    /// The tick that a process which starts at `now` has to make up for, if it is recent enough.
    fn missed_by(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let within = chrono::Duration::from_std(self.catch_up?).unwrap_or(chrono::Duration::MAX);
        let last = match &self.schedule {
            Schedule::Cron(c) => c.find_previous_occurrence(&now, true).ok()?,
            Schedule::Every(d) => {
                let step = i64::try_from(d.as_millis()).ok()?.max(1);
                let tick = now.timestamp_millis().div_euclid(step) * step;
                Utc.timestamp_millis_opt(tick).single()?
            }
        };
        (now - last <= within).then_some(last)
    }

    /// Whether the job of the tick `at` may be in the archive, which frees its key: worth a look for a task that catches up.
    fn may_be_archived(
        &self,
        at: DateTime<Utc>,
        now: DateTime<Utc>,
        wrong_until: Option<DateTime<Utc>>,
    ) -> bool {
        self.catch_up.is_some() && (now - at > LATE || Some(at) <= wrong_until)
    }

    /// The latest tick due by `now`, starting from the due tick `at`.
    fn latest_due(&self, at: DateTime<Utc>, now: DateTime<Utc>) -> DateTime<Utc> {
        let mut latest = at;
        for _ in 0..MAX_CATCH_UP {
            match self.next_after(latest) {
                Some(next) if next <= now => latest = next,
                _ => return latest,
            }
        }
        // Ticks this dense: the next one is as good as the last.
        self.next_after(now).unwrap_or(latest)
    }
}

/// The tick a task waits for.
struct Slot {
    at: DateTime<Utc>,
    /// When to act: `at`, or later after a failed enqueue.
    wake: DateTime<Utc>,
    /// An enqueue of this tick failed.
    retry: bool,
    /// From before the start, or planned again after the clock was set back: its job may be archived already.
    missed: bool,
}

impl Slot {
    fn new(at: DateTime<Utc>) -> Self {
        Self {
            at,
            wake: at,
            retry: false,
            missed: false,
        }
    }

    /// Where a process that starts at `now` begins.
    fn first(task: &Task, now: DateTime<Utc>) -> Option<Self> {
        if let Some(at) = task.missed_by(now) {
            return Some(Self {
                missed: true,
                ..Self::new(at)
            });
        }
        task.next_after(now).map(Self::new)
    }

    /// After the tick `at` was enqueued: the next one. If that took until later ticks were due, the latest of them, so
    /// that none of a rare task is lost and those of a frequent one come in no burst.
    fn after_success(task: &Task, at: DateTime<Utc>, now: DateTime<Utc>) -> Option<Self> {
        let next = task.next_after(at)?;
        Some(Self::new(task.latest_due(next, now)))
    }

    /// The same tick again after a pause, or as soon as the next tick replaces it.
    fn after_failure(task: &Task, at: DateTime<Utc>, missed: bool, now: DateTime<Utc>) -> Self {
        let again = now + RETRY;
        Self {
            at,
            wake: task.next_after(at).map_or(again, |next| next.min(again)),
            retry: true,
            missed,
        }
    }
}

/// Periodic task runner (replaces cron). Every instance of the server may run one; ticks are
/// deduplicated in the database via `dedupe_key = "sched:{kind}:{scheduled-unix-millis}"`. A second
/// task of the same kind adds its position among them (`:1`, `:2`, …), so register the tasks in
/// the same order everywhere.
///
/// Missed ticks (all instances down) are not back-filled, except the last one of a task with
/// [`Scheduler::catch_up`]. A tick whose enqueue fails (database unreachable) is tried again every
/// 2 seconds until it succeeds or the task's next tick is due, which then takes its place.
pub struct Scheduler {
    pool: PgPool,
    tasks: Vec<Task>,
}

impl Scheduler {
    /// A scheduler with no tasks. Ticks are enqueued on the default queue with the default attempt
    /// limit and priority, unless the methods for the task added last set others.
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            tasks: Vec::new(),
        }
    }

    /// Cron expression (5 fields, or 6 with leading seconds), evaluated in UTC. Enqueues job
    /// `kind` with an empty object payload.
    ///
    /// # Errors
    ///
    /// [`ScheduleError::Cron`] if `expr` does not parse or never fires.
    pub fn cron(self, kind: impl Into<String>, expr: &str) -> Result<Self, ScheduleError> {
        self.cron_with(kind, expr, Value::Object(serde_json::Map::new()))
    }

    /// [`Scheduler::cron`] with a payload given to every tick.
    ///
    /// # Errors
    ///
    /// [`ScheduleError::Cron`] if `expr` does not parse or never fires.
    pub fn cron_with(
        mut self,
        kind: impl Into<String>,
        expr: &str,
        payload: Value,
    ) -> Result<Self, ScheduleError> {
        let cron = croner::parser::CronParser::builder()
            .seconds(croner::parser::Seconds::Optional)
            .build()
            .parse(expr)
            .map_err(|e| ScheduleError::Cron(e.to_string()))?;
        let kind = kind.into();
        let task = Task {
            nth: self.tasks.iter().filter(|t| t.kind == kind).count(),
            kind,
            queue: crate::job::DEFAULT_QUEUE.to_owned(),
            payload,
            max_attempts: crate::job::DEFAULT_MAX_ATTEMPTS,
            priority: crate::job::DEFAULT_PRIORITY,
            catch_up: None,
            schedule: Schedule::Cron(Box::new(cron)),
        };
        if task.next_after(Utc::now()).is_none() {
            return Err(ScheduleError::Cron("no date ever matches".to_owned()));
        }
        self.tasks.push(task);
        Ok(self)
    }

    /// Fixed interval aligned to the Unix epoch (so all instances agree on tick times).
    ///
    /// # Errors
    ///
    /// [`ScheduleError::Interval`] if `interval` is shorter than 1 ms or too long to have a next tick.
    pub fn every(self, kind: impl Into<String>, interval: Duration) -> Result<Self, ScheduleError> {
        self.every_with(kind, interval, Value::Object(serde_json::Map::new()))
    }

    /// [`Scheduler::every`] with a payload given to every tick. Precision is whole milliseconds.
    ///
    /// # Errors
    ///
    /// [`ScheduleError::Interval`] if `interval` is shorter than 1 ms or too long to have a next tick.
    pub fn every_with(
        mut self,
        kind: impl Into<String>,
        interval: Duration,
        payload: Value,
    ) -> Result<Self, ScheduleError> {
        if interval.as_millis() == 0 {
            return Err(ScheduleError::Interval);
        }
        let kind = kind.into();
        let task = Task {
            nth: self.tasks.iter().filter(|t| t.kind == kind).count(),
            kind,
            queue: crate::job::DEFAULT_QUEUE.to_owned(),
            payload,
            max_attempts: crate::job::DEFAULT_MAX_ATTEMPTS,
            priority: crate::job::DEFAULT_PRIORITY,
            catch_up: None,
            schedule: Schedule::Every(interval),
        };
        if task.next_after(Utc::now()).is_none() {
            return Err(ScheduleError::Interval);
        }
        self.tasks.push(task);
        Ok(self)
    }

    /// Attempts for every tick of the task added last (at least 1); nothing without a task. A rare task
    /// needs more of them than the default: with the default backoff its 5 end after about a minute,
    /// 10 after 21 to 43 minutes, plus the time the attempts take.
    ///
    /// ```
    /// # fn tasks(pool: sqlx::PgPool) -> Result<kit_jobs::Scheduler, kit_jobs::ScheduleError> {
    /// let tasks = kit_jobs::Scheduler::new(pool)
    ///     .cron("report.daily", "0 4 * * *")?
    ///     .max_attempts(10);
    /// # Ok(tasks) }
    /// ```
    #[must_use]
    pub fn max_attempts(self, n: i32) -> Self {
        self.set_last(|task| task.max_attempts = n.max(1))
    }

    /// Queue for every tick of the task added last; nothing without a task.
    #[must_use]
    pub fn queue(self, queue: impl Into<String>) -> Self {
        self.set_last(|task| task.queue = queue.into())
    }

    /// [`Job::priority`] for every tick of the task added last; nothing without a task.
    #[must_use]
    pub fn priority(self, priority: i16) -> Self {
        self.set_last(|task| task.priority = priority)
    }

    /// Makes up for the last tick of the task added last if no process was there to enqueue it and it is no longer ago
    /// than `within`; nothing without a task. For a rare task: a daily one whose hour falls into a deployment would
    /// otherwise wait for the next day.
    ///
    /// [`Scheduler::run`] does it once, when it starts. It enqueues only that one tick, however many were missed, and not one
    /// whose job is there or in the archive. A task that is new makes up for a tick before its first start too, and so does
    /// one whose times have changed or that has another position among the tasks of its kind: its last tick by the new
    /// times is one that never ran. Work that must not be done twice checks that itself.
    ///
    /// ```
    /// # fn tasks(pool: sqlx::PgPool) -> Result<kit_jobs::Scheduler, kit_jobs::ScheduleError> {
    /// use std::time::Duration;
    ///
    /// let tasks = kit_jobs::Scheduler::new(pool)
    ///     .cron("report.daily", "0 4 * * *")?
    ///     .catch_up(Duration::from_secs(12 * 3600));
    /// # Ok(tasks) }
    /// ```
    #[must_use]
    pub fn catch_up(self, within: Duration) -> Self {
        self.set_last(|task| task.catch_up = Some(within))
    }

    fn set_last(mut self, change: impl FnOnce(&mut Task)) -> Self {
        if let Some(task) = self.tasks.last_mut() {
            change(task);
        }
        self
    }

    /// Enqueues the tick of every task registered for `kind` at `scheduled_at` (idempotent across
    /// instances). Returns the new job ids (`None` entries are ticks another instance already
    /// enqueued). Public for tests and manual catch-up. A tick whose job is archived is enqueued again, except for a
    /// task with [`Scheduler::catch_up`] and if the job was created no more than a day before `scheduled_at`.
    pub async fn fire(
        &self,
        kind: &str,
        scheduled_at: DateTime<Utc>,
    ) -> Result<Vec<Option<Uuid>>, sqlx::Error> {
        let mut out = Vec::new();
        for task in self.tasks.iter().filter(|t| t.kind == kind) {
            out.push(
                self.fire_task(task, scheduled_at, task.catch_up.is_some())
                    .await?,
            );
        }
        Ok(out)
    }

    async fn fire_task(
        &self,
        task: &Task,
        scheduled_at: DateTime<Utc>,
        may_be_archived: bool,
    ) -> Result<Option<Uuid>, sqlx::Error> {
        let tick = scheduled_at.timestamp_millis();
        let key = match task.nth {
            0 => format!("sched:{}:{tick}", task.kind),
            n => format!("sched:{}:{tick}:{n}", task.kind),
        };
        let job = Job::new(task.kind.clone(), task.payload.clone())
            .queue(task.queue.clone())
            .max_attempts(task.max_attempts)
            .priority(task.priority)
            .run_at(scheduled_at)
            .dedupe_key(key.clone());
        if !may_be_archived {
            return enqueue(&self.pool, job).await;
        }
        // An old tick may have run and be archived, which frees its key. Looked up after the insert: a job archived
        // before that is seen here, and one that is not archived yet still holds the key.
        let mut tx = self.pool.begin().await?;
        let Some(id) = enqueue(&mut *tx, job).await? else {
            return Ok(None);
        };
        let archived: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM kit_jobs.jobs_archive
                             WHERE kind = $1 AND created_at > $2 - interval '1 day' AND dedupe_key = $3)",
        )
        .bind(&task.kind)
        .bind(scheduled_at)
        .bind(&key)
        .fetch_one(&mut *tx)
        .await?;
        if archived {
            tx.rollback().await?;
            return Ok(None);
        }
        tx.commit().await?;
        Ok(Some(id))
    }

    /// Runs until cancelled: sleeps to each task's next tick and enqueues it.
    pub async fn run(self, cancel: CancellationToken) {
        let mut next: Vec<Option<Slot>> = self
            .tasks
            .iter()
            .map(|t| Slot::first(t, Utc::now()))
            .collect();
        let mut seen = Utc::now();
        // How far the clock had come when it was set back: the ticks until then may have run.
        let mut wrong_until = None;
        loop {
            let Some(due) = next.iter().flatten().map(|s| s.wake).min() else {
                cancel.cancelled().await;
                return;
            };
            let wait = pause(due, Utc::now());
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(wait) => {}
            }
            let now = Utc::now();
            if now < seen {
                tracing::warn!("the clock was set back; planning the ticks again");
                wrong_until = wrong_until.max(Some(seen));
                replan(&self.tasks, &mut next, now);
            }
            seen = now;
            for (task, slot) in self.tasks.iter().zip(next.iter_mut()) {
                let now = Utc::now();
                let (at, missed) = match slot {
                    Some(s) if s.wake <= now && s.retry => (task.latest_due(s.at, now), s.missed),
                    Some(s) if s.wake <= now => (s.at, s.missed),
                    _ => continue,
                };
                seen = seen.max(at);
                // A database that does not answer must not hold the shutdown up. A tick cut off here may
                // or may not be stored; the next process that asks for it finds out by its key.
                let fired = tokio::select! {
                    () = cancel.cancelled() => return,
                    fired = self.fire_task(task, at, missed || task.may_be_archived(at, now, wrong_until)) => fired,
                };
                match fired {
                    Ok(Some(id)) => {
                        tracing::debug!(kind = %task.kind, job = %id, "scheduled tick enqueued")
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::error!(kind = %task.kind, error = %kit_db::Redacted(&e), "scheduled tick failed; will retry");
                        *slot = Some(Slot::after_failure(task, at, missed, Utc::now()));
                        continue;
                    }
                }
                *slot = Slot::after_success(task, at, Utc::now());
                if slot.is_none() {
                    tracing::error!(kind = %task.kind, "schedule has no further tick; the task has ended");
                }
            }
        }
    }
}

/// After the clock was set back: ticks planned by the wrong time may be hours away. One that was
/// enqueued already does nothing the second time: its key is taken, or it is found in the archive if the task catches up.
fn replan(tasks: &[Task], slots: &mut [Option<Slot>], now: DateTime<Utc>) {
    for (task, slot) in tasks.iter().zip(slots) {
        let next = task.next_after(now);
        if next.is_some_and(|n| slot.as_ref().is_none_or(|s| n < s.at)) {
            *slot = next.map(Slot::new);
        }
    }
}

/// How long to sleep before looking at the clock again.
fn pause(due: DateTime<Utc>, now: DateTime<Utc>) -> Duration {
    (due - now)
        .to_std()
        .unwrap_or(Duration::ZERO)
        .min(MAX_SLEEP)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every(d: Duration) -> Task {
        Task {
            kind: "k".into(),
            queue: "q".into(),
            payload: Value::Null,
            max_attempts: 1,
            priority: 0,
            catch_up: None,
            schedule: Schedule::Every(d),
            nth: 0,
        }
    }

    #[test]
    fn a_failed_tick_is_kept_until_the_next_one_is_due() {
        let t = |s| Utc.timestamp_opt(s, 0).single().unwrap_or_default();
        let hourly = every(Duration::from_secs(3600));
        let s = Slot::after_failure(&hourly, t(3600), false, t(3610));
        assert_eq!((s.at, s.wake, s.retry), (t(3600), t(3612), true));
        assert_eq!(hourly.latest_due(s.at, s.wake), t(3600));
        // The next tick comes before the pause ends, and takes over.
        let s = Slot::after_failure(&hourly, t(3600), false, t(7199));
        assert_eq!(s.wake, t(7200));
        assert_eq!(hourly.latest_due(s.at, s.wake), t(7200));
        // Several missed: only the latest counts.
        assert_eq!(hourly.latest_due(t(3600), t(4 * 3600 + 5)), t(4 * 3600));
        // Too many to walk through: ahead instead of a burst.
        let dense = every(Duration::from_secs(1));
        assert_eq!(dense.latest_due(t(1), t(100_000)), t(100_001));
    }

    #[test]
    fn only_a_recent_missed_tick_is_made_up_for() {
        let t = |s| Utc.timestamp_opt(s, 0).single().unwrap_or_default();
        let mut hourly = every(Duration::from_secs(3600));
        assert_eq!(hourly.missed_by(t(7300)), None, "not asked for");
        hourly.catch_up = Some(Duration::from_secs(100));
        assert_eq!(hourly.missed_by(t(7200)), Some(t(7200)));
        assert_eq!(hourly.missed_by(t(7300)), Some(t(7200)));
        assert_eq!(hourly.missed_by(t(7301)), None);
        // Daily at 04:00.
        let mut daily = every(Duration::from_secs(1));
        daily.schedule = Schedule::Cron(Box::new("0 4 * * *".parse().unwrap()));
        daily.catch_up = Some(Duration::MAX);
        assert_eq!(daily.missed_by(t(3 * 3600)), Some(t(-20 * 3600)));
        assert_eq!(daily.missed_by(t(4 * 3600)), Some(t(4 * 3600)));
        assert_eq!(daily.missed_by(t(90_000)), Some(t(4 * 3600)));
    }

    #[test]
    fn a_late_tick_or_one_planned_again_is_looked_up_in_the_archive() {
        let t = |s| Utc.timestamp_opt(s, 0).single().unwrap_or_default();
        let mut hourly = every(Duration::from_secs(3600));
        assert!(
            !hourly.may_be_archived(t(3600), t(7000), Some(t(3600))),
            "it does not catch up"
        );
        let mut slots = [Some(Slot::new(t(36_000)))];
        replan(std::slice::from_ref(&hourly), &mut slots, t(100));
        assert_eq!(slots[0].as_ref().map(|s| s.at), Some(t(3600)));
        hourly.catch_up = Some(Duration::from_secs(100));
        assert!(!hourly.may_be_archived(t(3600), t(3630), None));
        assert!(hourly.may_be_archived(t(3600), t(3661), None));
        // The clock had come to three hours when it was set back: each tick until then may have run.
        let wrong_until = Some(t(10_800));
        for (at, archived) in [(3600, true), (7200, true), (10_800, true), (14_400, false)] {
            assert_eq!(hourly.may_be_archived(t(at), t(at), wrong_until), archived);
        }
    }

    #[test]
    fn a_tick_that_became_due_during_the_enqueue_is_next() {
        let t = |s| Utc.timestamp_opt(s, 0).single().unwrap_or_default();
        let hourly = every(Duration::from_secs(3600));
        let next = |now| Slot::after_success(&hourly, t(3600), t(now)).map(|s| s.at);
        assert_eq!(next(3601), Some(t(7200)));
        assert_eq!(next(7201), Some(t(7200)), "due since the enqueue began");
        assert_eq!(next(15_000), Some(t(14_400)), "only the latest");
    }

    #[test]
    fn a_huge_interval_has_no_next_tick_instead_of_overflowing() {
        assert_eq!(
            every(Duration::from_millis(i64::MAX as u64)).next_after(Utc::now()),
            None
        );
        assert!(
            every(Duration::from_secs(60))
                .next_after(Utc::now())
                .is_some()
        );
    }

    #[test]
    fn a_long_wait_looks_at_the_clock_in_between() {
        let now = Utc::now();
        let after = |s| pause(now + chrono::Duration::seconds(s), now);
        assert_eq!(after(-5), Duration::ZERO);
        assert_eq!(after(7), Duration::from_secs(7));
        assert_eq!(after(86_400), MAX_SLEEP);
    }

    #[test]
    fn a_clock_set_back_does_not_leave_ticks_hours_away() {
        let t = |s| Utc.timestamp_opt(s, 0).single().unwrap_or_default();
        let tasks = [
            every(Duration::from_secs(60)),
            every(Duration::from_secs(60)),
        ];
        // Planned three hours ahead of the right time; the other one's tick is due and was not stored.
        let mut slots = [
            Some(Slot::new(t(10_860))),
            Some(Slot::after_failure(&tasks[1], t(0), false, t(1))),
        ];
        replan(&tasks, &mut slots, t(30));
        let at = |i: usize| slots[i].as_ref().map(|s: &Slot| (s.at, s.retry));
        assert_eq!(at(0), Some((t(60), false)));
        assert_eq!(at(1), Some((t(0), true)));
    }

    #[tokio::test]
    async fn a_schedule_that_never_fires_is_refused() {
        let s = || Scheduler::new(PgPool::connect_lazy("postgres://localhost/none").unwrap());
        assert!(matches!(
            s().cron("k", "0 0 30 2 *"),
            Err(ScheduleError::Cron(_))
        ));
        assert!(s().cron("k", "0 0 29 2 *").is_ok(), "leap days do come");
        assert!(matches!(
            s().every("k", Duration::MAX),
            Err(ScheduleError::Interval)
        ));
    }
}
