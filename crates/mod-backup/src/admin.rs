//! Staff read endpoint.

use axum::{
    Json,
    extract::{FromRef, State},
};
use kit_http::ApiError;

use crate::Backup;
use crate::model::BackupList;

/// Runs shown by `GET /admin/backups`.
pub(crate) const LIST_LIMIT: i64 = 60;

pub(crate) async fn list<S>(State(state): State<S>) -> Result<Json<BackupList>, ApiError>
where
    Backup: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let backup = Backup::from_ref(&state);
    let items = backup.list_runs(LIST_LIMIT).await.map_err(|e| {
        tracing::error!(error = %kit_db::Redacted(&e), "backup runs could not be read");
        ApiError::internal()
    })?;
    Ok(Json(BackupList {
        enabled: backup.enabled(),
        hour_utc: backup.hour_utc(),
        items,
    }))
}
