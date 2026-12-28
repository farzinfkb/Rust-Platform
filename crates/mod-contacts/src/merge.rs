//! Two contacts become one.

use std::collections::BTreeMap;

use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use ports::contacts::ChannelIdentity;
use sqlx::PgConnection;
use sqlx::types::Json;

use crate::contact::{Contact, hold, write};
use crate::core::{
    AcceptedSuggestion, Dismissed, MergeSnapshot, MovedTags, Picks, SourceFields, StoredSuggestion,
    SuggestionStatus, merged_fields,
};
use crate::history::{EventKind, NewEvent};
use crate::suggestions::{Suggestion, insert_stored, pair, suggestion_columns};
use crate::{Actor, ContactError, Contacts};

/// How a merge goes.
#[derive(Debug, Clone, Default)]
pub struct MergeOptions {
    /// Which values the contact keeps. A field without a choice keeps the value of the one that stays.
    pub picks: Picks,
    /// The suggestion that this accepts. `None` for the open one about the two, if there is one.
    pub suggestion: Option<Uuid>,
}

/// What a merge did.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Merged {
    /// The contact that stays, as it is now.
    pub contact: Contact,
    /// The entry of the history, with which the merge can be undone.
    pub event: Uuid,
    /// The rows that moved, by [`name`](ports::contacts::FollowsContact::name).
    pub moved: BTreeMap<String, Vec<Uuid>>,
}

/// The two contacts of a merge, or `None` for one that is gone.
pub(crate) fn both(mut held: Vec<Contact>, first: Uuid) -> Option<(Contact, Contact)> {
    let (a, b) = (held.pop()?, held.pop()?);
    Some(if a.id == first { (a, b) } else { (b, a) })
}

impl Contacts {
    /// The identities of a contact, if there are channels.
    pub(crate) async fn identities(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
    ) -> Result<Vec<ChannelIdentity>, ContactError> {
        match &self.channels {
            Some(channels) => Ok(channels.identities(conn, scope, contact).await?),
            None => Ok(Vec::new()),
        }
    }

    /// Makes `source` a part of `into`: all that belongs to it moves, and it is gone. [`undo_merge`](Self::undo_merge)
    /// brings it back for [`MERGE_UNDO_DAYS`](crate::core::MERGE_UNDO_DAYS) days.
    ///
    /// Call it with no lock of a contact or a conversation held: it takes the locks of the senders first, so whatever
    /// one of them writes meanwhile waits and then lands at the contact that stays.
    ///
    /// # Errors
    ///
    /// - [`ContactError::SameContact`], [`ContactError::ContactNotFound`], [`ContactError::Protected`]
    /// - [`ContactError::SuggestionNotFound`], [`ContactError::SuggestionMismatch`]
    /// - [`ContactError::InvalidChoice`], [`ContactError::TooLong`]
    /// - [`ContactError::Changed`]: something else moved an identity at the same time. Try again.
    /// - Errors of the channels, of what follows and of the database.
    pub async fn merge(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        source: Uuid,
        into: Uuid,
        options: &MergeOptions,
        actor: Actor,
    ) -> Result<Merged, ContactError> {
        if source == into {
            return Err(ContactError::SameContact);
        }
        let expected = self.identities(conn, scope, source).await?;
        let mut lock_keys: Vec<String> = expected.into_iter().map(|one| one.lock_key).collect();
        lock_keys.sort_unstable();
        if let Some(channels) = &self.channels {
            channels.lock(conn, scope, &lock_keys, source).await?;
        }
        let held = hold(conn, scope, &[source, into]).await?;
        let (source, target) = both(held, source).ok_or(ContactError::ContactNotFound)?;
        source.unprotected()?;
        target.unprotected()?;
        // One that joined before the contact was locked: nobody holds its sender.
        let identities = self.identities(conn, scope, source.id).await?;
        let locked = |one: &ChannelIdentity| lock_keys.binary_search(&one.lock_key).is_ok();
        if !identities.iter().all(locked) {
            return Err(ContactError::Changed);
        }

        let (accepted, others) =
            suggestions_of(conn, scope, (source.id, target.id), options.suggestion).await?;
        let suggestion = accepted.map(|found| AcceptedSuggestion {
            id: found.id,
            strength: found.strength,
            reasons: found.reasons,
            created_at: found.created_at,
        });
        let dismissed = carry(conn, scope, (source.id, target.id), others).await?;
        let mut moves = BTreeMap::new();
        for follower in &self.followers {
            let moved = follower.move_all(conn, scope, source.id, target.id).await?;
            moves.insert(follower.name().to_owned(), moved);
        }
        let tags = copy_tags(conn, scope, source.id, target.id).await?;
        let (source_fields, before) = (source.fields(), target.fields());
        let after = merged_fields(&source_fields, &before, &options.picks, &self.extra)?;
        write(conn, scope, target.id, &after).await?;
        sqlx::query("DELETE FROM contacts.contacts WHERE id = $1")
            .bind(source.id)
            .execute(&mut *conn)
            .await?;

        let identity_ids: Vec<Uuid> = identities.iter().map(|one| one.id).collect();
        let name = after.display_name.clone();
        let snapshot = MergeSnapshot {
            v: 1,
            source: SourceFields {
                fields: source_fields,
                created_at: source.created_at,
            },
            target_before: before,
            target_after: after,
            fields: options.picks.clone(),
            moves: moves.clone(),
            tags,
            lock_keys,
            suggestion,
            dismissed,
        };
        let event = NewEvent {
            kind: EventKind::Merged,
            actor,
            contact: (target.id, &name),
            other: Some((source.id, &source.display_name)),
            identities: &identity_ids,
            suggestion: snapshot.suggestion.as_ref().map(|one| one.id),
            snapshot: Some(to_json(&snapshot)?),
            named: &snapshot.named(),
        };
        let event = event.record(conn, scope).await?;
        self.match_later(conn, scope, &[target.id]).await?;
        Ok(Merged {
            contact: self.get(conn, scope, target.id).await?,
            event,
            moved: moves,
        })
    }
}

/// For the history.
pub(crate) fn to_json(value: &impl serde::Serialize) -> Result<serde_json::Value, ContactError> {
    serde_json::to_value(value).map_err(|error| sqlx::Error::Encode(error.into()).into())
}

/// The suggestion that a merge accepts, if there is one, and all others about the contact that goes. They stay as they
/// are until the end of the transaction.
async fn suggestions_of(
    conn: &mut PgConnection,
    scope: ScopeId,
    (source, into): (Uuid, Uuid),
    accepted: Option<Uuid>,
) -> Result<(Option<Suggestion>, Vec<Suggestion>), ContactError> {
    let mut found: Vec<Suggestion> = sqlx::query_as(suggestion_columns!(
        "WHERE scope_id = $1 AND (contact_a_id = $2 OR contact_b_id = $2) ORDER BY id FOR UPDATE"
    ))
    .bind(scope.as_uuid())
    .bind(source)
    .fetch_all(&mut *conn)
    .await?;
    let about_both = found
        .iter()
        .position(|one| (one.contact_a_id, one.contact_b_id) == pair(source, into));
    let Some(id) = accepted else {
        let open = about_both.filter(|at| found[*at].status == SuggestionStatus::Open);
        return Ok((open.map(|at| found.remove(at)), found));
    };
    if let Some(at) = about_both.filter(|at| found[*at].id == id) {
        return Ok((Some(found.remove(at)), found));
    }
    let there: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM contacts.suggestions WHERE id = $1 AND scope_id = $2)",
    )
    .bind(id)
    .bind(scope.as_uuid())
    .fetch_one(conn)
    .await?;
    Err(if there {
        ContactError::SuggestionMismatch
    } else {
        ContactError::SuggestionNotFound
    })
}

/// Whoever is not the same person as the contact that goes is not the one that stays either, and whoever may be the one
/// may be the other. Where something is known about the contact that stays already, only the first counts.
async fn carry(
    conn: &mut PgConnection,
    scope: ScopeId,
    (source, into): (Uuid, Uuid),
    found: Vec<Suggestion>,
) -> Result<Option<Dismissed>, ContactError> {
    if found.is_empty() {
        return Ok(None);
    }
    let rows: Vec<StoredSuggestion> = found.into_iter().map(Suggestion::stored).collect();
    let about_into = rows.iter().filter_map(|row| {
        let other = if row.contact_a_id == source {
            row.contact_b_id
        } else {
            row.contact_a_id
        };
        let (contact_a_id, contact_b_id) = pair(into, other);
        (other != into).then(|| StoredSuggestion {
            id: new_id(),
            contact_a_id,
            contact_b_id,
            ..row.clone()
        })
    });
    let (open, dismissed): (Vec<_>, Vec<_>) =
        about_into.partition(|row| row.status == SuggestionStatus::Open);
    let closed = sqlx::query_scalar(
        r#"UPDATE contacts.suggestions s
              SET status = 'dismissed', decided_by = v."decidedBy", decided_at = COALESCE(v."decidedAt", now()),
                  updated_at = now()
             FROM jsonb_to_recordset($2)
                  AS v ("contactAId" uuid, "contactBId" uuid, "decidedBy" uuid, "decidedAt" timestamptz)
            WHERE s.scope_id = $1 AND s.contact_a_id = v."contactAId" AND s.contact_b_id = v."contactBId"
              AND s.status = 'open'
           RETURNING s.id"#,
    )
    .bind(scope.as_uuid())
    .bind(Json(&dismissed))
    .fetch_all(&mut *conn)
    .await?;
    let carried = insert_stored(conn, scope, &dismissed).await?;
    let carried_open = insert_stored(conn, scope, &open).await?;
    Ok(Some(Dismissed {
        rows,
        carried,
        carried_open,
        closed,
    }))
}

async fn copy_tags(
    conn: &mut PgConnection,
    scope: ScopeId,
    from: Uuid,
    to: Uuid,
) -> Result<MovedTags, sqlx::Error> {
    let source = sqlx::query_scalar(
        "SELECT tag_id FROM contacts.contact_tags WHERE contact_id = $1 ORDER BY tag_id",
    )
    .bind(from)
    .fetch_all(&mut *conn)
    .await?;
    let added = put_tags(conn, scope, to, &source).await?;
    Ok(MovedTags { source, added })
}

/// Puts those of the tags that still exist on a contact, and returns which of them are new there.
pub(crate) async fn put_tags(
    conn: &mut PgConnection,
    scope: ScopeId,
    contact: Uuid,
    tags: &[Uuid],
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO contacts.contact_tags (scope_id, contact_id, tag_id)
         SELECT scope_id, $2, id FROM contacts.tags WHERE scope_id = $1 AND id = ANY ($3)
         ON CONFLICT DO NOTHING RETURNING tag_id",
    )
    .bind(scope.as_uuid())
    .bind(contact)
    .bind(tags)
    .fetch_all(conn)
    .await
}
