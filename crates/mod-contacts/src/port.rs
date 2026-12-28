//! What a module that receives messages needs of this one.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use ports::PortError;
use ports::contacts::{ContactHint, ContactResolution, ContactsPort};
use serde_json::json;
use sqlx::PgConnection;

use crate::contact::insert;
use crate::core::{Fields, phone_digits};
use crate::history::{EventKind, NewEvent};
use crate::split::{name_of, picture};
use crate::{Actor, ContactError, Contacts};

/// How often a contact can vanish before a new one is made.
const ATTEMPTS: usize = 3;

#[async_trait]
impl ContactsPort for Contacts {
    /// The oldest contact with the phone number, unless it is protected, or a new one.
    async fn resolve_for_identity(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        hint: &ContactHint,
    ) -> Result<ContactResolution, PortError> {
        let digits = hint.phone.as_deref().and_then(phone_digits);
        if let Some(digits) = &digits
            && let Some(contact) = held_with_number(conn, scope, digits).await?
        {
            return Ok(ContactResolution::Existing {
                contact,
                matched_digits: Some(digits.clone()),
            });
        }
        let phone = hint.phone.as_deref().filter(|_| digits.is_some());
        let fields = Fields {
            display_name: name_of(
                hint.name.as_deref(),
                hint.username.as_deref(),
                &hint.external_id,
            ),
            phone: phone.map(|phone| phone.trim().chars().take(100).collect()),
            avatar_url: picture(hint.avatar_url.as_deref()),
            ..Fields::default()
        };
        let id = new_id();
        insert(conn, scope, id, &fields, None).await?;
        self.match_later(conn, scope, &[id]).await?;
        Ok(ContactResolution::Created(id))
    }

    async fn touch_activity(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
        at: DateTime<Utc>,
    ) -> Result<(), PortError> {
        sqlx::query(
            "UPDATE contacts.contacts SET last_activity_at = $3, updated_at = now()
              WHERE id = $1 AND scope_id = $2 AND (last_activity_at IS NULL OR last_activity_at < $3)",
        )
        .bind(contact)
        .bind(scope.as_uuid())
        .bind(at)
        .execute(conn)
        .await?;
        Ok(())
    }

    async fn record_auto_link(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
        identity: Uuid,
        matched_digits: &str,
    ) -> Result<(), PortError> {
        let found = self.get(conn, scope, contact).await?;
        let event = NewEvent {
            kind: EventKind::AutoLinked,
            actor: Actor::System,
            contact: (contact, &found.display_name),
            other: None,
            identities: &[identity],
            suggestion: None,
            snapshot: Some(json!({"phoneDigits": matched_digits})),
            named: &[],
        };
        event.record(conn, scope).await?;
        Ok(())
    }
}

/// The oldest contact with this number, locked: its activity is written next, and nobody merges it before.
async fn held_with_number(
    conn: &mut PgConnection,
    scope: ScopeId,
    digits: &str,
) -> Result<Option<Uuid>, ContactError> {
    for _ in 0..ATTEMPTS {
        let found: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM contacts.contacts
              WHERE scope_id = $1 AND phone_digits = $2 AND protected_code IS NULL
              ORDER BY created_at, id LIMIT 1",
        )
        .bind(scope.as_uuid())
        .bind(digits)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(found) = found else {
            return Ok(None);
        };
        // While this waited for a merge, the contact may have gone, or lost its number.
        let held = sqlx::query_scalar(
            "SELECT id FROM contacts.contacts
              WHERE id = $1 AND phone_digits = $2 AND protected_code IS NULL FOR NO KEY UPDATE",
        )
        .bind(found)
        .bind(digits)
        .fetch_optional(&mut *conn)
        .await?;
        if held.is_some() {
            return Ok(held);
        }
    }
    Ok(None)
}
