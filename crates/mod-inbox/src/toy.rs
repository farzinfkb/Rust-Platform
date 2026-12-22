//! A small catalog and directory for the unit tests.

use std::sync::Arc;

use chrono::DateTime;
use kit_http::i18n::Locale;
use ports::users::{StaffMember, UserDirectoryPort, UserSummary};
use ports::{PgConnection, PortError, Uuid};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{AudienceFilter, Inbox, InboxCatalog};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Broadcast,
    Staff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Audience {
    /// Holders of the permission `vip`.
    Vip,
}

pub(crate) struct Toy;

impl InboxCatalog for Toy {
    type Kind = Kind;
    type Audience = Audience;
    const LINK_PREFIX: &'static str = "/app/";

    fn kinds() -> &'static [Kind] {
        &[Kind::Broadcast, Kind::Staff]
    }
    fn kind_key(kind: Kind) -> &'static str {
        match kind {
            Kind::Broadcast => "broadcast",
            Kind::Staff => "staff",
        }
    }
    fn broadcast() -> Kind {
        Kind::Broadcast
    }
    fn staff_message() -> Kind {
        Kind::Staff
    }
    fn render(_: Kind, _: &Value, _: Locale) -> (String, String) {
        ("title".to_owned(), "body".to_owned())
    }
    fn audiences() -> &'static [Audience] {
        &[Audience::Vip]
    }
    fn audience_key(_: Audience) -> &'static str {
        "vip"
    }
    fn audience_filter(_: Audience) -> AudienceFilter {
        AudienceFilter::HasPermission("vip")
    }
    fn notification_example() -> Value {
        json!({})
    }
}

/// Knows everybody, since 1970.
pub(crate) struct Everybody;

#[async_trait::async_trait]
impl UserDirectoryPort for Everybody {
    async fn summaries(
        &self,
        _: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError> {
        let user = |id: &Uuid| UserSummary {
            id: *id,
            created_at: DateTime::UNIX_EPOCH,
            status: "active".to_owned(),
            verified_phone: None,
            display_name: None,
            verified_email: None,
        };
        Ok(ids.iter().map(user).collect())
    }

    async fn staff_with_permission(
        &self,
        _: &mut PgConnection,
        _: &str,
    ) -> Result<Vec<StaffMember>, PortError> {
        Ok(vec![])
    }
}

pub(crate) fn inbox(db: kit_db::Db) -> Inbox<Toy> {
    Inbox::new(db, Arc::new(Everybody))
}

#[test]
fn the_toy_catalog_passes_the_checks() {
    assert_eq!(crate::check_catalog::<Toy>(), Ok(()));
}
