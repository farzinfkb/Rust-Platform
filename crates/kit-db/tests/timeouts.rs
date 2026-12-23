//! Session timeouts on pools and migrations, and migrations outside a transaction.

#![cfg(feature = "testing")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kit_db::testing::TestDb;
use kit_db::{
    Db, Error, MigrateOptions, Migration, ModuleMigrations, SessionTimeouts, migrate, migrate_with,
};
use sqlx::{Connection, PgConnection};

const INIT: Migration = Migration {
    version: 1,
    name: "init",
    sql: "CREATE TABLE things (id int PRIMARY KEY, label text NOT NULL);",
};

static BASE: ModuleMigrations = ModuleMigrations::new("gamma", &[INIT]);

static CONCURRENT: ModuleMigrations = ModuleMigrations::new(
    "gamma",
    &[
        INIT,
        Migration {
            version: 2,
            name: "label_index",
            sql: "-- kit:no-transaction
                  CREATE INDEX CONCURRENTLY IF NOT EXISTS things_label ON things (label);",
        },
    ],
);

static ALTER: ModuleMigrations = ModuleMigrations::new(
    "gamma",
    &[
        INIT,
        Migration {
            version: 2,
            name: "extra",
            sql: "ALTER TABLE things ADD COLUMN extra int;",
        },
    ],
);

async fn setting(db: &Db, name: &str) -> String {
    sqlx::query_scalar("SELECT current_setting($1)")
        .bind(name)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn no_transaction_migration_builds_an_index_concurrently() {
    let t = TestDb::new(&[&BASE]).await;
    let before = setting(t.db(), "search_path").await;
    migrate(t.db(), &[&CONCURRENT]).await.unwrap();
    let valid: bool = sqlx::query_scalar(
        "SELECT i.indisvalid FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
          WHERE c.relname = 'things_label'",
    )
    .fetch_one(t.db().pool())
    .await
    .unwrap();
    assert!(valid);
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM kit.schema_migrations WHERE schema = 'gamma'")
            .fetch_one(t.db().pool())
            .await
            .unwrap();
    assert_eq!(recorded, 2);
    // Running again changes nothing, and the pool never sees the migration's settings.
    migrate(t.db(), &[&CONCURRENT]).await.unwrap();
    assert_eq!(setting(t.db(), "search_path").await, before);
    t.cleanup().await;
}

#[tokio::test]
async fn a_blocked_migration_fails_fast_on_its_lock_timeout() {
    let t = TestDb::new(&[&BASE]).await;
    let mut holder = PgConnection::connect_with(&t.connect_options())
        .await
        .unwrap();
    let mut tx = holder.begin().await.unwrap();
    sqlx::raw_sql("LOCK TABLE gamma.things IN ACCESS SHARE MODE")
        .execute(&mut *tx)
        .await
        .unwrap();
    let opts = MigrateOptions {
        lock: Duration::from_millis(300),
        ..MigrateOptions::default()
    };
    let started = Instant::now();
    let err = migrate_with(t.db(), &[&ALTER], &opts).await.unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert!(
        matches!(err, Error::MigrationFailed { version: 2, .. }),
        "{err:?}"
    );
    tx.rollback().await.unwrap();
    drop(holder);
    // With the lock gone it applies.
    migrate_with(t.db(), &[&ALTER], &opts).await.unwrap();
    t.cleanup().await;
}

#[tokio::test]
async fn pool_timeouts_apply_and_migrations_lift_them() {
    let t = TestDb::new(&[]).await;
    let db = Db::connect_options_with(t.connect_options(), 2, SessionTimeouts::RECOMMENDED)
        .await
        .unwrap();
    assert_eq!(setting(&db, "statement_timeout").await, "30s");
    assert_eq!(setting(&db, "lock_timeout").await, "10s");
    assert_eq!(
        setting(&db, "idle_in_transaction_session_timeout").await,
        "1min"
    );
    // A statement over the limit is cancelled.
    let short = Db::connect_options_with(
        t.connect_options(),
        1,
        SessionTimeouts {
            statement: Some(Duration::from_millis(200)),
            ..SessionTimeouts::NONE
        },
    )
    .await
    .unwrap();
    assert!(
        sqlx::query("SELECT pg_sleep(1)")
            .execute(short.pool())
            .await
            .is_err()
    );
    // A transaction can raise it for itself.
    let mut tx = short.pool().begin().await.unwrap();
    SessionTimeouts {
        statement: Some(Duration::from_secs(5)),
        ..SessionTimeouts::NONE
    }
    .set_local(&mut tx)
    .await
    .unwrap();
    sqlx::query("SELECT pg_sleep(0.4)")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // Migrations run past the pool's limit, and the pool keeps its limit afterwards.
    static SLOW: ModuleMigrations = ModuleMigrations::new(
        "delta",
        &[Migration {
            version: 1,
            name: "slow",
            sql: "SELECT pg_sleep(0.4); CREATE TABLE t (id int);",
        }],
    );
    migrate(&short, &[&SLOW]).await.unwrap();
    assert_eq!(setting(&short, "statement_timeout").await, "200ms");
    db.close().await;
    short.close().await;
    t.cleanup().await;
}

#[tokio::test]
async fn a_restart_does_not_wait_for_a_reader_of_the_version_table() {
    let t = TestDb::new(&[&BASE]).await;
    // What a running `pg_dump` holds.
    let mut holder = PgConnection::connect_with(&t.connect_options())
        .await
        .unwrap();
    let mut tx = holder.begin().await.unwrap();
    sqlx::raw_sql("LOCK TABLE kit.schema_migrations, gamma.things IN ACCESS SHARE MODE")
        .execute(&mut *tx)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), migrate(t.db(), &[&BASE]))
        .await
        .expect("a start waits for a reader")
        .unwrap();
    tx.rollback().await.unwrap();
    // A version table from before baselines still gets its column.
    sqlx::raw_sql("ALTER TABLE kit.schema_migrations DROP COLUMN baseline")
        .execute(t.db().pool())
        .await
        .unwrap();
    migrate(t.db(), &[&BASE]).await.unwrap();
    sqlx::query("SELECT baseline FROM kit.schema_migrations")
        .fetch_all(t.db().pool())
        .await
        .unwrap();
    drop(holder);
    t.cleanup().await;
}

#[tokio::test]
async fn an_invalid_index_is_never_recorded_as_success() {
    static UNIQUE: ModuleMigrations = ModuleMigrations::new(
        "gamma",
        &[
            INIT,
            Migration {
                version: 2,
                name: "label_unique",
                sql: "-- kit:no-transaction
                      CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS things_label ON things (label);",
            },
        ],
    );
    let t = TestDb::new(&[&BASE]).await;
    let run = async |sql: &'static str| {
        sqlx::raw_sql(sql).execute(t.db().pool()).await.unwrap();
    };
    run("INSERT INTO gamma.things VALUES (1, 'same'), (2, 'same')").await;
    let err = migrate(t.db(), &[&UNIQUE]).await.unwrap_err();
    assert!(
        matches!(err, Error::MigrationFailed { version: 2, .. }),
        "{err:?}"
    );
    run("DELETE FROM gamma.things WHERE id = 2").await;
    // `IF NOT EXISTS` finds the leftover and does nothing: that is no success, however often.
    for _ in 0..2 {
        let err = migrate(t.db(), &[&UNIQUE]).await.unwrap_err();
        assert!(
            matches!(err, Error::InvalidIndex { version: 2, .. }),
            "{err:?}"
        );
        assert!(
            err.to_string()
                .contains("DROP INDEX CONCURRENTLY gamma.things_label;"),
            "{err}"
        );
    }
    run("DROP INDEX CONCURRENTLY gamma.things_label").await;
    migrate(t.db(), &[&UNIQUE]).await.unwrap();
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM kit.schema_migrations WHERE schema = 'gamma'")
            .fetch_one(t.db().pool())
            .await
            .unwrap();
    assert_eq!(recorded, 2);
    t.cleanup().await;
}

#[tokio::test]
async fn processes_starting_together_do_not_break_a_concurrent_index() {
    static INDEXED: ModuleMigrations = ModuleMigrations::new(
        "gamma",
        &[
            INIT,
            Migration {
                version: 2,
                name: "label_idx",
                sql: "-- kit:no-transaction
                      CREATE INDEX CONCURRENTLY IF NOT EXISTS things_label ON things (label);",
            },
        ],
    );
    let t = TestDb::new(&[&BASE]).await;
    // Keeps the build waiting until the other processes have reached the lock.
    let mut writer = t.db().pool().begin().await.unwrap();
    sqlx::raw_sql("INSERT INTO gamma.things VALUES (1, 'open')")
        .execute(&mut *writer)
        .await
        .unwrap();
    let release = async {
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        writer.commit().await.unwrap();
    };
    let start = async || migrate(t.db(), &[&INDEXED]).await;
    let (a, b, c, ()) = tokio::join!(start(), start(), start(), release);
    for r in [a, b, c] {
        r.unwrap();
    }
    let valid: bool = sqlx::query_scalar(
        "SELECT indisvalid FROM pg_index WHERE indexrelid = 'gamma.things_label'::regclass",
    )
    .fetch_one(t.db().pool())
    .await
    .unwrap();
    assert!(valid);
    t.cleanup().await;
}

#[tokio::test]
async fn a_failed_statement_outside_a_transaction_reports_its_own_error() {
    // Takes the connection with it, so nothing sent afterwards can succeed.
    static LOST: ModuleMigrations = ModuleMigrations::new(
        "gamma",
        &[
            INIT,
            Migration {
                version: 2,
                name: "lost",
                sql: "-- kit:no-transaction
                      SELECT pg_terminate_backend(pg_backend_pid());",
            },
        ],
    );
    let t = TestDb::new(&[&BASE]).await;
    let err = migrate(t.db(), &[&LOST]).await.unwrap_err();
    let Error::MigrationFailed { source, .. } = &err else {
        panic!("{err:?}");
    };
    let code = source.as_database_error().and_then(|e| e.code());
    assert_eq!(code.as_deref(), Some("57P01"), "{err:?}");
    t.cleanup().await;
}

/// Collects the text of every event.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl tracing::field::Visit for Log {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0.lock().unwrap().push(format!("{value:?}"));
        }
    }
}

impl tracing::Subscriber for Log {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut self.clone());
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn a_long_wait_for_the_migration_lock_is_logged_once() {
    let t = TestDb::new(&[&BASE]).await;
    let mut holder = PgConnection::connect_with(&t.connect_options())
        .await
        .unwrap();
    // The runner's lock key ("kitmigr").
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(0x006b_6974_6d69_6772_i64)
        .execute(&mut holder)
        .await
        .unwrap();
    let modules = [&BASE];
    let log = Log::default();
    // With one subscriber alive, a line first reached by another test's thread is switched off for all.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let guard = tracing::subscriber::set_default(log.clone());
    let release = async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        holder.close().await.unwrap();
    };
    let (done, ()) = tokio::join!(migrate(t.db(), &modules), release);
    drop(guard);
    done.unwrap();
    let lines = log.0.lock().unwrap().clone();
    let told = lines.iter().filter(|l| l.contains("migration lock"));
    assert_eq!(told.count(), 1, "{lines:?}");
    t.cleanup().await;
}

#[tokio::test]
async fn a_timeout_below_a_millisecond_is_not_no_limit() {
    let t = TestDb::new(&[]).await;
    let limits = SessionTimeouts {
        lock: Some(Duration::from_micros(300)),
        statement: Some(Duration::from_micros(1_000_100)),
        ..SessionTimeouts::NONE
    };
    let db = Db::connect_options_with(t.connect_options(), 1, limits)
        .await
        .unwrap();
    assert_eq!(setting(&db, "lock_timeout").await, "1ms");
    assert_eq!(setting(&db, "statement_timeout").await, "1001ms");
    db.pool().close().await;
    t.cleanup().await;
}

#[tokio::test]
async fn a_cancelled_migration_leaves_no_lock_behind() {
    static SLOW: ModuleMigrations = ModuleMigrations::new(
        "gamma",
        &[Migration {
            version: 1,
            name: "slow",
            sql: "SELECT pg_sleep(60);",
        }],
    );
    let t = TestDb::new(&[]).await;
    let db = Db::connect_options_with(t.connect_options(), 1, SessionTimeouts::NONE)
        .await
        .unwrap();
    let locks = "SELECT count(*) FROM pg_locks l JOIN pg_database d ON d.oid = l.database
                  WHERE l.locktype = 'advisory' AND d.datname = current_database()";
    let held = async || -> i64 {
        sqlx::query_scalar(locks)
            .fetch_one(t.db().pool())
            .await
            .unwrap()
    };
    let run = tokio::spawn({
        let db = db.clone();
        async move { migrate(&db, &[&SLOW]).await }
    });
    while held().await == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    run.abort();
    assert!(run.await.unwrap_err().is_cancelled());
    // The pool's only connection is a new one: it neither holds the lock nor has the runner's
    // settings. The server ends the old one when it next talks to it, here because it is told to.
    let mine: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND pid = pg_backend_pid()",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(mine, 0);
    let ended = "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
                  WHERE datname = current_database() AND query LIKE '%pg_sleep(60)%'
                    AND pid <> pg_backend_pid()";
    sqlx::query(ended).execute(t.db().pool()).await.unwrap();
    let started = Instant::now();
    migrate(&db, &[&BASE]).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    db.pool().close().await;
    t.cleanup().await;
}

/// The check before use costs a round trip, so a connection just used goes without: seen from outside
/// because one that broke in that moment is not noticed.
#[tokio::test]
async fn a_connection_used_a_moment_ago_is_not_checked_again() {
    let t = TestDb::new(&[]).await;
    // On a busy machine an attempt may take too long to tell.
    for _ in 0..20 {
        let db = Db::connect_options_with(t.connect_options(), 1, SessionTimeouts::NONE)
            .await
            .unwrap();
        let used = Instant::now();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(db.pool())
            .await
            .unwrap();
        // Until the connection is back in the pool, which sends a ping of its own.
        while db.pool().num_idle() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let ended: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 500)")
            .bind(pid)
            .fetch_one(t.db().pool())
            .await
            .unwrap();
        let next = sqlx::query("SELECT 1").execute(db.pool()).await;
        let in_time = used.elapsed() < Duration::from_secs(1);
        db.pool().close().await;
        if ended && in_time {
            assert!(next.is_err(), "the connection was checked");
            t.cleanup().await;
            return;
        }
    }
    panic!("no attempt was fast enough");
}

#[tokio::test]
async fn a_connection_that_broke_while_idle_is_replaced() {
    let t = TestDb::new(&[]).await;
    let db = Db::connect_options_with(t.connect_options(), 1, SessionTimeouts::NONE)
        .await
        .unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(db.pool())
        .await
        .unwrap();
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .execute(t.db().pool())
        .await
        .unwrap();
    // Longer than a connection is trusted without a check.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let now: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_ne!(now, pid);
    db.pool().close().await;
    t.cleanup().await;
}

#[tokio::test]
async fn tls_is_compiled_in() {
    let t = TestDb::new(&[]).await;
    let options = t
        .connect_options()
        .ssl_mode(sqlx::postgres::PgSslMode::Require);
    // The server may not offer TLS; then that is the complaint, not a driver without it.
    if let Err(e) = Db::connect_options_with(options, 1, SessionTimeouts::NONE).await {
        assert!(e.to_string().contains("server does not support TLS"), "{e}");
    }
    t.cleanup().await;
}

/// A test may end while a task of its runtime is still signing in to the server. `DROP DATABASE` waits for
/// such a connection, which waits for the thread that drops the database.
#[tokio::test]
async fn a_half_open_connection_does_not_hold_up_the_end_of_a_test() {
    use tokio::io::AsyncWriteExt as _;

    let t = TestDb::new(&[]).await;
    let (name, options) = (t.name().to_owned(), t.connect_options());
    // The first message of a client; the server asks for the password and gets no answer.
    let mut start = 196_608_u32.to_be_bytes().to_vec();
    for part in ["user", options.get_username(), "database", &name, ""] {
        start.extend_from_slice(part.as_bytes());
        start.push(0);
    }
    let len = u32::try_from(start.len() + 4).unwrap();
    let mut half_open = tokio::net::TcpStream::connect((options.get_host(), options.get_port()))
        .await
        .unwrap();
    half_open.write_all(&len.to_be_bytes()).await.unwrap();
    half_open.write_all(&start).await.unwrap();
    // The server has read it once it answers.
    half_open.readable().await.unwrap();

    let begun = Instant::now();
    drop(t);
    assert!(
        begun.elapsed() < Duration::from_secs(20),
        "{:?}",
        begun.elapsed()
    );

    drop(half_open);
    let admin = TestDb::new(&[]).await;
    for _ in 0..400 {
        let left: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
                .bind(&name)
                .fetch_one(admin.db().pool())
                .await
                .unwrap();
        if !left {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the database is still there");
}
