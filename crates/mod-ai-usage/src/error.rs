use std::fmt;

use kit_db::Redacted;
use ports::PortError;
use ports::llm_catalog::ModelNeed;

/// Why something was refused, or failed. After an error the caller rolls its transaction back.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum UsageError {
    /// The workspace has no key of its own for this provider.
    #[error("no key is stored")]
    KeyNotSet,
    /// This is no key, or the provider does not know it.
    #[error("the provider does not know the key")]
    KeyInvalid,
    /// The key works, but it may not do this.
    #[error("the key may not do this")]
    KeyLimited,
    /// The provider did not answer.
    #[error("the provider did not answer")]
    ProviderUnreachable,
    /// A value is empty, too long or out of range, or there is no such task.
    #[error("invalid {0}")]
    InvalidField(&'static str),
    /// Two limits are for the same task, model and period.
    #[error("two limits are about the same")]
    DuplicateLimit,
    /// More limits than a workspace may have.
    #[error("too many limits")]
    TooManyLimits,
    /// The workspace has no such rule.
    #[error("no such rule")]
    RuleNotFound,
    /// Another rule is called the same.
    #[error("the name is taken")]
    RuleNameTaken,
    /// The workspace has as many rules as it may.
    #[error("too many rules")]
    TooManyRules,
    /// An order must name every rule once.
    #[error("the order does not name every rule once")]
    OrderMismatch,
    /// There is no such model.
    #[error("there is no model {0}")]
    ModelUnknown(String),
    /// The model cannot do what the task needs.
    #[error("the model {model} cannot do this")]
    ModelLacks {
        /// Its route.
        model: String,
        /// What it cannot do.
        need: ModelNeed,
    },
    /// The key could not be sealed or opened.
    #[error("the vault failed")]
    Vault,
    /// The database failed. Shown without the text of the server, which can quote input; for the same reason this is
    /// no [`source`](std::error::Error::source), which a logger would print in full.
    #[error("database: {}", Redacted(.0))]
    Db(sqlx::Error),
}

/// The name for clients and the text, never what the server of the database said.
impl fmt::Debug for UsageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "UsageError({}: {self})", self.code().1)
    }
}

impl From<sqlx::Error> for UsageError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

/// For the calls that other modules make.
impl From<UsageError> for PortError {
    fn from(error: UsageError) -> Self {
        Self(error.to_string())
    }
}

impl UsageError {
    /// A stable name for clients and the HTTP status that goes with it.
    #[must_use]
    pub fn code(&self) -> (u16, &'static str) {
        match self {
            Self::KeyNotSet => (404, "ai_key_not_set"),
            Self::KeyInvalid => (422, "ai_key_invalid"),
            Self::KeyLimited => (409, "ai_key_limited"),
            Self::ProviderUnreachable => (503, "ai_provider_unreachable"),
            Self::InvalidField(_) => (422, "field_invalid"),
            Self::DuplicateLimit => (422, "ai_limit_duplicate"),
            Self::TooManyLimits => (422, "ai_limits_limit"),
            Self::RuleNotFound => (404, "ai_rule_not_found"),
            Self::RuleNameTaken => (409, "ai_rule_name_taken"),
            Self::TooManyRules => (409, "ai_rules_limit"),
            Self::OrderMismatch => (409, "ai_rule_order_mismatch"),
            Self::ModelUnknown(_) => (422, "ai_model_unknown"),
            Self::ModelLacks { .. } => (422, "ai_model_unsuited"),
            Self::Vault | Self::Db(_) => (500, "internal"),
        }
    }
}
