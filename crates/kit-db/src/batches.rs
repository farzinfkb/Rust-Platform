//! Long changes in small steps: deleting old rows without long locks or one huge transaction.

use std::time::Duration;

use sqlx::PgPool;

/// How much one run of a repeated statement may do.
///
/// ```no_run
/// # async fn demo(pool: &sqlx::PgPool) -> Result<(), sqlx::Error> {
/// use kit_db::Batches;
///
/// // Each batch is its own transaction. An array, because a join could run the subquery again and pass the limit.
/// let done = Batches::new(1_000, 200)
///     .run(|limit| async move {
///         let gone = sqlx::query(
///             "DELETE FROM shop.carts WHERE id = ANY (ARRAY(
///                  SELECT id FROM shop.carts WHERE paid_at IS NULL AND created_at < now() - interval '30 days'
///                   ORDER BY created_at LIMIT $1 FOR UPDATE SKIP LOCKED))",
///         )
///         .bind(limit)
///         .execute(pool)
///         .await?;
///         Ok::<_, sqlx::Error>(gone.rows_affected())
///     })
///     .await?;
/// if done.more {
///     // The next run goes on.
/// }
/// # Ok(()) }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Batches {
    size: u32,
    rounds: u32,
}

/// What [`Batches::run`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Batched {
    /// Rows of all rounds together.
    pub rows: u64,
    /// It stopped because its rounds were used up, with the last batch still full. `false` is no proof that nothing is
    /// left: rows that others hold or change at that moment wait for the next run.
    pub more: bool,
}

impl Batches {
    /// At most `rounds` batches of `size` rows; a zero counts as 1.
    #[must_use]
    pub fn new(size: u32, rounds: u32) -> Self {
        Self {
            size: size.max(1),
            rounds: rounds.max(1),
        }
    }

    /// Calls `step` with the size of a batch until it reports fewer rows than that or the rounds are used up.
    ///
    /// A step must not find the rows of an earlier one again, or the run goes round in circles until its last round.
    ///
    /// # Errors
    ///
    /// The first error of `step` ends the run. What the steps before it committed stays.
    pub async fn run<F, Fut, E>(self, mut step: F) -> Result<Batched, E>
    where
        F: FnMut(i64) -> Fut,
        Fut: Future<Output = Result<u64, E>>,
    {
        let mut rows = 0;
        for _ in 0..self.rounds {
            let n = step(i64::from(self.size)).await?;
            rows += n;
            if n < u64::from(self.size) {
                return Ok(Batched { rows, more: false });
            }
        }
        Ok(Batched { rows, more: true })
    }
}

/// Deletes the rows of `table` (`schema.table`) whose `column`, a `timestamptz`, is more than `older_than` ago by the
/// clock of the database, the oldest first. A row that somebody else holds is left for the next run, and one that is
/// changed at that very moment can end the run early. Each batch is its
/// own transaction; an index on `column` spares it a scan of the table.
///
/// For any other condition write the statement and give it to [`Batches::run`]. Not for a partitioned table: drop its
/// partitions instead.
///
/// # Errors
///
/// A name that is not a plain lower-case identifier, or a database error. The batches before it stay deleted.
pub async fn delete_older_than(
    pool: &PgPool,
    table: &'static str,
    column: &'static str,
    older_than: Duration,
    batches: Batches,
) -> Result<Batched, sqlx::Error> {
    if !is_table(table) || !is_ident(column) {
        return Err(sqlx::Error::Protocol(format!(
            "expected `schema.table` and a column in lower case, got {table:?} and {column:?}"
        )));
    }
    // Both names passed the check above: lower-case identifiers only.
    let sql = format!(
        "DELETE FROM {table} WHERE ctid = ANY (ARRAY(
             SELECT ctid FROM {table} WHERE {column} < now() - $1::float8 * interval '1 second'
              ORDER BY {column} LIMIT $2 FOR UPDATE SKIP LOCKED))"
    );
    batches
        .run(|limit| {
            let step = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                .bind(older_than.as_secs_f64())
                .bind(limit)
                .execute(pool);
            async { Ok(step.await?.rows_affected()) }
        })
        .await
}

/// `schema.table`, lower-case identifiers only, for a name that is put into SQL text.
pub(crate) fn is_table(table: &str) -> bool {
    matches!(table.split_once('.'), Some((schema, name)) if is_ident(schema) && is_ident(name))
}

fn is_ident(s: &str) -> bool {
    s.len() <= 63
        && s.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}
