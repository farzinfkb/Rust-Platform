//! Answers the customers of a workspace with a model, or drafts an answer for a person to send.
//!
//! - **When**: [`core::decide`] goes through all that can keep the model from answering, in a fixed order, and every
//!   message that is not answered has its reason in the log. One that needs no look at all, such as a late copy or one where
//!   the model is off, gets no job and no entry.
//! - **How**: [`Mode::Auto`](core::Mode::Auto) sends, [`Mode::Suggest`](core::Mode::Suggest) stores a draft and never sends
//!   anything. Each conversation has its mode, or else that of its account.
//! - **Without a model**: a keyword hands the conversation to a person or applies a playbook.
//! - **Too late**: a model takes its time. [`core::stale`] looks again before anything goes out: a person may have
//!   answered, or the customer has written more.
//! - **All or nothing**: the answer, the draft, the log and the event are one transaction, and a message is answered once.
//!
//! # Left to the application
//!
//! - The conversations, the channels, the settings, the prompt, the choice of the model and the log, by [`ReplyApp`].
//! - Tools of its own, for [`Replies::new`]. They act for the customer in [`Turn::job`], whatever the model asks for.
//! - Routes and permissions. All functions take the workspace and find nothing of others.
//! - In the transaction that stores a message of a customer: [`clear_draft`], then [`Replies::schedule`].
//! - A draft says what a customer asked. Delete it with the conversation, by [`forget`].
#![cfg_attr(
    feature = "db",
    doc = r#"
# Example

```no_run
use std::sync::Arc;

use kit_db::sqlx::{PgConnection, PgPool};
use kit_jobs::Worker;
use mod_ai_reply::{Replies, ReplyApp, ReplyJob, clear_draft};
use ports::llm_chat::LlmChatPort;

# async fn example<A: ReplyApp>(
#     app: Arc<A>, llm: Arc<dyn LlmChatPort>, pool: PgPool, conn: &mut PgConnection, job: ReplyJob,
# ) -> Result<(), Box<dyn std::error::Error>> {
let replies = Replies::new(app, llm, Vec::new())?;
let worker = replies.register(Worker::new(pool));

// In the transaction that stores a message of a customer.
clear_draft(conn, job.scope, job.subject).await?;
replies.schedule(conn, job).await?;
# let _ = worker;
# Ok(())
# }
```
"#
)]

pub mod core;

#[cfg(feature = "db")]
mod act;
#[cfg(feature = "db")]
mod app;
#[cfg(feature = "db")]
mod engine;
#[cfg(feature = "db")]
mod error;
#[cfg(feature = "db")]
mod state;
#[cfg(feature = "db")]
mod tools;

#[cfg(feature = "db")]
pub use db::*;

#[cfg(feature = "db")]
mod db {
    use kit_db::{Migration, ModuleMigrations};
    use kit_tenant::{TableClass, TableEntry};

    pub use crate::act::PLAYBOOK_NOTE;
    pub use crate::app::{
        AgentEnd, Answer, FileSent, News, Outcome, ReplyApp, ReplyEvent, ReplyJob, ReplyRun,
        ReplyTurn,
    };
    pub use crate::engine::{FILES_NOTE, REPLY_JOB, Replies};
    pub use crate::error::ReplyError;
    pub use crate::state::{
        MAX_LIST, ReplyState, account_mode, clear_draft, forget, forget_account, get, list,
        pause_until, set_account_mode, set_mode, take_draft,
    };
    pub use crate::tools::{HANDOFF_TOOL, PLAYBOOK_TOOL, Turn};

    /// Migrations of the schema `ai_reply`.
    pub static MIGRATIONS: ModuleMigrations = ModuleMigrations::new(
        "ai_reply",
        &[Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        }],
    );

    const fn internal(table: &'static str) -> TableEntry {
        TableEntry {
            schema: "ai_reply",
            table,
            class: TableClass::Global {
                tenant_readable_columns: &[],
            },
        }
    }

    /// The tables of the module for the application's `kit_tenant::TableRegistry`. A tenant transaction reads none
    /// of them.
    pub const TABLES: &[TableEntry] = &[internal("conversations"), internal("accounts")];
}
