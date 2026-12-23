//! Throwaway-database harness (feature `testing`).
//!
//! ```ignore
//! let t = kit_db::testing::TestDb::new(&[&catalog::MIGRATIONS]).await;
//! sqlx::query("SELECT 1").execute(t.db().pool()).await?;
//! // dropped (database removed) at end of scope, or call `t.cleanup().await`
//! ```

use std::str::FromStr;

use sqlx::Connection;
use sqlx::postgres::{PgConnectOptions, PgConnection};

use crate::{Db, ModuleMigrations, migrate, new_id};

/// A freshly created, uniquely named database, dropped when this value is (at the latest shortly after; use
/// [`TestDb::cleanup`] to be sure that it is gone).
pub struct TestDb {
    db: Db,
    name: String,
    admin: PgConnectOptions,
    dropped: bool,
}

/// The name only: the options hold the password of the server.
impl std::fmt::Debug for TestDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestDb")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl TestDb {
    /// Creates an empty database on the server of `DATABASE_URL` (dev default if unset) and
    /// runs the given migrations in it. Panics on failure (test helper).
    #[allow(
        clippy::expect_used,
        clippy::missing_panics_doc,
        reason = "test helper: failing is a panic"
    )]
    pub async fn new(modules: &[&ModuleMigrations]) -> Self {
        let url = crate::database_url(true).expect("DATABASE_URL");
        let admin = PgConnectOptions::from_str(&url).expect("parse DATABASE_URL");
        let name = format!("kit_test_{}", new_id().simple());

        let mut conn = PgConnection::connect_with(&admin)
            .await
            .expect("connect to admin database");
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
            .execute(&mut conn)
            .await
            .expect("create test database");
        let _ = conn.close().await;

        let pool = crate::db::pool_options(5).connect_lazy_with(admin.clone().database(&name));
        let db = Db::from_pool(pool);
        // The guard comes before the first connection, so a failure from here on still drops the
        // database.
        let this = Self {
            db,
            name,
            admin,
            dropped: false,
        };
        migrate(&this.db, modules)
            .await
            .expect("migrate test database");
        this
    }

    /// Pool of up to 5 connections to the test database.
    #[must_use]
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Ends once at least `n` statements in this database wait for a lock: a test of a race then knows
    /// that the others have arrived, however slow the machine is.
    ///
    /// # Panics
    ///
    /// After 60 seconds, or if the database cannot be asked.
    #[allow(
        clippy::expect_used,
        clippy::panic,
        reason = "test helper: failing is a panic"
    )]
    pub async fn wait_for_locks(&self, n: i64) {
        for _ in 0..6_000 {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity
                  WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(self.db().pool())
            .await
            .expect("pg_stat_activity");
            if waiting >= n {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("fewer than {n} statements wait for a lock");
    }

    /// Vacuums and analyzes `table` until every page of it counts as visible to all. One `VACUUM` is not
    /// always enough: a connection that opens at that moment, to any database of the server, holds it
    /// back, and a test of a query plan would then see a scan that no settled table gets.
    ///
    /// # Panics
    ///
    /// After 60 seconds, or if the table cannot be vacuumed.
    #[allow(
        clippy::expect_used,
        clippy::panic,
        reason = "test helper: failing is a panic"
    )]
    pub async fn vacuum(&self, table: &str) {
        for _ in 0..600 {
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("VACUUM (ANALYZE) {table}")))
                .execute(self.db().pool())
                .await
                .expect("vacuum");
            let settled: bool = sqlx::query_scalar(
                "SELECT relallvisible >= relpages FROM pg_class WHERE oid = $1::text::regclass",
            )
            .bind(table)
            .fetch_one(self.db().pool())
            .await
            .expect("pg_class");
            if settled {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("something keeps {table} from being vacuumed");
    }

    /// Unique database name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Connect options pointing at the test database (for opening extra connections).
    #[must_use]
    pub fn connect_options(&self) -> PgConnectOptions {
        self.admin.clone().database(&self.name)
    }

    /// Async cleanup: closes the pool and drops the database. Prefer this over relying on
    /// `Drop` when the runtime is about to shut down.
    #[allow(
        clippy::expect_used,
        clippy::missing_panics_doc,
        reason = "test helper: failing is a panic"
    )]
    pub async fn cleanup(mut self) {
        self.dropped = true;
        self.db.close().await;
        drop_database(&self.admin, &self.name, || ())
            .await
            .expect("drop test database");
    }
}

/// How long dropping a [`TestDb`] waits for the server to finish.
const DROP_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// Tried a few times: many tests at once can use up the server's connections for a moment, and a
/// database that is not dropped then stays for good.
///
/// `connected` is called each time right before the statement is sent.
async fn drop_database(
    admin: &PgConnectOptions,
    name: &str,
    connected: impl Fn(),
) -> Result<(), sqlx::Error> {
    let mut tries = 0;
    loop {
        match try_drop_database(admin, name, &connected).await {
            Err(e) if tries < 10 => {
                tracing::debug!(database = name, error = %e, "test database not dropped yet");
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
            done => return done,
        }
    }
}

async fn try_drop_database(
    admin: &PgConnectOptions,
    name: &str,
    connected: impl Fn(),
) -> Result<(), sqlx::Error> {
    let mut conn = PgConnection::connect_with(admin).await?;
    connected();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"
    )))
    .execute(&mut conn)
    .await?;
    let _ = conn.close().await;
    Ok(())
}

impl Drop for TestDb {
    fn drop(&mut self) {
        if self.dropped {
            return;
        }
        // Drop may run inside a tokio runtime: do the work on a separate thread with its own runtime.
        let admin = self.admin.clone();
        let name = self.name.clone();
        let (tell, told) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            let connected = || {
                let _ = tell.send(());
            };
            if let Err(e) = rt.block_on(drop_database(&admin, &name, connected)) {
                tracing::warn!(database = %name, error = %e, "failed to drop test database");
            }
        });
        // Wait until the statement is on its way, then only briefly for its end (the channel closes). The
        // server ends it without us, and it may be waiting for this very thread: `DROP DATABASE` waits for
        // every connection that is still signing in, and one that a task of this test's runtime had begun
        // goes on only when this thread returns.
        if told.recv().is_ok() {
            let end = std::time::Instant::now() + DROP_WAIT;
            while told
                .recv_timeout(end.saturating_duration_since(std::time::Instant::now()))
                .is_ok()
            {}
        }
    }
}

/// A canonical, order-independent description of everything in `schema`: tables and columns
/// (type, nullability, default, identity), constraints, indexes, views, sequences (names), functions,
/// aggregates and triggers (also whether they are disabled). Not covered: the order of columns, comments, privileges,
/// row-level security, rules, sequence options and storage settings. Built
/// from the catalog rather than `pg_dump`, so it needs no client binary of a matching version.
/// The schema name is replaced by `$schema` so snapshots of different modules' copies compare.
#[allow(
    clippy::expect_used,
    clippy::missing_panics_doc,
    reason = "test helper: failing is a panic"
)]
pub async fn schema_snapshot(db: &Db, schema: &str) -> Vec<String> {
    const SQL: &str = r"
        SELECT 'column ' || c.relname || '.' || a.attname || ' ' || format_type(a.atttypid, a.atttypmod)
               || CASE WHEN a.attnotnull THEN ' not null' ELSE '' END
               || coalesce(' default ' || pg_get_expr(d.adbin, d.adrelid), '')
               || CASE a.attgenerated WHEN 's' THEN ' generated stored'
                                      WHEN 'v' THEN ' generated virtual' ELSE '' END
               || CASE a.attidentity WHEN 'a' THEN ' identity always'
                                     WHEN 'd' THEN ' identity by default' ELSE '' END
          FROM pg_attribute a
          JOIN pg_class c ON c.oid = a.attrelid
          JOIN pg_namespace n ON n.oid = c.relnamespace
          LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
         WHERE n.nspname = $1 AND c.relkind IN ('r', 'p', 'v', 'm') AND a.attnum > 0 AND NOT a.attisdropped
        UNION ALL
        SELECT 'constraint ' || c.relname || '.' || k.conname || ' ' || pg_get_constraintdef(k.oid)
          FROM pg_constraint k JOIN pg_class c ON c.oid = k.conrelid
          JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1
        UNION ALL
        SELECT 'domain-constraint ' || t.typname || '.' || k.conname || ' ' || pg_get_constraintdef(k.oid)
          FROM pg_constraint k JOIN pg_type t ON t.oid = k.contypid
          JOIN pg_namespace n ON n.oid = t.typnamespace WHERE n.nspname = $1
        UNION ALL
        SELECT 'index ' || pg_get_indexdef(i.indexrelid)
          FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
          JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1
        UNION ALL
        SELECT CASE c.relkind WHEN 'm' THEN 'materialized view ' ELSE 'view ' END || c.relname || ' ' || pg_get_viewdef(c.oid)
          FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = $1 AND c.relkind IN ('v', 'm')
        UNION ALL
        SELECT 'sequence ' || c.relname
          FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = $1 AND c.relkind = 'S'
        UNION ALL
        SELECT 'type ' || t.typname || ' ' || t.typtype::text
               || coalesce(' ' || (SELECT string_agg(e.enumlabel, ',' ORDER BY e.enumsortorder)
                                     FROM pg_enum e WHERE e.enumtypid = t.oid), '')
          FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
         WHERE n.nspname = $1 AND t.typtype IN ('e', 'd', 'c')
           AND NOT EXISTS (SELECT 1 FROM pg_class c WHERE c.reltype = t.oid)
        UNION ALL
        SELECT 'function ' || pg_get_functiondef(p.oid)
          FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
         WHERE n.nspname = $1 AND p.prokind IN ('f', 'p', 'w')
        UNION ALL
        SELECT 'aggregate ' || p.oid::regprocedure || ' ' || g.aggtransfn || ' '
               || format_type(g.aggtranstype, NULL) || ' ' || g.aggfinalfn
               || coalesce(' ' || g.agginitval, '')
          FROM pg_aggregate g JOIN pg_proc p ON p.oid = g.aggfnoid
          JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = $1
        UNION ALL
        SELECT 'trigger ' || pg_get_triggerdef(t.oid)
               || CASE t.tgenabled WHEN 'O' THEN '' WHEN 'D' THEN ' disabled'
                                   ELSE ' enabled ' || t.tgenabled::text END
          FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid
          JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = $1 AND NOT t.tgisinternal";
    let rows: Vec<(String,)> = sqlx::query_as(SQL)
        .bind(schema)
        .fetch_all(db.pool())
        .await
        .expect("schema snapshot");
    let quoted = format!("\"{schema}\".");
    let plain = format!("{schema}.");
    let mut out: Vec<String> = rows
        .into_iter()
        .map(|(s,)| {
            s.replace(&quoted, "$schema.")
                .replace(&plain, "$schema.")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    out.sort();
    out
}

/// Row count of every table in `schema`, sorted by table name.
#[allow(
    clippy::expect_used,
    clippy::missing_panics_doc,
    reason = "test helper: failing is a panic"
)]
pub async fn row_counts(db: &Db, schema: &str) -> Vec<(String, i64)> {
    let tables: Vec<(String,)> = sqlx::query_as(
        "SELECT c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = $1 AND c.relkind IN ('r', 'p') ORDER BY 1",
    )
    .bind(schema)
    .fetch_all(db.pool())
    .await
    .expect("list tables");
    let mut out = Vec::with_capacity(tables.len());
    for (t,) in tables {
        let (n,): (i64,) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM \"{schema}\".\"{t}\""
        )))
        .fetch_one(db.pool())
        .await
        .expect("count rows");
        out.push((t, n));
    }
    out
}

/// What differs between a module migrated through its baseline and through its full history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineDiff {
    /// Snapshot lines present only with the full history (e.g. removed app-specific CHECKs).
    pub only_history: Vec<String>,
    /// Snapshot lines present only with the baseline. Should be empty.
    pub only_baseline: Vec<String>,
    /// Row counts per table: (table, history, baseline), only where they differ.
    pub rows: Vec<(String, i64, i64)>,
}

/// Migrates two fresh databases: one with `m` as declared (baseline, then the remaining items)
/// and one with every item of `m` run in order (baseline ignored), each after `deps`. Returns
/// the differences in `m.schema`. Panics if `m` has no baseline.
#[allow(
    clippy::expect_used,
    clippy::missing_panics_doc,
    reason = "test helper: failing is a panic"
)]
pub async fn baseline_diff(m: &ModuleMigrations, deps: &[&ModuleMigrations]) -> BaselineDiff {
    assert!(m.baseline.is_some(), "{} has no baseline", m.schema);
    let history = ModuleMigrations {
        baseline: None,
        ..*m
    };
    let mut with_history: Vec<&ModuleMigrations> = deps.to_vec();
    with_history.push(&history);
    let mut with_baseline: Vec<&ModuleMigrations> = deps.to_vec();
    with_baseline.push(m);

    let h = TestDb::new(&with_history).await;
    let b = TestDb::new(&with_baseline).await;
    let hs = schema_snapshot(h.db(), m.schema).await;
    let bs = schema_snapshot(b.db(), m.schema).await;
    let hr = row_counts(h.db(), m.schema).await;
    let br = row_counts(b.db(), m.schema).await;
    h.cleanup().await;
    b.cleanup().await;

    let only_history = hs.iter().filter(|l| !bs.contains(l)).cloned().collect();
    let only_baseline = bs.iter().filter(|l| !hs.contains(l)).cloned().collect();
    let count = |rows: &[(String, i64)], table: &str| {
        rows.iter().find(|(t, _)| t == table).map_or(0, |(_, n)| *n)
    };
    let tables: std::collections::BTreeSet<&String> = hr.iter().chain(&br).map(|r| &r.0).collect();
    let rows = tables
        .into_iter()
        .map(|t| (t.clone(), count(&hr, t), count(&br, t)))
        .filter(|(_, history, baseline)| history != baseline)
        .collect();
    BaselineDiff {
        only_history,
        only_baseline,
        rows,
    }
}

/// A TCP proxy in front of Postgres whose connections can be made to die without a word, as after a
/// failover or behind a firewall that forgets them: they stay open and nothing passes any more.
pub struct SilentProxy {
    port: u16,
    dead: tokio::sync::watch::Sender<u64>,
}

#[allow(
    clippy::expect_used,
    clippy::missing_panics_doc,
    reason = "test helper: failing is a panic"
)]
impl SilentProxy {
    /// Listens on a free local port and forwards to the server of `options`.
    pub async fn start(options: &sqlx::postgres::PgConnectOptions) -> SilentProxy {
        let front = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the proxy");
        let port = front.local_addr().expect("proxy address").port();
        let to = (options.get_host().to_owned(), options.get_port());
        let (dead, seen) = tokio::sync::watch::channel(0);
        tokio::spawn(async move {
            while let Ok((mut client, _)) = front.accept().await {
                let Ok(mut server) = tokio::net::TcpStream::connect((to.0.as_str(), to.1)).await
                else {
                    continue;
                };
                let mut seen = seen.clone();
                seen.mark_unchanged();
                tokio::spawn(async move {
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {}
                        // An error means that the proxy was dropped, not that it was told to go silent.
                        Ok(()) = seen.changed() => std::future::pending::<()>().await,
                    }
                });
            }
        });
        SilentProxy { port, dead }
    }

    /// `options`, but through the proxy.
    pub fn route(
        &self,
        options: sqlx::postgres::PgConnectOptions,
    ) -> sqlx::postgres::PgConnectOptions {
        options.host("127.0.0.1").port(self.port)
    }

    /// Silences every connection of this moment; later ones work.
    pub fn silence(&self) {
        self.dead.send_modify(|n| *n += 1);
    }
}
