//! Proposals/approvals: a module that owns an object registers a
//! [`ProposalHandler`] for the proposal kinds it understands. `mod-proposals` stores the proposal
//! and the decision; the handler validates and applies the change, so no module ever touches the
//! proposals tables and `mod-proposals` never touches another module's schema.

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde_json::Value;

use crate::{PgConnection, PortError, Uuid};

/// Why a handler refused a proposal. This is a domain outcome (the proposal becomes `failed`, or
/// is refused at creation), not an infrastructure error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposalRejection {
    /// Stable machine code, 1 to 64 characters of `[a-z0-9_.]` (stored as `failure_code`).
    pub code: String,
    /// Field problems: payload field name to field-level error codes (translated by the owning
    /// module's message catalog); the name `_` stands for the payload as a whole. May be empty.
    pub fields: BTreeMap<String, Vec<String>>,
}

impl ProposalRejection {
    /// A rejection with `code` and no field problems.
    pub fn new(code: impl Into<String>) -> Self {
        ProposalRejection {
            code: code.into(),
            fields: BTreeMap::new(),
        }
    }

    /// Adds the error `code` to the payload field `name`; repeated calls accumulate.
    #[must_use]
    pub fn field(mut self, name: impl Into<String>, code: impl Into<String>) -> Self {
        self.fields
            .entry(name.into())
            .or_default()
            .push(code.into());
        self
    }
}

/// A handler call fails either with a domain refusal or with infrastructure trouble. The first
/// is recorded on the proposal (`failed`); the second rolls the decision back (nothing is stored,
/// the caller sees a 500 and may retry).
#[derive(Debug)]
pub enum ProposalError {
    /// The handler refused the change.
    Rejected(ProposalRejection),
    /// Infrastructure failure.
    Port(PortError),
}

impl From<ProposalRejection> for ProposalError {
    fn from(r: ProposalRejection) -> Self {
        ProposalError::Rejected(r)
    }
}

impl From<PortError> for ProposalError {
    fn from(e: PortError) -> Self {
        ProposalError::Port(e)
    }
}

impl From<kit_db::sqlx::Error> for ProposalError {
    fn from(e: kit_db::sqlx::Error) -> Self {
        ProposalError::Port(e.into())
    }
}

/// Implemented by the module that owns the target object, registered in the app-server.
///
/// Both methods run on the caller's connection. `apply` runs inside a savepoint of the decision
/// transaction: a [`ProposalError::Rejected`] undoes everything it wrote, so a refusal never
/// leaves a half-applied change. `validate` must not write.
#[async_trait]
pub trait ProposalHandler: Send + Sync {
    /// The owning module's name, the `target.module` of its proposals (e.g. `catalog`).
    fn module(&self) -> &'static str;

    /// The proposal kinds this handler owns (e.g. `catalog.product_text`). A kind belongs to one
    /// handler; registering it twice is a startup error.
    fn kinds(&self) -> &'static [&'static str];

    /// The permission the approver must also hold for `kind`, the one the owning module asks for
    /// when staff make the same change directly (e.g. `catalog.edit`). `proposals.decide` alone
    /// never applies a change its holder could not make by hand.
    fn decide_permission(&self, kind: &str) -> &'static str;

    /// Checks the payload and that the target still exists and is in a state the change can apply
    /// to. Called when the proposal is created and again right before it is applied.
    async fn validate(
        &self,
        conn: &mut PgConnection,
        kind: &str,
        target_id: Uuid,
        payload: &Value,
    ) -> Result<(), ProposalError>;

    /// Makes the change as `approver` (the staff member who approved it).
    async fn apply(
        &self,
        conn: &mut PgConnection,
        kind: &str,
        target_id: Uuid,
        payload: &Value,
        approver: Uuid,
    ) -> Result<(), ProposalError>;
}
