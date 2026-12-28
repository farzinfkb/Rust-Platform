//! What each workspace spends on AI, with whose keys, how much it may, and which model does what.
//!
//! - **Own keys** of providers, asked about before they are stored, sealed, and never shown again.
//! - **Limits** by day or month, of money and of calls, for everything, one task, one model or all of a vendor. A call that
//!   would pass one is refused before it is sent.
//! - **A ledger** of calls. Each is held at an estimate before it leaves and settled at its cost afterwards, so calls at the
//!   same time count one after the other.
//! - **Warnings**, one in each period, when much of a limit is used.
//! - **A report** of this period and the last one, in money, calls and tokens: by task, by model, by key, and of every limit.
//! - **Rules** that choose the model by what a call is about, over `kit-rules`.
//!
//! [`core`] has the rules of limits as plain functions.
//!
//! # What a limit holds
//!
//! The number of calls is never passed. An amount of money can be: by what the calls in flight cost above their
//! estimates, and by the first call of a period, which always goes. A call that was cut off, by a crash or by whoever
//! waited for it, stays held and counts as estimated, and so does one of which the provider did not say what it cost. A
//! call that failed counts for nothing, unless it timed out or its answer was lost or could not be read: then the
//! provider may well have charged for it.
//!
//! Each request to a provider is a call of its own. [`UsageGate::client_fallbacks`] asks the next provider after a failure,
//! so leave that of the router behind it off: it would tell nobody what the first request cost.
//!
//! # Left to the application
//!
//! - Routes and permissions. All methods take the workspace and find nothing of others.
//! - [`Workspaces`]: the time zone of a workspace, a daily budget for the shared keys, and who hears a warning.
//! - Calls that belong to no workspace. They pass the gate and are written nowhere.
//! - [`AiUsage::prune`], once a day, and [`AiUsage::delete_scope`] when a workspace goes.
#![cfg_attr(
    feature = "db",
    doc = r#"
# Example

```no_run
use std::sync::Arc;
use kit_crypto::Key;
use kit_db::sqlx::PgPool;
use kit_egress::{EgressConfig, Secret};
use kit_llm::{LlmRouter, OpenRouterCatalog, StaticKeys};
use kit_llm::core::ProviderId;
use mod_ai_usage::{AiUsage, KeyVault, TaskSpec, UsageGate, Workspaces};
use ports::llm_catalog::{ModelCatalogPort, ModelNeed};
use ports::llm_chat::LlmChatPort;

struct Shops;

#[async_trait::async_trait]
impl Workspaces for Shops {}

# fn example(
#     pool: PgPool, master: &Key, shared: Secret, asks: LlmRouter, catalog: Arc<dyn ModelCatalogPort>,
#     router: impl Fn(Arc<KeyVault>) -> LlmRouter,
# ) {
let usage = AiUsage::new(&[
    TaskSpec::new("reply", 2_048).needs(ModelNeed::Tools),
    TaskSpec::new("digest", 8_192),
]);
// The key of the application is there for the gateway only; at other providers a workspace needs its own.
let shared = StaticKeys::new().with(ProviderId::OpenRouter, shared);
let keys = Arc::new(KeyVault::new(
    pool.clone(),
    Arc::new(master.derive("ai keys")),
    Arc::new(shared),
    Arc::new(asks),
));
// Everything that asks a model gets this one.
let chat: Arc<dyn LlmChatPort> = Arc::new(UsageGate::new(
    pool,
    usage,
    keys.clone(),
    Arc::new(router(keys)),
    catalog,
    Arc::new(Shops),
));
# let _ = chat;
# }
```
"#
)]

pub mod core;

#[cfg(feature = "db")]
mod account;
#[cfg(feature = "db")]
mod error;
#[cfg(feature = "db")]
mod gate;
#[cfg(feature = "db")]
mod keys;
#[cfg(feature = "db")]
mod ledger;
#[cfg(feature = "db")]
mod limits;
#[cfg(feature = "db")]
mod messages;
#[cfg(feature = "db")]
mod models;
#[cfg(feature = "db")]
mod report;
#[cfg(feature = "db")]
mod rules;

#[cfg(feature = "db")]
pub use db::*;

#[cfg(feature = "db")]
mod db {
    use std::sync::Arc;

    use kit_db::{Migration, ModuleMigrations};
    use kit_tenant::{TableClass, TableEntry};
    use ports::llm_catalog::ModelNeed;

    pub use crate::error::UsageError;
    pub use crate::gate::{
        PLATFORM_BUDGET_RULE, REASON_USAGE_LIMIT, REFUSED_CODE, UNAVAILABLE_CODE, UsageGate,
        UsageWarning, Workspaces,
    };
    pub use crate::keys::{
        KeyInfo, KeySources, KeyState, KeyVault, ProviderAdmin, SecretVault, StoredKey,
    };
    pub use crate::ledger::KEEP_DAYS;
    pub use crate::limits::Limit;
    pub use crate::messages::MESSAGES;
    pub use crate::models::{ModelConfig, ModelSource, Reads, ResolvedModel, SkippedRule, Why};
    pub use crate::report::{
        LimitState, MAX_LINES, PeriodReport, PreviousUse, UsageLine, UsageReport, Window,
    };
    pub use crate::rules::{
        CheckedRule, MAX_MODEL_RULES, MAX_RULE_FALLBACKS, MAX_RULE_NAME, ModelRule, ModelRules,
        RuleDraft, RuleSet,
    };

    /// A kind of work that the application gives to a model.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct TaskSpec {
        pub(crate) name: &'static str,
        pub(crate) max_tokens: u32,
        pub(crate) need: Option<ModelNeed>,
    }

    impl TaskSpec {
        /// With its name and the most that one call may write, in tokens. A call that asks for more gets this much.
        #[must_use]
        pub const fn new(name: &'static str, max_tokens: u32) -> Self {
            Self {
                name,
                max_tokens,
                need: None,
            }
        }

        /// What a model must be able to do for it.
        #[must_use]
        pub const fn needs(mut self, need: ModelNeed) -> Self {
            self.need = Some(need);
            self
        }
    }

    /// The limits and the ledger of all workspaces. Cheap to clone.
    #[derive(Debug, Clone)]
    pub struct AiUsage {
        tasks: Arc<[TaskSpec]>,
    }

    impl AiUsage {
        /// With every task of the application.
        #[must_use]
        pub fn new(tasks: &[TaskSpec]) -> Self {
            Self {
                tasks: tasks.into(),
            }
        }

        pub(crate) fn task(&self, name: &str) -> Option<TaskSpec> {
            self.tasks.iter().find(|task| task.name == name).copied()
        }
    }

    /// Migrations of the schema `ai_usage`.
    pub static MIGRATIONS: ModuleMigrations = ModuleMigrations::new(
        "ai_usage",
        &[
            Migration {
                version: 1,
                name: "init",
                sql: include_str!("../migrations/0001_init.sql"),
            },
            Migration {
                version: 2,
                name: "tokens",
                sql: include_str!("../migrations/0002_tokens.sql"),
            },
            Migration {
                version: 3,
                name: "tokens_valid",
                sql: include_str!("../migrations/0003_tokens_valid.sql"),
            },
            Migration {
                version: 4,
                name: "ledger_report",
                sql: include_str!("../migrations/0004_ledger_report.sql"),
            },
            Migration {
                version: 5,
                name: "ledger_scope",
                sql: include_str!("../migrations/0005_ledger_scope.sql"),
            },
        ],
    );

    /// The tables of the module for the application's `kit_tenant::TableRegistry`. A tenant transaction reads none
    /// of them.
    pub const TABLES: &[TableEntry] = &[
        closed("provider_keys"),
        closed("limits"),
        closed("ledger"),
        closed("sums"),
        closed("warnings"),
        closed("model_rules"),
    ];

    const fn closed(table: &'static str) -> TableEntry {
        TableEntry {
            schema: "ai_usage",
            table,
            class: TableClass::Global {
                tenant_readable_columns: &[],
            },
        }
    }
}
