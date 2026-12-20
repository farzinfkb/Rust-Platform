//! Fixed-window rate limits in Postgres (works across server instances).

use kit_db::Db;
use kit_http::ApiError;

/// Counts one hit on `key`; returns 429 with Retry-After when more than `limit` hits fall in the
/// current `window_secs` window.
pub async fn hit(db: &Db, key: &str, window_secs: i64, limit: i64) -> Result<(), ApiError> {
    let (count, remaining): (i32, f64) = kit_db::sqlx::query_as(
        "INSERT INTO auth.rate_limits (key, window_start, count) VALUES ($1, now(), 1)
         ON CONFLICT (key) DO UPDATE SET
           window_start = CASE WHEN auth.rate_limits.window_start <= now() - make_interval(secs => $2)
                               THEN now() ELSE auth.rate_limits.window_start END,
           count = CASE WHEN auth.rate_limits.window_start <= now() - make_interval(secs => $2)
                        THEN 1 ELSE auth.rate_limits.count + 1 END
         RETURNING count,
           GREATEST(0, EXTRACT(EPOCH FROM (window_start + make_interval(secs => $2) - now())))::float8",
    )
    .bind(key)
    .bind(window_secs as f64)
    .fetch_one(db.pool())
    .await
    .map_err(crate::session::db_err)?;
    if i64::from(count) > limit {
        let retry = remaining.ceil().max(1.0) as u64;
        return Err(ApiError::new(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "Too many requests",
        )
        .retry_after(retry));
    }
    Ok(())
}
