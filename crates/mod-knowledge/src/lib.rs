//! What a workspace taught its AI.
//!
//! - **Common questions**: a question, its answer, and keywords that get the answer without a model.
//! - **Playbooks**: what to do in a certain case. The model follows a text, the customer gets files, or a person takes over.
//!   Those that need no model apply by keyword too.
//! - **Suggestions**: drafts of both, from a model or a report, that a person accepts or dismisses.
//!
//! [`core`] checks entries and finds the one that a text asks for. [`Knowledge`] keeps them. Both compare words as
//! `kit_rules::match_key` does, so Persian and Arabic letter forms and spaces do not matter.
//!
//! # Left to the application
//!
//! - Routes and permissions. All methods take the workspace and find nothing of others.
//! - The files, with [`AssetRefs`]. Before it deletes one it locks its row and asks
//!   [`Knowledge::playbooks_with_asset`], in one transaction.
//! - Prices. They change too often, and a wrong one costs money: read them where they are kept.
//! - A suggestion can quote a customer. [`Knowledge::forget_source`] deletes those from a conversation that is erased.
#![cfg_attr(
    feature = "db",
    doc = r#"
# Example

```no_run
use kit_db::sqlx::PgConnection;
use kit_tenant::ScopeId;
use mod_knowledge::core::{PlaybookAction, match_faq, match_playbook};
use mod_knowledge::{Knowledge, KnowledgeError};

# async fn example(
#     conn: &mut PgConnection, scope: ScopeId, knowledge: &Knowledge, text: &str,
# ) -> Result<(), KnowledgeError> {
let playbooks = knowledge.playbooks_in_use(conn, scope).await?;
if let Some((playbook, _)) = match_playbook(text, &playbooks) {
    // Send its text and files, or hand over.
    let hand_over = playbook.draft.action == PlaybookAction::Hold;
# let _ = hand_over;
} else if let Some((item, _)) = match_faq(text, &knowledge.faq_in_use(conn, scope).await?) {
    // Send the answer. No model was asked.
    println!("{}", item.draft.answer);
}
# Ok(())
# }
```
"#
)]

pub mod core;

#[cfg(feature = "db")]
mod entries;
#[cfg(feature = "db")]
mod error;
#[cfg(feature = "db")]
mod suggestions;

#[cfg(feature = "db")]
pub use db::*;

#[cfg(feature = "db")]
mod db {
    use std::fmt;
    use std::sync::Arc;

    use async_trait::async_trait;
    use kit_db::{Migration, ModuleMigrations, Uuid};
    use kit_tenant::{ScopeId, TableClass, TableEntry};
    use ports::PortError;
    use sqlx::PgConnection;

    pub use crate::entries::{MAX_FAQ, MAX_PLAYBOOKS};
    pub use crate::error::KnowledgeError;
    pub use crate::suggestions::{
        Accepted, DISMISSED_DAYS, MAX_OPEN, OpenSuggestion, Suggested, SuggestionDraft,
    };

    /// The files that playbooks send.
    #[async_trait]
    pub trait AssetRefs: Send + Sync {
        /// Whether the workspace has all these files; never called without any. Lock their rows with `FOR SHARE`, so that
        /// none is deleted before the transaction has ended.
        ///
        /// # Errors
        ///
        /// When it cannot be told.
        async fn exist(
            &self,
            conn: &mut PgConnection,
            scope: ScopeId,
            ids: &[Uuid],
        ) -> Result<bool, PortError>;
    }

    /// The knowledge of all workspaces. Cheap to clone.
    #[derive(Clone)]
    pub struct Knowledge {
        pub(crate) assets: Arc<dyn AssetRefs>,
    }

    impl fmt::Debug for Knowledge {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Knowledge").finish_non_exhaustive()
        }
    }

    impl Knowledge {
        /// With the files of the application.
        #[must_use]
        pub fn new(assets: Arc<dyn AssetRefs>) -> Self {
            Self { assets }
        }
    }

    /// Migrations of the schema `knowledge`.
    pub static MIGRATIONS: ModuleMigrations = ModuleMigrations::new(
        "knowledge",
        &[Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        }],
    );

    const fn internal(table: &'static str) -> TableEntry {
        TableEntry {
            schema: "knowledge",
            table,
            class: TableClass::Global {
                tenant_readable_columns: &[],
            },
        }
    }

    /// The tables of the module for the application's `kit_tenant::TableRegistry`. A tenant transaction reads none
    /// of them.
    pub const TABLES: &[TableEntry] = &[
        internal("faq_items"),
        internal("playbooks"),
        internal("suggestions"),
    ];
}
