//! What happened in a workspace, for whoever wants to know: webhooks, automations, a feed for programs.
//!
//! The module that keeps events asks every [`EventConsumer`] whether it wants one and hands it over in the transaction
//! of the change. Who writes events knows none of the consumers.

use std::fmt;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::tenancy::ScopeId;
use crate::{PgConnection, PortError, Uuid};

/// Something that happened.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct DomainEvent {
    /// Its id, by which a receiver knows one that comes twice.
    pub id: Uuid,
    /// What happened, such as `message.received`.
    pub kind: String,
    /// Whether it may leave the application. Others are for its own consumers.
    pub public: bool,
    /// What it happened to.
    pub subject: Option<Uuid>,
    /// What a receiver is told. Never holds a secret.
    pub data: Value,
    /// When.
    pub at: DateTime<Utc>,
}

impl DomainEvent {
    /// A public event about nothing in particular.
    #[must_use]
    pub fn new(id: Uuid, kind: impl Into<String>, data: Value, at: DateTime<Utc>) -> Self {
        Self {
            id,
            kind: kind.into(),
            public: true,
            subject: None,
            data,
            at,
        }
    }
}

/// Without the data, which can be about people.
impl fmt::Debug for DomainEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DomainEvent")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}

/// Somebody who wants to know what happens. Both methods run in the transaction of the change, so they are quick and
/// talk to nobody: what takes time is a job that they enqueue there.
#[async_trait]
pub trait EventConsumer: Send + Sync {
    /// Whether it wants events of this kind in this workspace now. An event that nobody wants is not kept.
    ///
    /// An answer from a cache loses the events between a change of the settings and the end of the cache.
    ///
    /// # Errors
    ///
    /// Any error ends the change that the event is about.
    async fn wants(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        kind: &str,
    ) -> Result<bool, PortError>;

    /// One that it wants. Consumers that read the events later have nothing to do here.
    ///
    /// # Errors
    ///
    /// Any error ends the change that the event is about.
    async fn recorded(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        event: &DomainEvent,
    ) -> Result<(), PortError> {
        let _ = (conn, scope, event);
        Ok(())
    }
}
