//! Daily encrypted database backup to Telegram, or to another [`DocumentSink`]. Off unless configured.
//!
//! * **Job** `backup.run`, scheduled once a day at `BACKUP_HOUR_UTC`. Runs `pg_dump
//!   --format=custom` as a child process (timeout, connection from `PG*` variables built from
//!   `DATABASE_URL`, never the password on a command line), streams it through gzip and
//!   [age](https://age-encryption.org) into a 0600 temp file (deleted afterwards), splits the
//!   encrypted file into parts (default 20 MB, never above 45 MB) and sends each with `sendDocument` through
//!   kit-egress, with retries.
//! * **Missed days**: a run is not made up for. If no server is up at the backup hour, that day has no
//!   backup; pick an hour without planned downtime. The same happens when Telegram cannot be reached
//!   until the last attempt of the job: schedule it with [`BACKUP_ATTEMPTS`]
//!   (`scheduler.cron(BACKUP_JOB, &hour)?.max_attempts(BACKUP_ATTEMPTS)`).
//! * **One at a time**: two servers never dump at once. A job that starts while another run is going
//!   fails with `backup_running` and is retried by kit-jobs; if the other run outlasts the retries, the
//!   job ends `dead`, where the dead-job alert shows it. A server that died gives the lock back after
//!   about 35 seconds, before the retries end. For a "run now" button call [`Backup::run_now`], which
//!   says [`BackupError::Running`] at once.
//! * **Key**: the server only knows the age *public* key (`BACKUP_AGE_RECIPIENT`); the private
//!   key stays with the owner, offline.
//! * **Records**: `backup.runs` (when, size, parts, sha256, status, error code) and the staff
//!   read endpoint `GET /api/v1/admin/backups` (`settings.manage`, not an MCP tool).
//! * **Interrupted runs**: when the job is stopped, `pg_dump` is killed and the record becomes `failed`
//!   (`interrupted`). After a crash the next run does that and deletes the temp file it left.
//! * **Another destination**: [`Backup::with_parts`] takes any [`DocumentSink`], such as [`DropboxBackup`].
//! * **Other data**: [`EncryptedExport`] encrypts, splits and sends what the application gives it to read,
//!   with a key and to a place of the receiver's own.
//! * **Restore**: see the crate's `README.md`.
//! * Captions carry the date, the part number and the sha256 of the whole encrypted file; logs
//!   carry sizes and codes. No token, chat id, dump content or tool output is ever logged.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "a failed test should panic"
    )
)]

mod admin;
mod config;
mod core;
mod dropbox;
mod dump;
mod export;
mod model;
mod pipeline;
mod sink;
mod target;
mod telegram;

use std::{path::PathBuf, sync::Arc, time::Duration};

use axum::extract::FromRef;
use kit_api::{Access, ErrorSpec, Method, Route};
use kit_db::{Db, Migration, ModuleMigrations};

pub use config::{BackupSettings, DEFAULT_HOUR_UTC, DEFAULT_PART_MB, DEFAULT_TIMEOUT_SECS};
pub use core::{BackupError, RunReport};
pub use dropbox::{AccessToken, DROPBOX_BASE_URL, DropboxBackup};
pub use dump::{DumpError, Dumper, PgDump};
pub use export::{EncryptedExport, ExportError, ExportReport, MAX_EXPORT_NAME};
/// Stops a [`Dumper`]; re-exported because it is part of that trait.
pub use kit_jobs::CancellationToken;
pub use model::{BackupList, BackupRun};
pub use pipeline::MAX_PART_BYTES;
pub use sink::{Document, DocumentSink, SendError};
pub use target::DbTarget;
pub use telegram::{TELEGRAM_BASE_URL, TelegramBackup};

/// Forward-only migrations of the `backup` schema, which holds the run records.
pub static MIGRATIONS: ModuleMigrations = ModuleMigrations {
    schema: "backup",
    items: &[Migration {
        version: 1,
        name: "init",
        sql: include_str!("../migrations/0001_init.sql"),
    }],
    baseline: None,
};

/// The scheduled job kind.
pub const BACKUP_JOB: &str = "backup.run";

/// Attempts to give the scheduled job: with the default backoff of `kit-jobs` a run then outlasts an
/// outage of Telegram or the network of at least 20 minutes, 40 at best. The default of 5 gives up after about 3, and
/// the day has no backup.
///
/// Each attempt makes a new dump and sends all its parts, so parts of a failed attempt stay in the chat.
/// Within an attempt a part is sent up to 4 times, and one send tries every egress route of the host in
/// turn when a route does not connect or times out (5 minutes). With `r` routes that is at most `40 * r`
/// requests for a part before the job is dead; a refusal by Telegram ends it at the first.
pub const BACKUP_ATTEMPTS: i32 = 10;

/// Sends per part before the run fails (the job itself is retried by kit-jobs on top, see
/// [`BACKUP_ATTEMPTS`]).
const SEND_ATTEMPTS: u32 = 4;
const SEND_RETRY_BASE: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub(crate) struct Active {
    pub dumper: Arc<dyn Dumper>,
    pub recipient: age::x25519::Recipient,
    pub instance: String,
    pub tmp_dir: PathBuf,
    pub delivery: sink::Delivery,
    pub hour_utc: u8,
}

pub(crate) struct Inner {
    pub db: Db,
    pub active: Option<Active>,
}

/// Module state. [`Backup::new`] is the off state: the job completes as a no-op.
#[derive(Clone)]
pub struct Backup(pub(crate) Arc<Inner>);

impl Backup {
    /// Backup off.
    pub fn new(db: Db) -> Self {
        Backup(Arc::new(Inner { db, active: None }))
    }

    /// Production wiring. `settings = None` is the off state. `database_url` is usually the app's
    /// `DATABASE_URL`; calls to Telegram go through `egress`.
    ///
    /// `pg_dump` refuses a table with row-level security that applies to its login. A database with forced
    /// row-level security needs a URL whose login has `BYPASSRLS` and may read every table.
    ///
    /// # Errors
    ///
    /// If `database_url` is not a postgres URL [`DbTarget::from_url`] can follow, or asks for a checked
    /// server certificate without a root certificate file (only when `settings` is `Some`).
    pub fn from_settings(
        db: Db,
        settings: Option<BackupSettings>,
        database_url: &str,
        egress: Arc<kit_egress::Egress>,
    ) -> Result<Self, String> {
        let Some(s) = settings else {
            return Ok(Backup::new(db));
        };
        let target = DbTarget::from_url(database_url)?;
        let var = |name: &str| std::env::var(name).ok();
        target::check_pem_variables(var)?;
        let default_root =
            std::env::home_dir().is_some_and(|home| home.join(".postgresql/root.crt").is_file());
        target::check_root_certificate(&target, var, default_root)?;
        let timeout = Duration::from_secs(s.timeout_secs);
        let dumper = Arc::new(PgDump::new(s.pg_dump, target, timeout));
        let sink = Arc::new(TelegramBackup::new(
            egress,
            s.bot_token,
            s.chat_id,
            TELEGRAM_BASE_URL,
        ));
        Ok(Backup::new(db)
            .with_parts(
                dumper,
                sink,
                s.recipient,
                s.instance,
                core::tmp_dir(s.tmp_dir.as_deref()),
                s.hour_utc,
            )
            .with_limits(s.part_bytes, SEND_ATTEMPTS, SEND_RETRY_BASE))
    }

    /// Turns the backup on with explicit parts (tests use a fake dumper and a recording sink).
    #[must_use]
    pub fn with_parts(
        self,
        dumper: Arc<dyn Dumper>,
        sink: Arc<dyn DocumentSink>,
        recipient: age::x25519::Recipient,
        instance: impl Into<String>,
        tmp_dir: PathBuf,
        hour_utc: u8,
    ) -> Self {
        Backup(Arc::new(Inner {
            db: self.0.db.clone(),
            active: Some(Active {
                dumper,
                recipient,
                instance: config::instance_label(Some(instance.into())),
                tmp_dir,
                delivery: sink::Delivery {
                    sink,
                    part_bytes: pipeline::DEFAULT_PART_BYTES,
                    attempts: SEND_ATTEMPTS,
                    retry_base: SEND_RETRY_BASE,
                },
                hour_utc,
            }),
        }))
    }

    /// Part size and retry timing (tests use tiny parts and no waiting).
    #[must_use]
    pub fn with_limits(self, part_bytes: u64, attempts: u32, retry_base: Duration) -> Self {
        let active = self.0.active.clone().map(|mut a| {
            a.delivery.part_bytes = part_bytes.clamp(1, MAX_PART_BYTES);
            a.delivery.attempts = attempts;
            a.delivery.retry_base = retry_base;
            a
        });
        Backup(Arc::new(Inner {
            db: self.0.db.clone(),
            active,
        }))
    }

    /// Whether backups are configured; when `false`, [`Backup::run_job`] does nothing.
    pub fn enabled(&self) -> bool {
        self.0.active.is_some()
    }

    /// UTC hour of the daily run; `None` when the backup is off.
    pub fn hour_utc(&self) -> Option<u8> {
        self.0.active.as_ref().map(|a| a.hour_utc)
    }

    /// Cron expression (UTC) of the daily job; `None` when the backup is off, so nothing is
    /// scheduled.
    pub fn cron(&self) -> Option<String> {
        self.hour_utc().map(|h| format!("0 {h} * * *"))
    }

    /// The database holding the run records.
    pub fn db(&self) -> &Db {
        &self.0.db
    }
}

const LIST_ERRORS: &[ErrorSpec] = &[];

/// The module's routes. Register last in the app-server list (the TS generator numbers clashing
/// type names in route order).
pub fn routes<S>() -> Vec<Route<S>>
where
    Backup: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::get;
    vec![
        Route::new(
            Method::Get,
            "/api/v1/admin/backups",
            "adminListBackups",
            Access::Perm("settings.manage"),
            get(admin::list::<S>),
        )
        .doc(
            "admin-backups",
            "Database backup runs (when, size, parts, sha256, status), newest first, and whether the daily backup is on",
        )
        .returns::<BackupList>(200, model::list_example)
        .errors(LIST_ERRORS)
        .no_mcp(),
    ]
}
