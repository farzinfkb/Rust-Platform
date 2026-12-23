use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection};

use crate::{Db, Error, Result, db::millis};

/// Arbitrary constant identifying the migration advisory lock ("kitmigr").
const LOCK_KEY: i64 = 0x006b_6974_6d69_6772;
/// Pause between two attempts to take the migration lock.
const LOCK_POLL: Duration = Duration::from_millis(100);
/// Wait for the migration lock after which the log says so: a start that hangs should explain itself.
const LOCK_NOTICE: Duration = Duration::from_secs(3);

/// First line of a migration that must run outside a transaction, such as
/// `CREATE INDEX CONCURRENTLY`. Such a file holds exactly one statement (Postgres runs several
/// statements sent together as one implicit transaction) and should be safe to run again
/// (`IF NOT EXISTS`): it is recorded only after it succeeds. It runs without statement or lock
/// timeouts.
///
/// `CREATE INDEX CONCURRENTLY` that fails or is interrupted leaves an invalid index behind, and
/// `IF NOT EXISTS` then skips it. So after such a file the runner looks for invalid indexes in the
/// module's schema and, if there is one, fails with [`Error::InvalidIndex`] and records nothing.
/// Drop the index with the statement in the error, fix the cause (such as duplicate rows under a
/// unique index) and start again.
pub const NO_TRANSACTION: &str = "-- kit:no-transaction";

fn no_transaction(sql: &str) -> bool {
    sql.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .is_some_and(|l| l == NO_TRANSACTION)
}

/// Limits for migrations, set inside each migration's transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrateOptions {
    /// `lock_timeout`: a migration that waits longer for a lock fails instead of queueing every
    /// later query on that table behind it. Zero turns it off. Default 5 s.
    pub lock: Duration,
    /// `statement_timeout`; zero turns it off. Default off, so a pool's own
    /// [`crate::SessionTimeouts`] never cuts a long migration short.
    pub statement: Duration,
}

impl Default for MigrateOptions {
    fn default() -> Self {
        Self {
            lock: Duration::from_secs(5),
            statement: Duration::ZERO,
        }
    }
}

impl MigrateOptions {
    fn set_local(&self, schema: &str) -> String {
        // `valid_schema` guarantees the identifier is safe to quote; the rest are integers.
        format!(
            "SET LOCAL search_path TO \"{schema}\"; SET LOCAL lock_timeout = {}; SET LOCAL statement_timeout = {};",
            millis(self.lock),
            millis(self.statement)
        )
    }
}

/// One forward-only migration. `sql` may contain several statements, unless it starts with
/// [`NO_TRANSACTION`].
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    /// Positive and strictly increasing within a module; identifies the migration once applied.
    pub version: i64,
    /// Short label recorded with the version and shown in errors.
    pub name: &'static str,
    /// The SQL text. Its SHA-256 is recorded, so it must not change once released.
    pub sql: &'static str,
}

/// All migrations of one module; they live in the module's own Postgres schema.
///
/// ```no_run
/// use kit_db::{Db, Migration, ModuleMigrations, migrate};
///
/// static NOTES: ModuleMigrations = ModuleMigrations::new(
///     "notes",
///     &[Migration {
///         version: 1,
///         name: "init",
///         sql: "CREATE TABLE notes (id uuid PRIMARY KEY, body text NOT NULL);",
///     }],
/// );
///
/// # async fn run(db: &Db) -> kit_db::Result<()> {
/// migrate(db, &[&NOTES]).await?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct ModuleMigrations {
    /// Postgres schema owned by the module: at most 63 characters of `a-z`, `0-9` and `_`, starting
    /// with a letter and not reserved.
    pub schema: &'static str,
    /// The migrations in ascending version order.
    pub items: &'static [Migration],
    /// Optional squash of `items[..=upto]` for databases where this schema has no applied
    /// migrations yet. See [`Baseline`].
    pub baseline: Option<Baseline>,
}

impl ModuleMigrations {
    /// Migrations without a baseline.
    #[must_use]
    pub const fn new(schema: &'static str, items: &'static [Migration]) -> Self {
        Self {
            schema,
            items,
            baseline: None,
        }
    }

    /// The same migrations with a baseline for new databases.
    #[must_use]
    pub const fn with_baseline(mut self, upto: i64, sql: &'static str) -> Self {
        self.baseline = Some(Baseline { upto, sql });
        self
    }
}

/// A squash of a module's first migrations, used only when the module's schema has no applied
/// migrations. The runner applies `sql` in one transaction and records every declared version
/// `<= upto` (with that migration's own checksum, flagged `baseline`), then runs the remaining
/// items as usual. Existing databases never see it, so released migrations stay byte-identical
/// while new databases can skip app-specific seed rows those migrations once contained.
///
/// A baseline must create the same schema as `items[..=upto]` apart from documented
/// differences; modules prove this with an equivalence test (see `testing::baseline_diff`).
#[derive(Debug, Clone, Copy)]
pub struct Baseline {
    /// The last version the squash covers; it must be one of the declared versions.
    pub upto: i64,
    /// SQL building that state, run in one transaction with `search_path` set to the module's
    /// schema.
    pub sql: &'static str,
}

fn checksum(sql: &str) -> String {
    Sha256::digest(sql.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            use std::fmt::Write;
            let _ = write!(s, "{b:02x}");
            s
        })
}

fn valid_schema(s: &str) -> bool {
    let mut chars = s.chars();
    s.len() <= 63
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !matches!(s, "kit" | "public" | "information_schema")
        && !s.starts_with("pg_")
}

/// Static validation, done before touching the database.
fn validate(modules: &[&ModuleMigrations]) -> Result<()> {
    let mut seen = HashSet::new();
    for m in modules {
        if !valid_schema(m.schema) {
            return Err(Error::InvalidSchema(m.schema.to_owned()));
        }
        if !seen.insert(m.schema) {
            return Err(Error::DuplicateSchema {
                schema: m.schema.to_owned(),
            });
        }
        let mut previous = 0;
        for it in m.items {
            if it.version <= 0 {
                return Err(Error::InvalidVersion {
                    schema: m.schema.to_owned(),
                    version: it.version,
                });
            }
            if it.version <= previous {
                return Err(Error::VersionsNotIncreasing {
                    schema: m.schema.to_owned(),
                    previous,
                    version: it.version,
                });
            }
            previous = it.version;
        }
        if let Some(b) = m.baseline
            && !m.items.iter().any(|i| i.version == b.upto)
        {
            return Err(Error::InvalidBaseline {
                schema: m.schema.to_owned(),
                upto: b.upto,
            });
        }
    }
    Ok(())
}

async fn apply_baseline(
    conn: &mut PgConnection,
    m: &ModuleMigrations,
    b: Baseline,
    opts: &MigrateOptions,
) -> Result<()> {
    let schema = m.schema;
    let mut tx = conn.begin().await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(opts.set_local(schema)))
        .execute(&mut *tx)
        .await?;
    sqlx::raw_sql(b.sql)
        .execute(&mut *tx)
        .await
        .map_err(|source| Error::MigrationFailed {
            schema: schema.to_owned(),
            version: b.upto,
            name: "baseline".to_owned(),
            source,
        })?;
    for it in m.items.iter().filter(|i| i.version <= b.upto) {
        sqlx::query(
            "INSERT INTO kit.schema_migrations (schema, version, name, checksum, baseline) VALUES ($1, $2, $3, $4, true)",
        )
        .bind(schema)
        .bind(it.version)
        .bind(it.name)
        .bind(checksum(it.sql))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    tracing::info!(schema, upto = b.upto, "migration baseline applied");
    Ok(())
}

/// Applies pending migrations of every given module. Idempotent and safe to call from several
/// processes at once (serialized by a Postgres advisory lock).
///
/// For each module: creates its schema if missing, verifies already-applied migrations are
/// unchanged and still declared, then applies pending ones in ascending order, one transaction
/// each, recording them in `kit.schema_migrations`. Migration SQL runs with
/// `search_path = <schema>`, so unqualified names land in the module's schema.
///
/// Uses [`MigrateOptions::default`]: a 5 s `lock_timeout` and no `statement_timeout`. A file
/// starting with [`NO_TRANSACTION`] runs outside a transaction.
///
/// While another process migrates, this one waits without a limit; after 3 s it logs one warning.
///
/// There is no way back: a build that does not declare a migration the database has fails with
/// [`Error::AppliedMissing`]. Going back to an older release means restoring a backup from before.
pub async fn migrate(db: &Db, modules: &[&ModuleMigrations]) -> Result<()> {
    migrate_with(db, modules, &MigrateOptions::default()).await
}

/// [`migrate`] with explicit limits.
pub async fn migrate_with(
    db: &Db,
    modules: &[&ModuleMigrations],
    opts: &MigrateOptions,
) -> Result<()> {
    validate(modules)?;
    let mut conn = db.pool().acquire().await?;
    // The lock and the settings below belong to the session. This connection never goes back to
    // the pool, so they end with it on every path: success, error, panic or a cancelled future.
    conn.close_on_drop();
    // A pool may set session limits (`SessionTimeouts`); waiting for another process's migration
    // lock and the bookkeeping must not hit them.
    sqlx::query("SELECT set_config('lock_timeout', '0', false), set_config('statement_timeout', '0', false)")
        .execute(&mut *conn)
        .await?;
    // Asked again and again instead of waiting inside one statement: a waiting statement holds a
    // snapshot, `CREATE INDEX CONCURRENTLY` in the process that has the lock waits for that
    // snapshot, and Postgres ends the deadlock by failing the index build.
    let waiting = Instant::now();
    let mut told = false;
    while !sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
        .bind(LOCK_KEY)
        .fetch_one(&mut *conn)
        .await?
    {
        if !told && waiting.elapsed() >= LOCK_NOTICE {
            told = true;
            tracing::warn!("another process holds the migration lock; waiting for it");
        }
        tokio::time::sleep(LOCK_POLL).await;
    }
    let result = run(&mut conn, modules, opts).await;
    // Released here rather than by the disconnect, so a waiting process continues at once.
    let unlocked = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(LOCK_KEY)
        .execute(&mut *conn)
        .await;
    if let Err(e) = unlocked {
        tracing::warn!(error = %crate::Redacted(&e), "migration lock not released explicitly; closing the connection");
    }
    result
}

async fn run(
    conn: &mut PgConnection,
    modules: &[&ModuleMigrations],
    opts: &MigrateOptions,
) -> Result<()> {
    sqlx::raw_sql(
        "CREATE SCHEMA IF NOT EXISTS kit;
         CREATE TABLE IF NOT EXISTS kit.schema_migrations (
             schema     text        NOT NULL,
             version    bigint      NOT NULL,
             name       text        NOT NULL,
             checksum   text        NOT NULL,
             applied_at timestamptz NOT NULL DEFAULT now(),
             PRIMARY KEY (schema, version)
         );",
    )
    .execute(&mut *conn)
    .await?;
    // `ADD COLUMN IF NOT EXISTS` takes an ACCESS EXCLUSIVE lock even when it has nothing to do, so
    // every start would wait for a running `pg_dump`.
    let has_baseline: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_attribute
                         WHERE attrelid = 'kit.schema_migrations'::regclass
                           AND attname = 'baseline' AND NOT attisdropped)",
    )
    .fetch_one(&mut *conn)
    .await?;
    if !has_baseline {
        sqlx::raw_sql(
            "ALTER TABLE kit.schema_migrations
                 ADD COLUMN IF NOT EXISTS baseline boolean NOT NULL DEFAULT false",
        )
        .execute(&mut *conn)
        .await?;
    }

    for m in modules {
        migrate_module(conn, m, opts).await?;
    }
    Ok(())
}

async fn migrate_module(
    conn: &mut PgConnection,
    m: &ModuleMigrations,
    opts: &MigrateOptions,
) -> Result<()> {
    let schema = m.schema;
    // `valid_schema` guarantees the identifier is safe to quote and interpolate.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE SCHEMA IF NOT EXISTS \"{schema}\""
    )))
    .execute(&mut *conn)
    .await?;

    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT version, name, checksum FROM kit.schema_migrations WHERE schema = $1 ORDER BY version",
    )
    .bind(schema)
    .fetch_all(&mut *conn)
    .await?;
    let applied: HashMap<i64, (String, String)> = rows
        .iter()
        .map(|(v, n, c)| (*v, (n.clone(), c.clone())))
        .collect();
    let max_applied = rows.last().map_or(0, |r| r.0);

    if rows.is_empty()
        && let Some(b) = m.baseline
    {
        apply_baseline(conn, m, b, opts).await?;
        return Box::pin(migrate_module(conn, m, opts)).await;
    }

    let declared: HashMap<i64, &Migration> = m.items.iter().map(|i| (i.version, i)).collect();
    for (version, (name, sum)) in &applied {
        match declared.get(version) {
            None => {
                return Err(Error::AppliedMissing {
                    schema: schema.to_owned(),
                    version: *version,
                    name: name.clone(),
                });
            }
            Some(it) if checksum(it.sql) != *sum => {
                return Err(Error::ChecksumMismatch {
                    schema: schema.to_owned(),
                    version: *version,
                    name: name.clone(),
                });
            }
            Some(_) => {}
        }
    }

    for it in m.items.iter().filter(|i| !applied.contains_key(&i.version)) {
        if it.version < max_applied {
            return Err(Error::PendingNotNewer {
                schema: schema.to_owned(),
                version: it.version,
                applied: max_applied,
            });
        }
        let fail = |source| Error::MigrationFailed {
            schema: schema.to_owned(),
            version: it.version,
            name: it.name.to_owned(),
            source,
        };
        let record = sqlx::query(
            "INSERT INTO kit.schema_migrations (schema, version, name, checksum) VALUES ($1, $2, $3, $4)",
        )
        .bind(schema)
        .bind(it.version)
        .bind(it.name)
        .bind(checksum(it.sql));
        if no_transaction(it.sql) {
            run_outside_transaction(conn, schema, it.sql)
                .await
                .map_err(fail)?;
            if let Some(index) = invalid_index(conn, schema).await? {
                return Err(Error::InvalidIndex {
                    schema: schema.to_owned(),
                    version: it.version,
                    name: it.name.to_owned(),
                    index,
                });
            }
            record.execute(&mut *conn).await?;
        } else {
            let mut tx = conn.begin().await?;
            sqlx::raw_sql(sqlx::AssertSqlSafe(opts.set_local(schema)))
                .execute(&mut *tx)
                .await?;
            sqlx::raw_sql(it.sql)
                .execute(&mut *tx)
                .await
                .map_err(fail)?;
            record.execute(&mut *tx).await?;
            tx.commit().await?;
        }
        tracing::info!(
            schema,
            version = it.version,
            name = it.name,
            "migration applied"
        );
    }
    Ok(())
}

/// An invalid index of the schema, quoted and schema-qualified. Indexes of partitioned tables
/// (`relkind = 'I'`) are left out: those are invalid by design until every partition has its own.
async fn invalid_index(conn: &mut PgConnection, schema: &str) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT format('%I.%I', n.nspname, c.relname)
           FROM pg_index i
           JOIN pg_class c ON c.oid = i.indexrelid
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = $1 AND c.relkind = 'i' AND NOT i.indisvalid
          ORDER BY c.relname LIMIT 1",
    )
    .bind(schema)
    .fetch_optional(conn)
    .await?)
}

/// Runs one statement in the module's schema with no statement or lock timeout. The settings stay:
/// the connection is closed after the migrations, and every later step sets its own or names its
/// schema. Putting them back could only fail and hide why the statement did.
async fn run_outside_transaction(
    conn: &mut PgConnection,
    schema: &str,
    sql: &'static str,
) -> std::result::Result<(), sqlx::Error> {
    // Set again although the session starts without limits: an earlier file may have changed them.
    sqlx::query(
        "SELECT set_config('search_path', $1, false), set_config('statement_timeout', '0', false),
                set_config('lock_timeout', '0', false)",
    )
    .bind(format!("\"{schema}\""))
    .execute(&mut *conn)
    .await?;
    sqlx::raw_sql(sql).execute(&mut *conn).await.map(|_| ())
}
