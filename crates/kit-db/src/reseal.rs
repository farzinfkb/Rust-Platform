//! Key rotation: every sealed value of a table opened with the old key and sealed with the new one.
//!
//! A module describes each of its tables with [`Table`] and runs them with [`run`]; the cryptography stays
//! in the module. The rules are the same everywhere:
//!
//! - Rows are read in the order of their id, a batch at a time, each batch locked and written in one
//!   transaction.
//! - A value that opens with the new key is left alone. A run can be repeated, and one that stopped is
//!   continued by the next.
//! - A value that opens with neither key is counted as failed and left as it is; the run goes on.
//! - A dry run reads and decides like a real one and writes nothing. What a unique index would refuse it
//!   cannot tell.
//!
//! **When the old key may go:** a process that still seals with it can write such a value behind the run. So
//! stop every one of them, *then* start a run over all tables. If that one reports neither `resealed` nor
//! `failed` rows, no row needs the old key. Backups made before still do. A process that is up during a run
//! must open values with both keys.
//!
//! Reports and errors hold counts and redacted texts: no id, key or value.

use std::fmt;
use std::ops::{Add, AddAssign};

use sqlx::postgres::PgRow;
use sqlx::{Acquire, Either, Executor, PgConnection, SqlStr, Statement};
use uuid::Uuid;

use crate::{Db, Redacted, is_unique_violation};

/// Counts of a run over one table; those of several add up.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ResealReport {
    /// Rows looked at.
    pub scanned: u64,
    /// Rows written under the new key; in a dry run, those that would be.
    pub resealed: u64,
    /// Rows with nothing left to do.
    pub already_new: u64,
    /// Rows with a value that opens with neither key (their other values are still written), and rows whose
    /// new values a unique index refused, which stay as they were. A refusal can depend on a row that comes
    /// later; another run then clears it.
    pub failed: u64,
}

impl AddAssign for ResealReport {
    fn add_assign(&mut self, other: Self) {
        self.scanned = self.scanned.saturating_add(other.scanned);
        self.resealed = self.resealed.saturating_add(other.resealed);
        self.already_new = self.already_new.saturating_add(other.already_new);
        self.failed = self.failed.saturating_add(other.failed);
    }
}

impl Add for ResealReport {
    type Output = Self;

    fn add(mut self, other: Self) -> Self {
        self += other;
        self
    }
}

impl fmt::Display for ResealReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "scanned={} resealed={} already_new={} failed={}",
            self.scanned, self.resealed, self.already_new, self.failed
        )
    }
}

/// Why a run stopped before its end. The batches before stay done: run it again.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ResealError {
    /// The database refused a statement; the text is that of [`Redacted`].
    #[error("{0}")]
    Db(String),
    /// The [`Table`] is wrong: its statements do not do what the trait asks for.
    #[error("wrong table definition: {0}")]
    Table(&'static str),
    /// Something else a module needed failed. The text must not hold a value.
    #[error("{0}")]
    Other(String),
}

impl From<sqlx::Error> for ResealError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(Redacted(&e).to_string())
    }
}

/// What to do with one stored value.
#[derive(Clone, PartialEq, Eq)]
pub enum Blob {
    /// Nothing is stored (`NULL`).
    Absent,
    /// It opens with the new key.
    AlreadyNew,
    /// It opened with the old key; this is what to store instead.
    Reseal(Vec<u8>),
    /// It opens with neither key, or could not be sealed again.
    Failed,
}

impl Blob {
    /// The usual decision: the new key first, then the old one. `seal_new` gives `None` when it fails.
    pub fn decide<P>(
        stored: Option<&[u8]>,
        opens_new: impl FnOnce(&[u8]) -> bool,
        open_old: impl FnOnce(&[u8]) -> Option<P>,
        seal_new: impl FnOnce(P) -> Option<Vec<u8>>,
    ) -> Self {
        let Some(stored) = stored else {
            return Self::Absent;
        };
        if opens_new(stored) {
            return Self::AlreadyNew;
        }
        open_old(stored)
            .and_then(seal_new)
            .map_or(Self::Failed, Self::Reseal)
    }
}

/// Without the value: it may be a hash of something short enough to guess.
impl fmt::Debug for Blob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Absent => "Absent",
            Self::AlreadyNew => "AlreadyNew",
            Self::Reseal(_) => "Reseal(..)",
            Self::Failed => "Failed",
        })
    }
}

/// One table to rotate.
///
/// ```
/// use kit_db::reseal::{Blob, Table};
/// use kit_db::{Uuid, sqlx};
///
/// struct Notes; // holds the old and the new key
///
/// #[derive(sqlx::FromRow)]
/// struct Row {
///     id: Uuid,
///     body_enc: Option<Vec<u8>>,
/// }
///
/// impl Table for Notes {
///     type Row = Row;
///
///     fn select(&self) -> &'static str {
///         "SELECT id, body_enc FROM notes.notes WHERE body_enc IS NOT NULL AND id > $1
///           ORDER BY id LIMIT $2 FOR UPDATE"
///     }
///
///     fn update(&self) -> &'static str {
///         "UPDATE notes.notes SET body_enc = COALESCE($2, body_enc) WHERE id = $1"
///     }
///
///     fn id(row: &Row) -> Uuid {
///         row.id
///     }
///
///     fn plan(&self, row: &Row) -> Vec<Blob> {
///         # fn open(_: &str, _: &[u8]) -> Option<Vec<u8>> { None }
///         # fn seal(_: &str, _: &[u8]) -> Option<Vec<u8>> { None }
///         vec![Blob::decide(
///             row.body_enc.as_deref(),
///             |b| open("new", b).is_some(),
///             |b| open("old", b),
///             |plain| seal("new", &plain),
///         )]
///     }
/// }
/// ```
pub trait Table: Send + Sync {
    /// What [`Table::select`] returns.
    type Row: for<'r> sqlx::FromRow<'r, PgRow> + Send + Sync + Unpin;

    /// The next rows with an id above `$1`, at most `$2` of them, `ORDER BY id` and `FOR UPDATE`.
    ///
    /// The run stops if the ids do not rise from there. It has to return every row that holds a sealed value: the report knows nothing of one it leaves out.
    /// That includes a row with the nil id, which is never above `$1`.
    fn select(&self) -> &'static str;

    /// Writes one row: `$1` is its id, then one `bytea` for each value of [`Table::plan`], in that order.
    /// `NULL` keeps the column (`COALESCE($2, column)`). A text column takes `convert_from($2, 'UTF8')`.
    /// The run stops if there are more or fewer parameters than values, or if not exactly one row is written.
    fn update(&self) -> &'static str;

    /// The id of a row, by which the run pages. It is unique in the table.
    fn id(row: &Self::Row) -> Uuid;

    /// Decides on every value of a row. It must not log one.
    fn plan(&self, row: &Self::Row) -> Vec<Blob>;
}

/// A row to write.
struct Change {
    id: Uuid,
    values: Vec<Option<Vec<u8>>>,
    /// Another value of the row opens with neither key: the row already counts as failed.
    failed: bool,
}

/// Runs one table, `batch` rows (at least one) in a transaction.
///
/// # Errors
///
/// [`ResealError::Db`] if a statement fails for anything but a unique index, or a deferred constraint refuses
/// the batch; [`ResealError::Table`] if `table` is wrong. That batch is rolled back, the ones before stay.
pub async fn run<T: Table>(
    db: &Db,
    table: &T,
    batch: usize,
    dry_run: bool,
) -> Result<ResealReport, ResealError> {
    let batch = batch.max(1);
    let limit = i64::try_from(batch).unwrap_or(i64::MAX);
    let mut report = ResealReport::default();
    let mut after = Uuid::nil();
    loop {
        let mut tx = db.pool().begin().await?;
        let rows: Vec<T::Row> = sqlx::query_as(table.select())
            .bind(after)
            .bind(limit)
            .fetch_all(&mut *tx)
            .await?;
        let Some(last) = rows.last() else {
            break;
        };
        let ids = || rows.iter().map(T::id);
        if !std::iter::once(after)
            .chain(ids())
            .is_sorted_by(|a, b| a < b)
        {
            return Err(ResealError::Table(
                "the select does not return rows above the given id, in the order of their id",
            ));
        }
        after = T::id(last);
        let mut done = ResealReport::default();
        let changes = decide(table, &rows, &mut done);
        check_parameters(&mut tx, table.update(), &changes).await?;
        let refused = if dry_run {
            0
        } else {
            write(&mut tx, table.update(), &changes).await?
        };
        done.resealed = done.resealed.saturating_sub(refused);
        done.failed = done.failed.saturating_add(refused);
        tx.commit().await?;
        report += done;
        if rows.len() < batch {
            break;
        }
    }
    tracing::info!(%report, dry_run, "reseal run finished");
    Ok(report)
}

/// What to write, counted as if every write succeeded.
fn decide<T: Table>(table: &T, rows: &[T::Row], report: &mut ResealReport) -> Vec<Change> {
    let mut changes = Vec::new();
    for row in rows {
        let plan = table.plan(row);
        let failed = plan.contains(&Blob::Failed);
        let values: Vec<_> = plan
            .into_iter()
            .map(|b| match b {
                Blob::Reseal(value) => Some(value),
                Blob::Absent | Blob::AlreadyNew | Blob::Failed => None,
            })
            .collect();
        let changed = values.iter().any(Option::is_some);
        *report += ResealReport {
            scanned: 1,
            resealed: u64::from(changed && !failed),
            already_new: u64::from(!changed && !failed),
            failed: u64::from(failed),
        };
        if changed {
            changes.push(Change {
                id: T::id(row),
                values,
                failed,
            });
        }
    }
    changes
}

/// Postgres takes a value its statement does not use, and the column would keep the old key.
async fn check_parameters(
    tx: &mut PgConnection,
    update: &'static str,
    changes: &[Change],
) -> Result<(), ResealError> {
    if changes.is_empty() {
        return Ok(());
    }
    let statement = tx.prepare(SqlStr::from_static(update)).await?;
    let parameters = match statement.parameters() {
        Some(Either::Left(types)) => types.len(),
        Some(Either::Right(count)) => count,
        None => 0,
    };
    if changes.iter().any(|c| c.values.len() + 1 != parameters) {
        return Err(ResealError::Table(
            "the update does not take the id and one parameter for each value",
        ));
    }
    Ok(())
}

/// Writes a batch and returns how many rows that had not failed yet a unique index refused.
///
/// All of them go under one savepoint. Only if one is refused is the batch written again with a savepoint
/// for each row, which takes three round trips for a row instead of one.
async fn write(
    tx: &mut PgConnection,
    update: &'static str,
    changes: &[Change],
) -> Result<u64, ResealError> {
    if changes.is_empty() || write_all(tx, update, changes).await? {
        return Ok(0);
    }
    let mut refused = 0;
    for change in changes {
        if !write_all(tx, update, std::slice::from_ref(change)).await? && !change.failed {
            refused += 1;
        }
    }
    Ok(refused)
}

/// Writes all of `changes`, or none and returns `false` if a unique index refuses one.
async fn write_all(
    tx: &mut PgConnection,
    update: &'static str,
    changes: &[Change],
) -> Result<bool, ResealError> {
    let mut savepoint = tx.begin().await?;
    for change in changes {
        let mut query = sqlx::query(update).bind(change.id);
        for value in &change.values {
            query = query.bind(value.as_deref());
        }
        match query.execute(&mut *savepoint).await {
            Ok(done) if done.rows_affected() == 1 => {}
            Ok(_) => {
                return Err(ResealError::Table(
                    "the update did not write exactly one row",
                ));
            }
            Err(e) if is_unique_violation(&e) => {
                savepoint.rollback().await?;
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        }
    }
    savepoint.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decide(new_opens: bool, old_opens: bool, seals: bool) -> Blob {
        Blob::decide(
            Some(b"x"),
            |_| new_opens,
            |_| old_opens.then_some(7),
            |plain| seals.then(|| vec![plain]),
        )
    }

    #[test]
    fn the_new_key_is_tried_first() {
        assert_eq!(decide(true, true, true), Blob::AlreadyNew);
        assert_eq!(decide(false, true, true), Blob::Reseal(vec![7]));
        assert_eq!(decide(false, false, true), Blob::Failed);
        assert_eq!(decide(false, true, false), Blob::Failed);
        let nothing = Blob::decide(None, |_| true, |_| Some(()), |()| Some(Vec::new()));
        assert_eq!(nothing, Blob::Absent);
    }

    #[test]
    fn debug_does_not_show_the_value() {
        assert_eq!(format!("{:?}", Blob::Reseal(vec![77])), "Reseal(..)");
    }

    #[test]
    fn reports_add_up_and_show_only_counts() {
        let one = ResealReport {
            scanned: 3,
            resealed: 1,
            already_new: 1,
            failed: 1,
        };
        assert_eq!(
            (one + one).to_string(),
            "scanned=6 resealed=2 already_new=2 failed=2"
        );
    }
}
