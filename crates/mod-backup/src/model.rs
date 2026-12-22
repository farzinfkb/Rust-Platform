use chrono::{DateTime, Utc};
use kit_db::Uuid;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// One backup run.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, sqlx::FromRow)]
pub struct BackupRun {
    /// Id of the run.
    pub id: Uuid,
    /// When the run began (RFC 3339).
    pub started_at: DateTime<Utc>,
    /// Empty while the run is `running` (or if the process died mid-run).
    pub finished_at: Option<DateTime<Utc>>,
    /// `running`, `ok` or `failed`.
    pub status: String,
    /// Size of the whole encrypted file in bytes (before splitting).
    pub size_bytes: Option<i64>,
    /// Number of files the backup was split into and sent as; empty unless the run succeeded.
    pub parts: Option<i32>,
    /// sha256 (hex) of the whole encrypted file; the same value is in every part's caption.
    pub sha256: Option<String>,
    /// Short reason code of a failed run (`dump_failed`, `dump_timeout`, `telegram_unreachable`,
    /// ...); never a message from the tools involved.
    pub error_code: Option<String>,
}

/// The staff view: whether the backup is on and the most recent runs, newest first.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct BackupList {
    /// Whether the daily backup is configured.
    pub enabled: bool,
    /// Daily start time (UTC hour); empty when the backup is off.
    pub hour_utc: Option<u8>,
    /// Recent runs, newest first.
    pub items: Vec<BackupRun>,
}

pub(crate) fn list_example() -> serde_json::Value {
    serde_json::json!({
        "enabled": true,
        "hour_utc": 1,
        "items": [{
            "id": "0192f3a0-0000-7000-8000-000000000001",
            "started_at": "2026-12-14T01:00:00Z",
            "finished_at": "2026-12-14T01:02:11Z",
            "status": "ok",
            "size_bytes": 83_886_080,
            "parts": 2,
            "sha256": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "error_code": null
        }]
    })
}
