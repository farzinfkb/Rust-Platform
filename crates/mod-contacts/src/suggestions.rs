//! Who may be the same person. A suggestion merges nobody: somebody decides.

use chrono::{DateTime, Utc};
use kit_api::Cursor;
use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use sqlx::PgConnection;
use sqlx::types::Json;

use crate::contact::{Page, page_size};
use crate::core::{Outcome, Reason, StoredSuggestion, Strength, SuggestionStatus, upsert};
use crate::history::{EventKind, NewEvent};
use crate::{ContactError, Contacts};

/// Most suggestions that one contact shows.
const MAX_OF_CONTACT: i64 = 5;
/// Most characters of what somebody writes about a hint.
const MAX_HINT_CHARS: usize = 300;

/// Two contacts that may be one person.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[non_exhaustive]
pub struct Suggestion {
    /// Its id.
    pub id: Uuid,
    /// The contact with the smaller id.
    pub contact_a_id: Uuid,
    /// The other one.
    pub contact_b_id: Uuid,
    /// That of its strongest reason.
    pub strength: Strength,
    /// What speaks for it, the oldest first.
    #[sqlx(json)]
    pub reasons: Vec<Reason>,
    /// What became of it.
    pub status: SuggestionStatus,
    /// Who dismissed it.
    pub decided_by: Option<Uuid>,
    /// When.
    pub decided_at: Option<DateTime<Utc>>,
    /// When it was made.
    pub created_at: DateTime<Utc>,
    /// When it last changed.
    pub updated_at: DateTime<Utc>,
}

impl Suggestion {
    pub(crate) fn stored(self) -> StoredSuggestion {
        StoredSuggestion {
            id: self.id,
            contact_a_id: self.contact_a_id,
            contact_b_id: self.contact_b_id,
            strength: self.strength,
            reasons: self.reasons,
            status: self.status,
            decided_by: self.decided_by,
            decided_at: self.decided_at,
            created_at: self.created_at,
        }
    }
}

macro_rules! suggestion_columns {
    ($rest:literal) => {
        concat!(
            "SELECT id, contact_a_id, contact_b_id, strength, reasons, status, decided_by, decided_at, created_at,
                    updated_at
               FROM contacts.suggestions ",
            $rest
        )
    };
}
pub(crate) use suggestion_columns;

/// What a new reason did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Suggested {
    /// The suggestion about the two, as it is now.
    pub suggestion: Suggestion,
    /// What happened to it; `None` when the reason said nothing new, or was not enough to open a dismissed one.
    pub outcome: Option<Outcome>,
}

/// How many open suggestions there are.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, sqlx::FromRow)]
#[non_exhaustive]
pub struct SuggestionCounts {
    /// Strong ones.
    pub strong: i64,
    /// Medium ones.
    pub medium: i64,
    /// Weak ones.
    pub weak: i64,
}

/// The order in which two contacts are stored.
pub(crate) fn pair(one: Uuid, other: Uuid) -> (Uuid, Uuid) {
    (one.min(other), one.max(other))
}

/// Stores suggestions about contacts that are there, unless there is one about the two. Returns the ids of
/// those that it stored.
pub(crate) async fn insert_stored(
    conn: &mut PgConnection,
    scope: ScopeId,
    rows: &[StoredSuggestion],
) -> Result<Vec<Uuid>, sqlx::Error> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_scalar(
        r#"INSERT INTO contacts.suggestions
                  (id, scope_id, contact_a_id, contact_b_id, strength, reasons, status, decided_by, decided_at,
                   created_at)
           SELECT v.id, $1, a.id, b.id, v.strength, v.reasons, COALESCE(v.status, 'dismissed'), v."decidedBy",
                  CASE WHEN v.status = 'open' THEN NULL ELSE COALESCE(v."decidedAt", now()) END, v."createdAt"
             FROM jsonb_to_recordset($2)
                  AS v (id uuid, "contactAId" uuid, "contactBId" uuid, strength text, reasons jsonb, status text,
                        "decidedBy" uuid, "decidedAt" timestamptz, "createdAt" timestamptz)
             JOIN contacts.contacts a ON a.id = v."contactAId" AND a.scope_id = $1
             JOIN contacts.contacts b ON b.id = v."contactBId" AND b.scope_id = $1
           ON CONFLICT DO NOTHING RETURNING id"#,
    )
    .bind(scope.as_uuid())
    .bind(Json(rows))
    .fetch_all(conn)
    .await
}

impl Contacts {
    /// The open suggestions of a workspace, those that changed last first. `limit` is at most
    /// [`MAX_PAGE`](crate::MAX_PAGE).
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn suggestions(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        strength: Option<Strength>,
        cursor: Option<&Cursor>,
        limit: u32,
    ) -> Result<Page<Suggestion>, ContactError> {
        let limit = page_size(limit);
        // One text for each, so that the index of the strength is used.
        let query = if let Some(strength) = strength {
            sqlx::query_as(suggestion_columns!(
                "WHERE scope_id = $1 AND status = 'open' AND ($2::timestamptz IS NULL OR (updated_at, id) < ($2, $3))
                   AND strength = $5
                 ORDER BY updated_at DESC, id DESC LIMIT $4"
            ))
            .bind(scope.as_uuid())
            .bind(cursor.map(|cursor| cursor.at))
            .bind(cursor.map(|cursor| cursor.id))
            .bind(limit + 1)
            .bind(strength)
        } else {
            sqlx::query_as(suggestion_columns!(
                "WHERE scope_id = $1 AND status = 'open' AND ($2::timestamptz IS NULL OR (updated_at, id) < ($2, $3))
                 ORDER BY updated_at DESC, id DESC LIMIT $4"
            ))
            .bind(scope.as_uuid())
            .bind(cursor.map(|cursor| cursor.at))
            .bind(cursor.map(|cursor| cursor.id))
            .bind(limit + 1)
        };
        let rows = query.fetch_all(conn).await?;
        Ok(Page::cut(rows, limit, |row: &Suggestion| {
            Cursor::after(row.updated_at, row.id)
        }))
    }

    /// The open suggestions about a contact that are worth a look beside it, so none that is weak: the strongest five.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn suggestions_of(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
    ) -> Result<Vec<Suggestion>, ContactError> {
        Ok(sqlx::query_as(suggestion_columns!(
            "WHERE scope_id = $1 AND (contact_a_id = $2 OR contact_b_id = $2) AND status = 'open' AND strength <> 'weak'
             ORDER BY strength = 'strong' DESC, updated_at DESC, id DESC LIMIT $3"
        ))
        .bind(scope.as_uuid())
        .bind(contact)
        .bind(MAX_OF_CONTACT)
        .fetch_all(conn)
        .await?)
    }

    /// How many open suggestions a workspace has.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn suggestion_counts(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
    ) -> Result<SuggestionCounts, ContactError> {
        Ok(sqlx::query_as(
            "SELECT count(*) FILTER (WHERE strength = 'strong') AS strong,
                    count(*) FILTER (WHERE strength = 'medium') AS medium,
                    count(*) FILTER (WHERE strength = 'weak') AS weak
               FROM contacts.suggestions WHERE scope_id = $1 AND status = 'open'",
        )
        .bind(scope.as_uuid())
        .fetch_one(conn)
        .await?)
    }

    /// Says that two contacts are different people. Only a stronger reason of another kind opens the suggestion again.
    /// Returns it, and whether it was open.
    ///
    /// # Errors
    ///
    /// - [`ContactError::SuggestionNotFound`]: the workspace has none with this id.
    /// - A database error.
    pub async fn dismiss_suggestion(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        suggestion: Uuid,
        actor: crate::Actor,
    ) -> Result<(Suggestion, bool), ContactError> {
        let row: Option<Suggestion> = sqlx::query_as(suggestion_columns!(
            "WHERE id = $1 AND scope_id = $2 FOR UPDATE"
        ))
        .bind(suggestion)
        .bind(scope.as_uuid())
        .fetch_optional(&mut *conn)
        .await?;
        let mut row = row.ok_or(ContactError::SuggestionNotFound)?;
        if row.status == SuggestionStatus::Dismissed {
            return Ok((row, false));
        }
        let (at, name_a, name_b): (DateTime<Utc>, String, String) = sqlx::query_as(
            "UPDATE contacts.suggestions s
                SET status = 'dismissed', decided_by = $2, decided_at = now(), updated_at = now()
               FROM contacts.contacts a, contacts.contacts b
              WHERE s.id = $1 AND a.id = s.contact_a_id AND b.id = s.contact_b_id
             RETURNING s.decided_at, a.display_name, b.display_name",
        )
        .bind(suggestion)
        .bind(actor.user())
        .fetch_one(&mut *conn)
        .await?;
        let event = NewEvent {
            kind: EventKind::SuggestionDismissed,
            actor,
            contact: (row.contact_a_id, &name_a),
            other: Some((row.contact_b_id, &name_b)),
            identities: &[],
            suggestion: Some(suggestion),
            snapshot: None,
            named: &[],
        };
        event.record(conn, scope).await?;
        row.status = SuggestionStatus::Dismissed;
        row.decided_by = actor.user();
        row.decided_at = Some(at);
        row.updated_at = at;
        Ok((row, true))
    }

    /// Somebody of the team says that two contacts are one person: a reason `operator_hint` of medium strength.
    ///
    /// # Errors
    ///
    /// - [`ContactError::InvalidField`]: the note is longer than 300 characters.
    /// - Those of [`suggest`](Self::suggest).
    pub async fn hint(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        (contact, other): (Uuid, Uuid),
        user: Uuid,
        note: Option<&str>,
    ) -> Result<Suggested, ContactError> {
        let note = note.map(str::trim).filter(|note| !note.is_empty());
        if note.is_some_and(|note| note.chars().count() > MAX_HINT_CHARS || note.contains('\0')) {
            return Err(ContactError::InvalidField("note"));
        }
        let mut reason = Reason::new("operator_hint", crate::matching::now());
        reason.value = Some(user.to_string());
        reason.user_id = Some(user);
        reason.note = note.map(str::to_owned);
        self.suggest(conn, scope, (contact, other), reason, Strength::Medium)
            .await
    }

    /// Adds a reason why two contacts may be one person. For reasons of the application, with kinds of its own.
    ///
    /// # Errors
    ///
    /// - [`ContactError::SameContact`], [`ContactError::ContactNotFound`]
    /// - [`ContactError::Protected`]: one of them can never be merged.
    /// - A database error.
    pub async fn suggest(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contacts: (Uuid, Uuid),
        reason: Reason,
        strength: Strength,
    ) -> Result<Suggested, ContactError> {
        let code: Option<String> = sqlx::query_scalar(
            "SELECT protected_code FROM contacts.contacts
              WHERE id = ANY ($1) AND scope_id = $2 AND protected_code IS NOT NULL LIMIT 1",
        )
        .bind([contacts.0, contacts.1])
        .bind(scope.as_uuid())
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(code) = code {
            return Err(ContactError::Protected(code));
        }
        add_reasons(conn, scope, contacts, &[(reason, strength)]).await
    }
}

/// Stores reasons, at least one, about two contacts.
pub(crate) async fn add_reasons(
    conn: &mut PgConnection,
    scope: ScopeId,
    (one, other): (Uuid, Uuid),
    reasons: &[(Reason, Strength)],
) -> Result<Suggested, ContactError> {
    if one == other {
        return Err(ContactError::SameContact);
    }
    let (a, b) = pair(one, other);
    // Neither is merged away before the end of the transaction.
    let there = sqlx::query(
        "SELECT FROM contacts.contacts WHERE id = ANY ($1) AND scope_id = $2 ORDER BY id FOR KEY SHARE",
    )
    .bind([a, b])
    .bind(scope.as_uuid())
    .fetch_all(&mut *conn)
    .await?;
    if there.len() != 2 {
        return Err(ContactError::ContactNotFound);
    }
    // When another transaction stores the first one about them, the second look finds it.
    for _ in 0..2 {
        let old: Option<Suggestion> = sqlx::query_as(suggestion_columns!(
            "WHERE scope_id = $1 AND contact_a_id = $2 AND contact_b_id = $3 FOR UPDATE"
        ))
        .bind(scope.as_uuid())
        .bind(a)
        .bind(b)
        .fetch_optional(&mut *conn)
        .await?;
        let known = old.as_ref();
        let known = known.map(|old| (old.status, old.strength, old.reasons.as_slice()));
        let Some(next) = upsert(known, reasons) else {
            let suggestion = old.ok_or(ContactError::Changed)?;
            return Ok(Suggested {
                suggestion,
                outcome: None,
            });
        };
        let stored: Option<Suggestion> = sqlx::query_as(
            "INSERT INTO contacts.suggestions AS s (id, scope_id, contact_a_id, contact_b_id, strength, reasons)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (scope_id, contact_a_id, contact_b_id) DO UPDATE
                SET strength = excluded.strength, reasons = excluded.reasons, status = 'open', decided_by = NULL,
                    decided_at = NULL, updated_at = now()
              WHERE s.id = $7
             RETURNING id, contact_a_id, contact_b_id, strength, reasons, status, decided_by, decided_at, created_at,
                       updated_at",
        )
        .bind(new_id())
        .bind(scope.as_uuid())
        .bind(a)
        .bind(b)
        .bind(next.strength)
        .bind(Json(&next.reasons))
        .bind(old.map(|old| old.id))
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(suggestion) = stored {
            return Ok(Suggested {
                suggestion,
                outcome: Some(next.outcome),
            });
        }
    }
    Err(ContactError::Changed)
}
