use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use croner::Cron;
use serde_json::Value;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::job::{Job, enqueue};

#[derive(Debug, thiserror::Error)]
pub enum ScheduleError {
    #[error("invalid cron expression: {0}")]
    Cron(String),
    #[error("interval must be at least 1 millisecond")]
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
}

/// Periodic task runner (replaces cron). Every instance of the server may run one; ticks are
/// deduplicated in the database via `dedupe_key = "sched:{kind}:{scheduled-unix-millis}"`. A second
/// task of the same kind adds its position among them (`:1`, `:2`, …), so register the tasks in
/// the same order everywhere.
///
/// Missed ticks (all instances down) are not back-filled.
pub struct Scheduler {
    pool: PgPool,
    tasks: Vec<Task>,
}

impl Scheduler {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            tasks: Vec::new(),
        }
    }

    /// Cron expression (5 fields, or 6 with leading seconds), evaluated in UTC. Enqueues job
    /// `kind` with an empty object payload.
    pub fn cron(self, kind: impl Into<String>, expr: &str) -> Result<Self, ScheduleError> {
        self.cron_with(kind, expr, Value::Object(serde_json::Map::new()))
    }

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
        self.tasks.push(Task {
            nth: self.tasks.iter().filter(|t| t.kind == kind).count(),
            kind,
            queue: crate::job::DEFAULT_QUEUE.to_owned(),
            payload,
            max_attempts: crate::job::DEFAULT_MAX_ATTEMPTS,
            schedule: Schedule::Cron(Box::new(cron)),
        });
        Ok(self)
    }

    /// Fixed interval aligned to the Unix epoch (so all instances agree on tick times).
    pub fn every(self, kind: impl Into<String>, interval: Duration) -> Result<Self, ScheduleError> {
        self.every_with(kind, interval, Value::Object(serde_json::Map::new()))
    }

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
        self.tasks.push(Task {
            nth: self.tasks.iter().filter(|t| t.kind == kind).count(),
            kind,
            queue: crate::job::DEFAULT_QUEUE.to_owned(),
            payload,
            max_attempts: crate::job::DEFAULT_MAX_ATTEMPTS,
            schedule: Schedule::Every(interval),
        });
        Ok(self)
    }

    /// Enqueues the tick of every task registered for `kind` at `scheduled_at` (idempotent across
    /// instances). Returns the new job ids (`None` entries are ticks another instance already
    /// enqueued). Used by [`Scheduler::run`]; public for tests and manual catch-up.
    pub async fn fire(
        &self,
        kind: &str,
        scheduled_at: DateTime<Utc>,
    ) -> Result<Vec<Option<Uuid>>, sqlx::Error> {
        let mut out = Vec::new();
        for task in self.tasks.iter().filter(|t| t.kind == kind) {
            out.push(self.fire_task(task, scheduled_at).await?);
        }
        Ok(out)
    }

    async fn fire_task(
        &self,
        task: &Task,
        scheduled_at: DateTime<Utc>,
    ) -> Result<Option<Uuid>, sqlx::Error> {
        let job = Job::new(task.kind.clone(), task.payload.clone())
            .queue(task.queue.clone())
            .max_attempts(task.max_attempts)
            .run_at(scheduled_at)
            .dedupe_key(match task.nth {
                0 => format!("sched:{}:{}", task.kind, scheduled_at.timestamp_millis()),
                n => format!(
                    "sched:{}:{}:{n}",
                    task.kind,
                    scheduled_at.timestamp_millis()
                ),
            });
        enqueue(&self.pool, job).await
    }

    /// Runs until cancelled: sleeps to each task's next tick and enqueues it.
    pub async fn run(self, cancel: CancellationToken) {
        let mut next: Vec<Option<DateTime<Utc>>> = self
            .tasks
            .iter()
            .map(|t| t.next_after(Utc::now()))
            .collect();
        loop {
            let Some(due) = next.iter().flatten().min().copied() else {
                cancel.cancelled().await;
                return;
            };
            let wait = (due - Utc::now()).to_std().unwrap_or(Duration::ZERO);
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(wait) => {}
            }
            for (task, slot) in self.tasks.iter().zip(next.iter_mut()) {
                let Some(at) = *slot else { continue };
                if at > Utc::now() {
                    continue;
                }
                match self.fire_task(task, at).await {
                    Ok(Some(id)) => {
                        tracing::debug!(kind = %task.kind, job = %id, "scheduled tick enqueued")
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::error!(kind = %task.kind, error = %e, "scheduled tick failed")
                    }
                }
                // Skip ticks missed while we were busy/asleep instead of bursting.
                *slot = task.next_after(at.max(Utc::now() - chrono::Duration::milliseconds(1)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_huge_interval_has_no_next_tick_instead_of_overflowing() {
        let task = |d| Task {
            kind: "k".into(),
            queue: "q".into(),
            payload: Value::Null,
            max_attempts: 1,
            schedule: Schedule::Every(d),
            nth: 0,
        };
        assert_eq!(
            task(Duration::from_millis(i64::MAX as u64)).next_after(Utc::now()),
            None
        );
        assert!(
            task(Duration::from_secs(60))
                .next_after(Utc::now())
                .is_some()
        );
    }
}
