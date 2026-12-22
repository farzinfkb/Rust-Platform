//! Unified, read-only audit viewer (decisions §80, CRM-05).
//!
//! Every module that keeps an audit table implements `ports::audit::AuditSource` over its own
//! schema. This crate's only table is the HTTP log (`audit.http_log`, see [`HttpLog`]). It asks the chosen sources for the same
//! filter, merges the answers newest first (time, then row id, both descending) and pages with an
//! opaque keyset cursor, so a page boundary inside a run of equal timestamps never repeats or
//! skips a row.
//!
//! * `GET /api/v1/admin/audit` and `GET /api/v1/admin/audit/export` (CSV), permission `audit.view`
//!   (declared here, granted to no role).
//! * Summaries are masked by the sources (allow-listed keys, identifier-shaped values); actor
//!   names come from the user directory port (display name, else `#<8 hex>`; never e-mail or
//!   phone).

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod http_log;
mod model;
mod view;

use std::{collections::BTreeMap, sync::Arc};

use axum::extract::FromRef;
pub use http_log::{
    BATCH_SIZE, HttpFilter, HttpLog, HttpRecord, HttpRow, QUEUE_CAPACITY, truncate_ip,
};
use kit_api::{Access, ErrorSpec, Method, Route};
use kit_db::{Db, Migration, ModuleMigrations, Uuid};
pub use model::{
    AuditActor, AuditActorList, AuditExportQuery, AuditItem, AuditKinds, AuditPage, AuditQuery,
    HttpLogItem, HttpLogPage, HttpLogQuery,
};
use ports::audit::{AuditCursor, AuditEntry, AuditFilter, AuditSource};
use ports::users::UserDirectoryPort;

/// The one permission of this module. Declared, never seeded to a role (owner-pending).
pub const PERMISSIONS: &[&str] = &["audit.view"];

/// The module's one table: the HTTP-level log of authenticated mutating calls (decisions §102).
/// The merged viewer above still has no tables of its own.
pub static MIGRATIONS: ModuleMigrations = ModuleMigrations {
    schema: "audit",
    items: &[
        Migration {
            version: 1,
            name: "http_log",
            sql: include_str!("../migrations/0001_http_log.sql"),
        },
        Migration {
            version: 2,
            name: "http_log_no_truncate",
            sql: include_str!("../migrations/0002_http_log_no_truncate.sql"),
        },
    ],
    baseline: None,
};

/// Rows a CSV export writes at most.
pub const EXPORT_MAX_ROWS: usize = 50_000;
/// Staff actors `GET /admin/audit/actors` returns at most.
pub const ACTORS_MAX: usize = 500;
/// Default and largest page.
pub const DEFAULT_LIMIT: usize = 50;
pub const MAX_LIMIT: usize = 200;

#[derive(Clone)]
pub struct Audit {
    db: Db,
    sources: Arc<Vec<Arc<dyn AuditSource>>>,
    users: Option<Arc<dyn UserDirectoryPort>>,
}

/// One merged page: the rows and, when older rows remain, where the next page starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merged {
    pub entries: Vec<AuditEntry>,
    pub next: Option<AuditCursor>,
}

impl Audit {
    pub fn new(db: Db, sources: Vec<Arc<dyn AuditSource>>) -> Self {
        Audit {
            db,
            sources: Arc::new(sources),
            users: None,
        }
    }

    /// Adds the lookup that fills actor names.
    #[must_use]
    pub fn with_users(mut self, users: Arc<dyn UserDirectoryPort>) -> Self {
        self.users = Some(users);
        self
    }

    /// The registered source names, in registration order.
    pub fn source_names(&self) -> Vec<&'static str> {
        self.sources.iter().map(|s| s.source()).collect()
    }

    /// Merges the named sources (all when `only` is empty) newest first, at most `limit` rows
    /// after `after`.
    pub async fn merged(
        &self,
        filter: &AuditFilter,
        only: &[String],
        after: Option<&AuditCursor>,
        limit: usize,
    ) -> Result<Merged, String> {
        let want = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let mut conn = self.db.pool().acquire().await.map_err(|e| e.to_string())?;
        let mut all: Vec<AuditEntry> = Vec::new();
        for s in self.sources.iter() {
            if !only.is_empty() && !only.iter().any(|n| n == s.source()) {
                continue;
            }
            all.extend(
                s.entries(&mut conn, filter, after, want)
                    .await
                    .map_err(|e| format!("{}: {e}", s.source()))?,
            );
        }
        // Time, then id, newest first: a total order, so equal timestamps page stably.
        all.sort_by_key(|a| std::cmp::Reverse((a.at, a.id)));
        let more = all.len() > limit;
        all.truncate(limit);
        let next = if more {
            all.last().map(|e| AuditCursor { at: e.at, id: e.id })
        } else {
            None
        };
        Ok(Merged { entries: all, next })
    }

    /// One page of the HTTP log, newest first: `limit + 1` rows strictly after `after`.
    pub async fn http_rows(
        &self,
        filter: &HttpFilter,
        after: Option<&AuditCursor>,
        limit: usize,
    ) -> Result<Vec<HttpRow>, String> {
        let want = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        http_log::page(&self.db, filter, after, want)
            .await
            .map_err(|e| e.to_string())
    }

    /// The distinct actors across the registered sources, at most [`ACTORS_MAX`], ordered by
    /// display name (then id); name is the display name or `#<8 hex>`, never contact data.
    pub async fn actors(&self) -> Result<Vec<(Uuid, String)>, String> {
        let cap = i64::try_from(ACTORS_MAX).unwrap_or(500);
        let mut conn = self.db.pool().acquire().await.map_err(|e| e.to_string())?;
        let mut ids: Vec<Uuid> = Vec::new();
        for s in self.sources.iter() {
            ids.extend(
                s.actors(&mut conn, cap)
                    .await
                    .map_err(|e| format!("{}: {e}", s.source()))?,
            );
        }
        ids.sort_unstable();
        ids.dedup();
        drop(conn);
        let names = self.actor_names(&ids).await?;
        let mut out: Vec<(Uuid, String)> = ids
            .into_iter()
            .map(|id| {
                let n = names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| format!("#{}", &id.simple().to_string()[..8]));
                (id, n)
            })
            .collect();
        out.sort_by(|a, b| {
            a.1.to_lowercase()
                .cmp(&b.1.to_lowercase())
                .then(a.0.cmp(&b.0))
        });
        out.truncate(ACTORS_MAX);
        Ok(out)
    }

    /// The registered source names and every object kind they declare (sorted, distinct).
    pub fn kinds(&self) -> (Vec<&'static str>, Vec<&'static str>) {
        let mut sources = self.source_names();
        sources.sort_unstable();
        sources.dedup();
        let mut kinds: Vec<&'static str> =
            self.sources.iter().flat_map(|s| s.object_kinds()).collect();
        kinds.sort_unstable();
        kinds.dedup();
        (sources, kinds)
    }

    /// Display names for the actors (never e-mail or phone); `#<8 hex>` when unnamed.
    pub async fn actor_names(&self, ids: &[Uuid]) -> Result<BTreeMap<Uuid, String>, String> {
        let Some(users) = &self.users else {
            return Ok(BTreeMap::new());
        };
        if ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut conn = self.db.pool().acquire().await.map_err(|e| e.to_string())?;
        let mut names: BTreeMap<Uuid, String> = users
            .summaries(&mut conn, ids)
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter_map(|u| {
                let n = u.display_name?.trim().to_owned();
                (!n.is_empty()).then_some((u.id, n))
            })
            .collect();
        for id in ids {
            names
                .entry(*id)
                .or_insert_with(|| format!("#{}", &id.simple().to_string()[..8]));
        }
        Ok(names)
    }
}

const LIST_ERRORS: &[ErrorSpec] = &[ErrorSpec {
    status: 422,
    code: "validation_failed",
}];

/// The module's routes. Register last in the app-server list (the TS generator numbers clashing
/// type names in route order).
pub fn routes<S>() -> Vec<Route<S>>
where
    Audit: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::get;
    vec![
        Route::new(
            Method::Get,
            "/api/v1/admin/audit",
            "adminListAudit",
            Access::Perm("audit.view"),
            get(view::list::<S>),
        )
        .doc(
            "admin-audit",
            "Every module's audit trail merged, newest first (filters from, to, actor, source, action prefix, object; opaque cursor paging); masked summaries only, never values",
        )
        .query::<AuditQuery>()
        .returns::<AuditPage>(200, model::page_example)
        .errors(LIST_ERRORS)
        // The feed names who revealed which secret and when (no values); like the reveal trails
        // themselves it stays out of the agent tools (decisions §80.6).
        .no_mcp(),
        Route::new(
            Method::Get,
            "/api/v1/admin/audit/export",
            "adminAuditCsv",
            Access::Perm("audit.view"),
            get(view::export::<S>),
        )
        .doc(
            "admin-audit",
            "The audit trail as CSV (same filters and permission as the list, no paging; at most 50 000 rows, newest first)",
        )
        .query::<AuditExportQuery>()
        .csv_download(model::csv_example)
        .errors(LIST_ERRORS)
        .no_mcp(),
        Route::new(
            Method::Get,
            "/api/v1/admin/audit/actors",
            "adminListAuditActors",
            Access::Perm("audit.view"),
            get(view::actors::<S>),
        )
        .doc(
            "admin-audit",
            "The distinct users who appear as an actor in any audit source (at most 500, by display name; `#<8 hex>` when unnamed; no contact data), for the actor picker",
        )
        .returns::<AuditActorList>(200, model::actors_example)
        .no_mcp(),
        Route::new(
            Method::Get,
            "/api/v1/admin/audit/kinds",
            "adminListAuditKinds",
            Access::Perm("audit.view"),
            get(view::kinds::<S>),
        )
        .doc(
            "admin-audit",
            "The source names and object kinds the audit viewer can filter by (static lists the sources declare)",
        )
        .returns::<AuditKinds>(200, model::kinds_example)
        .no_mcp(),
        Route::new(
            Method::Get,
            "/api/v1/admin/audit/http",
            "adminListAuditHttp",
            Access::Perm("audit.view"),
            get(view::list_http::<S>),
        )
        .doc(
            "admin-audit",
            "HTTP-level log of authenticated mutating calls (POST, PUT, PATCH, DELETE): who, method, matched route template, status, duration, request id and caller network (IPv4 /24, IPv6 /48); never bodies, query strings or headers. Filters from, to, principal, kind, route prefix, method, status; opaque cursor paging, newest first. Kept forever (decisions section 102)",
        )
        .query::<HttpLogQuery>()
        .returns::<HttpLogPage>(200, model::http_page_example)
        .errors(LIST_ERRORS)
        .no_mcp(),
    ]
}
