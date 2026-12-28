use std::fmt;

use kit_db::Redacted;
use ports::PortError;

/// Why something was refused, or failed. After an error the caller rolls its transaction back.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum WebhookError {
    /// The workspace has no such endpoint.
    #[error("no such endpoint")]
    EndpointNotFound,
    /// The workspace has no such delivery.
    #[error("no such delivery")]
    DeliveryNotFound,
    /// An address that cannot be told anything; why, as a stable name.
    #[error("the address cannot be used: {0}")]
    InvalidUrl(&'static str),
    /// A value is empty or too long, or there is no such kind of event.
    #[error("invalid {0}")]
    InvalidField(&'static str),
    /// The workspace has as many endpoints as it may.
    #[error("too many endpoints")]
    TooManyEndpoints,
    /// Nothing is sent to the endpoint.
    #[error("the endpoint is switched off")]
    EndpointOff,
    /// The delivery arrived, or was not tried yet.
    #[error("the delivery cannot be made again")]
    NotRetryable,
    /// The workspace asked for too many tests or repeats in a short time.
    #[error("too many tests or repeats")]
    TooOften {
        /// When the next one is possible, in seconds.
        retry_after: u64,
    },
    /// The secret could not be made, sealed or opened.
    #[error("the vault failed")]
    Vault,
    /// The database failed. Shown without the text of the server, which can quote input; for the same reason this is
    /// no [`source`](std::error::Error::source), which a logger would print in full.
    #[error("database: {}", Redacted(.0))]
    Db(sqlx::Error),
}

/// The name for clients and the text, never what the server of the database said.
impl fmt::Debug for WebhookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WebhookError({}: {self})", self.code().1)
    }
}

impl From<sqlx::Error> for WebhookError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

/// For the calls that other modules make.
impl From<WebhookError> for PortError {
    fn from(error: WebhookError) -> Self {
        Self(error.to_string())
    }
}

impl WebhookError {
    /// A stable name for clients and the HTTP status that goes with it.
    #[must_use]
    pub fn code(&self) -> (u16, &'static str) {
        match self {
            Self::EndpointNotFound => (404, "webhook_endpoint_not_found"),
            Self::DeliveryNotFound => (404, "webhook_delivery_not_found"),
            Self::InvalidUrl(_) => (422, "webhook_url_invalid"),
            Self::InvalidField(_) => (422, "field_invalid"),
            Self::TooManyEndpoints => (409, "webhook_endpoints_limit"),
            Self::EndpointOff => (409, "webhook_endpoint_off"),
            Self::NotRetryable => (409, "webhook_delivery_not_retryable"),
            Self::TooOften { .. } => (429, "webhook_requests_limit"),
            Self::Vault | Self::Db(_) => (500, "internal"),
        }
    }
}
