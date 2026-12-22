//! Starter app: composes the platform kits into one HTTP server.
//!
//! Every endpoint is declared once in the [`api`] route table; the axum router, the OpenAPI
//! document and the generated TypeScript types all come from it. Add a module by appending its
//! routes with `Api::module` and its migrations to [`MIGRATIONS`].

use axum::{Json, Router, extract::State, http::header, middleware, routing::get};
use kit_api::{Access, Api, ApiInfo, Method, Route};
use kit_db::{Db, ModuleMigrations};
use kit_http::ApiError;
use kit_metrics::Metrics;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};

/// Migrations of every module this app uses, in dependency order.
pub const MIGRATIONS: &[&ModuleMigrations] = &[];

/// Shared state handed to every handler.
#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub metrics: Metrics,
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

async fn readyz(State(s): State<AppState>) -> Result<Json<Health>, ApiError> {
    kit_db::sqlx::query("SELECT 1")
        .execute(s.db.pool())
        .await
        .map_err(|_| ApiError::internal())?;
    Ok(Json(Health { status: "ok" }))
}

/// The OpenAPI 3.1 document of [`api`].
pub fn openapi() -> Value {
    api().openapi(&INFO)
}

/// The full router: route table, OpenAPI endpoint and request metrics.
pub fn router(state: AppState) -> Router {
    // Serialized once: the document never changes while the process runs.
    let doc = axum::body::Bytes::from(openapi().to_string());
    api()
        .router()
        .route(
            "/api/v1/openapi.json",
            get(move || {
                let doc = doc.clone();
                async move { ([(header::CONTENT_TYPE, "application/json")], doc) }
            }),
        )
        .layer(middleware::from_fn_with_state(
            state.metrics.clone(),
            Metrics::layer,
        ))
        .with_state(state)
}
