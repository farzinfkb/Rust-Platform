//! Starter app: composes the platform kits into one HTTP server.
//!
//! Every endpoint is declared once in the [`api`] route table; the axum router, the OpenAPI
//! document and the generated TypeScript types all come from it. Add a module by appending its
//! routes with `Api::module` and its migrations to [`MIGRATIONS`], and by registering its `MESSAGES`, if it
//! has any, with `kit_http::i18n::register` at startup.

use std::{sync::Arc, time::Duration};

use axum::{Json, Router, extract::State, http::header, middleware, routing::get};
use kit_api::{Access, Api, ApiInfo, Method, Route};
use kit_db::{Db, ModuleMigrations, SessionTimeouts};
use kit_http::{ApiError, i18n};
use kit_metrics::Metrics;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};

/// Migrations of every module this app uses, in dependency order.
pub const MIGRATIONS: &[&ModuleMigrations] = &[];

/// Shared state handed to every handler.
#[derive(Clone)]
pub struct AppState {
    /// Connection pool shared by all handlers.
    pub db: Db,
    /// Request metrics.
    pub metrics: Metrics,
    /// Bearer token of `GET /metrics`; without one the endpoint answers 503.
    pub metrics_token: Option<Arc<str>>,
}

/// The server's connection pool, for `DATABASE_URL`. Every connection has the recommended limits,
/// so a stuck statement or transaction cannot hold locks forever. `dev` allows the default URL of
/// the local dev database.
///
/// # Errors
///
/// When `DATABASE_URL` is missing or invalid, or the database cannot be reached.
pub async fn connect(dev: bool) -> kit_db::Result<Db> {
    Db::connect_with(
        &kit_db::database_url(dev)?,
        10,
        SessionTimeouts::RECOMMENDED,
    )
    .await
}

/// Liveness and readiness answer.
#[derive(Serialize, JsonSchema)]
pub struct Health {
    /// `ok` when the check passed.
    pub status: &'static str,
}

/// API title and version for the OpenAPI document.
pub const INFO: ApiInfo = ApiInfo {
    title: "app",
    version: env!("CARGO_PKG_VERSION"),
    description: "Starter app built on the platform kits",
};

/// The route table.
pub fn api() -> Api<AppState> {
    Api::new().module(vec![
        Route::new(
            Method::Get,
            "/healthz",
            "healthz",
            Access::Public,
            get(|| async { Json(Health { status: "ok" }) }),
        )
        .doc("system", "Liveness: the process answers")
        .returns::<Health>(200, || json!({"status": "ok"}))
        .no_mcp(),
        Route::new(
            Method::Get,
            "/readyz",
            "readyz",
            Access::Public,
            get(readyz),
        )
        .doc("system", "Readiness: the database answers")
        .returns::<Health>(200, || json!({"status": "ok"}))
        .no_mcp(),
    ])
}

/// Longest wait of the readiness check: a full pool or a database host that vanished answers late or
/// never, and the prober should hear "not ready" before it gives up by itself.
const READY_WITHIN: Duration = Duration::from_secs(2);

async fn readyz(State(s): State<AppState>) -> Result<Json<Health>, ApiError> {
    let check = kit_db::sqlx::query("SELECT 1").execute(s.db.pool());
    match tokio::time::timeout(READY_WITHIN, check).await {
        Ok(Ok(_)) => return Ok(Json(Health { status: "ok" })),
        Ok(Err(e)) => tracing::error!(error = %kit_db::Redacted(&e), "readiness check failed"),
        Err(_) => tracing::error!("readiness check timed out"),
    }
    Err(ApiError::internal())
}

/// Serves `app` until `stop` ends, then lets the running requests finish for at most `grace`: one slow
/// client must not hold up a restart.
///
/// # Errors
///
/// When the listener fails.
pub async fn serve(
    listener: tokio::net::TcpListener,
    app: Router,
    stop: impl Future<Output = ()> + Send + 'static,
    grace: Duration,
) -> std::io::Result<()> {
    let (stopping, stopped) = tokio::sync::oneshot::channel();
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        stop.await;
        let _ = stopping.send(());
    });
    tokio::select! {
        served = server.into_future() => served,
        () = async { let _ = stopped.await; tokio::time::sleep(grace).await } => {
            tracing::warn!("requests still running after the grace period; stopping anyway");
            Ok(())
        }
    }
}

/// The OpenAPI 3.1 document of [`api`].
pub fn openapi() -> Value {
    api().openapi(&INFO)
}

/// The full router: route table, OpenAPI and metrics endpoints, request metrics, and errors in the
/// envelope and the caller's language for every path.
pub fn router(state: AppState) -> Router {
    // Serialized once: the document never changes while the process runs.
    let doc = axum::body::Bytes::from(openapi().to_string());
    let scrape = kit_metrics::Endpoint {
        metrics: state.metrics.clone(),
        token: state.metrics_token.clone(),
        collector: None,
    };
    api()
        .router()
        .route(
            "/api/v1/openapi.json",
            get(move || {
                let doc = doc.clone();
                async move { ([(header::CONTENT_TYPE, "application/json")], doc) }
            }),
        )
        .route("/metrics", get(kit_metrics::endpoint).with_state(scrape))
        .fallback(|| async { ApiError::not_found() })
        // Covers the routes above it only: keep it after the last one.
        .method_not_allowed_fallback(|| async { ApiError::method_not_allowed() })
        .layer(middleware::from_fn_with_state(
            state.metrics.clone(),
            Metrics::layer,
        ))
        .layer(middleware::from_fn(i18n::localize))
        .with_state(state)
}
