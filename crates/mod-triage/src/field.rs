//! What an application has read besides: one more value in the same call of the model.

use std::fmt;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_tenant::ScopeId;
use ports::PortError;
use serde_json::Value;
use sqlx::PgConnection;

use crate::TriageView;

/// The names that a field cannot have.
pub(crate) const BUILT_IN: [&str; 8] = [
    "summary", "overview", "mood", "intent", "category", "topic", "score", "reason",
];

/// The conversation that a value was read out of.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct FieldContext {
    /// The workspace.
    pub scope: ScopeId,
    /// The conversation.
    pub subject: Uuid,
    /// The last message that was read.
    pub message: Uuid,
    /// When.
    pub at: DateTime<Utc>,
}

/// One more value that the model reads out of a conversation: who the customer says they are, what they want done.
///
/// It never costs the reading itself: when anything about it fails, only the field is left out, and the log says so.
#[async_trait]
pub trait TriageField: Send + Sync {
    /// Its name in the answer of the model: letters, digits and `_`.
    fn name(&self) -> &'static str;

    /// The JSON schema of its value, which allows `null` for "nothing found". A `description` in it tells the model what to
    /// look for. `None` when the model is not to look for it in this conversation.
    ///
    /// # Errors
    ///
    /// When it cannot be told.
    async fn schema(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        subject: Uuid,
        view: &TriageView,
    ) -> Result<Option<Value>, PortError>;

    /// Checks and cleans what the model wrote, which need not follow the schema. `None` drops it.
    fn check(&self, value: Value) -> Option<Value>;

    /// Stores it. It has a transaction of its own, after that of the reading.
    ///
    /// # Errors
    ///
    /// Any error ends the transaction.
    async fn store(
        &self,
        conn: &mut PgConnection,
        context: FieldContext,
        value: Value,
    ) -> Result<(), PortError>;
}

/// Fields that do not go together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldNameTaken(pub &'static str);

impl fmt::Display for FieldNameTaken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a field of triage cannot be called {:?}", self.0)
    }
}

impl std::error::Error for FieldNameTaken {}
