//! What AI did in each workspace: which model, what came of it, what it cost, and what it changed.
//!
//! - [`AiRuns::record`] writes one run down, whether it answered, failed or was skipped.
//! - [`AiRuns::overview`] and [`AiRuns::list`] show the last ones.
//! - [`AiRuns::count_recent`] and [`AiRuns::has_action_since`] are for the next run: how often it answered already, and
//!   whether it did something before.
//! - [`AiRuns::report`] counts over days: by outcome, day, task and model, why it handed over, and which actions. An
//!   application adds its own figures with [`ReportSection`].
//!
//! [`core`] has the names of tasks and outcomes, which are the application's.
//!
//! # Left to the application
//!
//! - Routes and permissions. All methods take the workspace and find nothing of others.
//! - The log has words of conversations: names, reasons, and what a model gave to its tools. [`AiRuns::forget`] removes
//!   them when a contact is erased. That includes the runs of others whose prompt had something from the contact, if
//!   [`NewRun::context_ids`] says so.
//! - [`AiRuns::prune`] deletes old runs. Call it often enough, or again until it deletes less than its limit.
#![cfg_attr(
    feature = "db",
    doc = r#"
# Example

```no_run
use kit_ai_agent::AgentRun;
use kit_db::Uuid;
use kit_db::sqlx::PgConnection;
use kit_tenant::ScopeId;
use mod_ai_runs::core::RunCatalog;
use mod_ai_runs::{AiRuns, NewRun, RunError};

# async fn example(
#     conn: &mut PgConnection, scope: ScopeId, conversation: Uuid, model: &str, answer: &AgentRun,
# ) -> Result<(), RunError> {
let runs = AiRuns::new(
    RunCatalog::new(&["reply", "digest"], &["replied", "digested", "skipped"])
        .failed("error")
        .handed_over("handoff"),
);
let run = NewRun::new("reply", "replied", model)
    .about("conversation", conversation)
    .answered(answer);
runs.record(conn, scope, run).await?;
# Ok(())
# }
```
"#
)]

pub mod core;

#[cfg(feature = "db")]
mod error;
#[cfg(feature = "db")]
mod log;
#[cfg(feature = "db")]
mod report;
#[cfg(feature = "db")]
mod run;

#[cfg(feature = "db")]
pub use db::*;

#[cfg(feature = "db")]
mod db {
    use std::sync::Arc;

    use kit_db::{Migration, ModuleMigrations};
    use kit_tenant::{TableClass, TableEntry};

    use crate::core::RunCatalog;

    pub use crate::error::RunError;
    pub use crate::log::{KEEP_DAYS, MAX_PAGE, RunFilter, RunsOverview};
    pub use crate::report::{
        Day, MAX_DAYS, MAX_LINES, MAX_REASONS, ModelRow, NameCount, Range, ReportQuery,
        ReportSection, RunReport, TaskRow, Totals,
    };
    pub use crate::run::{
        LoggedAction, MAX_ACTIONS, MAX_CONTEXT, MAX_INPUT_BYTES, MAX_LABEL, MAX_REASON, NewRun,
        PassedOver, ROUTE_TOOL, Run,
    };

    /// The runs of all workspaces. Cheap to clone.
    #[derive(Debug, Clone)]
    pub struct AiRuns {
        pub(crate) catalog: Arc<RunCatalog>,
    }

    impl AiRuns {
        /// With the names that the application uses.
        #[must_use]
        pub fn new(catalog: RunCatalog) -> Self {
            Self {
                catalog: Arc::new(catalog),
            }
        }
    }

    /// Migrations of the schema `ai_runs`.
    pub static MIGRATIONS: ModuleMigrations = ModuleMigrations::new(
        "ai_runs",
        &[Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        }],
    );

    /// The tables of the module for the application's `kit_tenant::TableRegistry`. A tenant transaction reads none
    /// of them.
    pub const TABLES: &[TableEntry] = &[TableEntry {
        schema: "ai_runs",
        table: "runs",
        class: TableClass::Global {
            tenant_readable_columns: &[],
        },
    }];
}
