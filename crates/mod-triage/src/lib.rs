//! Reads the conversations of customers for the team: what each is about and how soon somebody should look at it.
//!
//! - **By the model**: a summary, an overview, the mood, what the customer wants, a category and a score. One call for each
//!   burst of messages, with a model that the application chooses.
//! - **Topic**: a keyword sets it, or else the model. The first one stays until a person changes it or the conversation is
//!   closed.
//! - **Priority**: a person's goes first, then that of a rule, then that of the score.
//! - **More**: a [`TriageField`] has another value read in the same call.
//!
//! Rules and keywords work without a model, and also when it fails.
//!
//! # Left to the application
//!
//! - The conversations, their priority, the settings and the log of the calls, by [`TriageApp`].
//! - Routes and permissions. All functions take the workspace and find nothing of others.
//! - When a person sets a priority, call [`hold_priority`] first and then store the priority, in one transaction. A triage
//!   that is under way then leaves it alone.
//! - A summary says what a customer wrote. Delete it with them, by [`forget`].
#![cfg_attr(
    feature = "db",
    doc = r#"
# Example

```no_run
use std::sync::Arc;

use kit_db::sqlx::{PgConnection, PgPool};
use kit_jobs::Worker;
use kit_kv::MemoryKeyValue;
use kit_rules::{Compare, GroupSpec, RuleSchema};
use mod_triage::{FACT_TEXTS, PriorityRules, Triage, TriageApp, TriageJob};
use ports::llm_chat::LlmChatPort;

# async fn example(
#     app: Arc<dyn TriageApp>, llm: Arc<dyn LlmChatPort>, pool: PgPool, conn: &mut PgConnection, job: TriageJob,
# ) -> Result<(), Box<dyn std::error::Error>> {
let texts = GroupSpec::new("keywords", FACT_TEXTS, Compare::Contains).at_most(20, 60);
let rules = PriorityRules::new(RuleSchema::new([texts])?);
let triage = Triage::new(app, llm, Arc::new(MemoryKeyValue::new()), rules);
let worker = triage.register(Worker::new(pool));

// In the transaction that stores a message of a customer.
kit_jobs::enqueue(conn, Triage::job(job)).await?;
# let _ = worker;
# Ok(())
# }
```
"#
)]

pub mod core;

#[cfg(feature = "db")]
mod classify;
#[cfg(feature = "db")]
mod engine;
#[cfg(feature = "db")]
mod error;
#[cfg(feature = "db")]
mod field;
#[cfg(feature = "db")]
mod readings;
#[cfg(feature = "db")]
mod rules;
#[cfg(feature = "db")]
mod view;

#[cfg(feature = "db")]
pub use db::*;

#[cfg(feature = "db")]
mod db {
    use kit_db::{Migration, ModuleMigrations};
    use kit_tenant::{TableClass, TableEntry};

    pub use crate::engine::{TRIAGE_JOB, TRIAGE_TASK, Triage, TriageJob, Triaged};
    pub use crate::error::TriageError;
    pub use crate::field::{FieldContext, FieldNameTaken, TriageField};
    pub use crate::readings::{
        MAX_LIST, Reading, forget, get, hold_priority, list, release_priority, restart_topic,
        set_topic,
    };
    pub use crate::rules::{
        MAX_PRIORITY_RULES, MAX_RULE_NAME, PriorityRule, PriorityRuleDraft, PriorityRules,
    };
    pub use crate::view::{
        CallOutcome, FACT_CATEGORY, FACT_MOOD, FACT_TEXTS, FACT_TOPIC, HISTORY, TriageApp,
        TriageCall, TriageModel, TriageRead, TriageSettings, TriageView, ViewMessage,
    };

    /// Migrations of the schema `triage`.
    pub static MIGRATIONS: ModuleMigrations = ModuleMigrations::new(
        "triage",
        &[Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        }],
    );

    const fn internal(table: &'static str) -> TableEntry {
        TableEntry {
            schema: "triage",
            table,
            class: TableClass::Global {
                tenant_readable_columns: &[],
            },
        }
    }

    /// The tables of the module for the application's `kit_tenant::TableRegistry`. A tenant transaction reads none
    /// of them.
    pub const TABLES: &[TableEntry] = &[internal("readings"), internal("priority_rules")];
}
