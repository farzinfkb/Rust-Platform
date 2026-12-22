//! Runs the server: logging, migrations, then HTTP until a stop signal. Settings come from
//! `DATABASE_URL`, `APP_LISTEN` (default `127.0.0.1:8080`), `APP_METRICS_TOKEN` (the scrape token of
//! `/metrics`) and `RUST_LOG`.

use std::time::Duration;

use app_server::{AppState, MIGRATIONS, router};
use kit_metrics::Metrics;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    // Production sets DATABASE_URL; the dev default applies only with APP_DEV=1.
    let dev = std::env::var("APP_DEV").is_ok_and(|v| v == "1");
    let db = app_server::connect(dev).await?;
    kit_db::migrate(&db, MIGRATIONS).await?;

    let listen = std::env::var("APP_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let listener = tokio::net::TcpListener::bind(&listen).await?;
    tracing::info!(%listen, "listening");
    let state = AppState {
        db,
        metrics: Metrics::new(),
        metrics_token: std::env::var("APP_METRICS_TOKEN").ok().map(Into::into),
    };
    app_server::serve(listener, router(state), shutdown(), SHUTDOWN_GRACE).await?;
    Ok(())
}

/// How long running requests may take to finish after a stop signal. Keep it below the time after which the supervisor kills the process.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(20);

/// Ends on Ctrl-C or SIGTERM (what systemd and container runtimes send), so running requests
/// finish before the process exits.
async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
