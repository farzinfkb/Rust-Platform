//! Who decided what about whom.

use std::fmt;

use chrono::{DateTime, Utc};
use kit_api::Cursor;
use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use serde_json::Value;
use sqlx::{PgConnection, PgPool};

use crate::contact::{Page, page_size};
use crate::core::{MERGE_UNDO_DAYS, undo_window_open};
use crate::{ContactError, Contacts};

/// Who does something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor {
    /// A person of the team.
    User(Uuid),
    /// The application on its own.
    System,
}

impl Actor {
    pub(crate) const fn user(self) -> Option<Uuid> {
        match self {
            Self::User(user) => Some(user),
            Self::System => None,
        }
    }
}

/// What happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
#[non_exhaustive]
pub enum EventKind {
    /// The other contact became part of this one.
    Merged,
    /// This contact came back out of the other one.
    MergeUndone,
    /// This contact was made for an identity of the other one.
    IdentitySplit,
    /// This contact got an identity of the other one.
    IdentityMoved,
    /// An identity joined this contact because of its phone number.
    AutoLinked,
    /// Somebody said that the two are different people.
    SuggestionDismissed,
}

/// An entry of the history.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContactEvent {
    /// Its id.
    pub id: Uuid,
    /// What happened.
    pub kind: EventKind,
    /// Whether a person did it, and not the application.
    pub by_user: bool,
    /// That person; `None` as well when they are gone.
    pub user_id: Option<Uuid>,
    /// The contact it is about.
    pub contact_id: Uuid,
    /// Its name at that time.
    pub contact_name: String,
    /// The other contact and its name at that time.
    pub other: Option<(Uuid, String)>,
    /// The identities it is about.
    pub identity_ids: Vec<Uuid>,
    /// The suggestion that led to it.
    pub suggestion_id: Option<Uuid>,
    /// Whether [`Contacts::undo_merge`] is possible, as far as the history knows.
    pub undoable: bool,
    /// When a merge was undone.
    pub undone_at: Option<DateTime<Utc>>,
    /// The entry of the undo.
    pub undone_by_event_id: Option<Uuid>,
    /// When it happened.
    pub created_at: DateTime<Utc>,
}

/// Without the names.
impl fmt::Debug for ContactEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContactEvent")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("contact_id", &self.contact_id)
            .finish_non_exhaustive()
    }
}

#[derive(sqlx::FromRow)]
struct EventRow {
    id: Uuid,
    kind: EventKind,
    by_user: bool,
    actor_user_id: Option<Uuid>,
    contact_id: Uuid,
    contact_name: String,
    other_contact_id: Option<Uuid>,
    other_contact_name: Option<String>,
    identity_ids: Vec<Uuid>,
    suggestion_id: Option<Uuid>,
    has_snapshot: bool,
    undone_at: Option<DateTime<Utc>>,
    undone_by_event_id: Option<Uuid>,
    created_at: DateTime<Utc>,
    now: DateTime<Utc>,
}

impl From<EventRow> for ContactEvent {
    fn from(row: EventRow) -> Self {
        Self {
            undoable: row.kind == EventKind::Merged
                && row.has_snapshot
                && row.undone_at.is_none()
                && undo_window_open(row.created_at, row.now),
            id: row.id,
            kind: row.kind,
            by_user: row.by_user,
            user_id: row.actor_user_id,
            contact_id: row.contact_id,
            contact_name: row.contact_name,
            other: row.other_contact_id.zip(row.other_contact_name),
            identity_ids: row.identity_ids,
            suggestion_id: row.suggestion_id,
            undone_at: row.undone_at,
            undone_by_event_id: row.undone_by_event_id,
            created_at: row.created_at,
        }
    }
}

/// An entry to write.
pub(crate) struct NewEvent<'a> {
    pub(crate) kind: EventKind,
    pub(crate) actor: Actor,
    pub(crate) contact: (Uuid, &'a str),
    pub(crate) other: Option<(Uuid, &'a str)>,
    pub(crate) identities: &'a [Uuid],
    pub(crate) suggestion: Option<Uuid>,
    pub(crate) snapshot: Option<Value>,
    /// Whom the snapshot names: [`MergeSnapshot::named`](crate::core::MergeSnapshot::named).
    pub(crate) named: &'a [Uuid],
}

impl NewEvent<'_> {
    /// Writes it and returns its id.
    pub(crate) async fn record(
        self,
        conn: &mut PgConnection,
        scope: ScopeId,
    ) -> Result<Uuid, sqlx::Error> {
        let id = new_id();
        let user = self.actor.user();
        sqlx::query(
            "INSERT INTO contacts.events
                    (id, scope_id, kind, actor_kind, actor_user_id, contact_id, contact_name, other_contact_id,
                     other_contact_name, identity_ids, suggestion_id, snapshot, snapshot_names)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
        )
        .bind(id)
        .bind(scope.as_uuid())
        .bind(self.kind)
        .bind(if user.is_some() { "user" } else { "system" })
        .bind(user)
        .bind(self.contact.0)
        .bind(self.contact.1)
        .bind(self.other.map(|(id, _)| id))
        .bind(self.other.map(|(_, name)| name))
        .bind(self.identities)
        .bind(self.suggestion)
        .bind(self.snapshot)
        .bind(self.named)
        .execute(conn)
        .await?;
        Ok(id)
    }
}

macro_rules! events_of {
    ($side:literal) => {
        concat!(
            "(SELECT id, kind, actor_kind = 'user' AS by_user, actor_user_id, contact_id, contact_name, other_contact_id,
                     other_contact_name, identity_ids, suggestion_id, snapshot IS NOT NULL AS has_snapshot, undone_at,
                     undone_by_event_id, created_at, now() AS now
                FROM contacts.events
               WHERE scope_id = $1 AND ",
            $side,
            " = $2 AND ($3::timestamptz IS NULL OR (created_at, id) < ($3, $4))
               ORDER BY created_at DESC, id DESC LIMIT $5)"
        )
    };
}

impl Contacts {
    /// The history of a contact, the newest first: what it is about and what it was the other side of. A contact that
    /// was merged away has one, too. `limit` is at most [`MAX_PAGE`](crate::MAX_PAGE).
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn history(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
        cursor: Option<&Cursor>,
        limit: u32,
    ) -> Result<Page<ContactEvent>, ContactError> {
        let limit = page_size(limit);
        // Each side has an index in this order. No entry has one contact on both sides.
        let rows: Vec<EventRow> = sqlx::query_as(concat!(
            events_of!("contact_id"),
            " UNION ALL ",
            events_of!("other_contact_id"),
            " ORDER BY created_at DESC, id DESC LIMIT $5"
        ))
        .bind(scope.as_uuid())
        .bind(contact)
        .bind(cursor.map(|cursor| cursor.at))
        .bind(cursor.map(|cursor| cursor.id))
        .bind(limit + 1)
        .fetch_all(conn)
        .await?;
        let events = rows.into_iter().map(ContactEvent::from).collect();
        Ok(Page::cut(events, limit, |event: &ContactEvent| {
            Cursor::after(event.created_at, event.id)
        }))
    }

    /// Deletes what the history keeps for the undo of at most `limit` merges that are too old for it, and the numbers of
    /// contacts that were linked as long ago. Returns how many there were. The entries themselves stay. A source for a
    /// `kit_jobs::DueSweep`, once a day.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn prune_snapshots(&self, pool: &PgPool, limit: i64) -> Result<u64, sqlx::Error> {
        let done = sqlx::query(
            "UPDATE contacts.events SET snapshot = NULL, snapshot_names = '{}'
              WHERE id = ANY (ARRAY(
                  SELECT id FROM contacts.events
                   WHERE snapshot IS NOT NULL AND kind IN ('merged', 'auto_linked')
                     AND created_at <= now() - make_interval(hours => $1)
                   ORDER BY created_at LIMIT $2 FOR UPDATE SKIP LOCKED))",
        )
        .bind(i32::try_from(MERGE_UNDO_DAYS * 24).unwrap_or(i32::MAX))
        .bind(limit)
        .execute(pool)
        .await?;
        Ok(done.rows_affected())
    }
}
