//! Contracts between domain modules. A module never reads another module's schema; it calls
//! the other module through a trait here, by id. Calls take `&mut PgConnection` so that one
//! database transaction can span modules (e.g. debit the wallet and mark an invoice paid
//! atomically). Implementations live in the owning module; app-server wires them.

pub mod account;
pub mod activity;
pub mod audit;
pub mod catalog;
pub mod contacts;
pub mod dashboard;
pub mod events;
pub mod fx;
pub mod kyc;
pub mod llm;
pub mod llm_catalog;
pub mod llm_chat;
pub mod media;
pub mod orders;
pub mod payments;
pub mod proposals;
pub mod rates;
pub mod settings;
pub mod stock;
pub mod support;
pub mod tenancy;
pub mod tickets;
pub mod users;
pub mod vouchers;
pub mod wallet;

use std::fmt;

pub use kit_db::Uuid;
pub use kit_db::sqlx::PgConnection;

/// What a ledger entry, payment or event is about: a generic reference.
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct Subject {
    /// e.g. `invoice`, `order`, `topup`, `adjustment`, `referral`.
    pub kind: String,
    /// Id of the referenced object, in the schema of the module that `kind` points to.
    pub id: Uuid,
}

impl Subject {
    /// A reference to the object `id` of type `kind`.
    pub fn new(kind: impl Into<String>, id: Uuid) -> Self {
        Subject {
            kind: kind.into(),
            id,
        }
    }
}

/// Infrastructure failure inside a port call (domain outcomes are typed per port).
#[derive(Debug)]
pub struct PortError(pub String);

impl fmt::Display for PortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PortError {}

/// Log redaction: the text is that of [`kit_db::Redacted`].
impl From<kit_db::sqlx::Error> for PortError {
    fn from(e: kit_db::sqlx::Error) -> Self {
        PortError(kit_db::Redacted(&e).to_string())
    }
}

#[cfg(test)]
mod tests {
    use kit_db::sqlx::Error;

    use super::*;

    #[test]
    fn a_sql_error_becomes_its_redacted_text() {
        let decode = Error::ColumnDecode {
            index: "status".into(),
            source: "unknown variant `private`".into(),
        };
        let text = PortError::from(decode).to_string();
        assert!(
            text.contains("status") && !text.contains("private"),
            "{text}"
        );
        // Connection and pool errors keep their own text.
        let kept = Error::PoolTimedOut.to_string();
        assert_eq!(PortError::from(Error::PoolTimedOut).0, kept);
    }
}
