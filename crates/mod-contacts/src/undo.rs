//! A contact that was merged away comes back.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_tenant::ScopeId;
use ports::contacts::RESTORE_CHUNK;
use sqlx::PgConnection;
use sqlx::types::Json;

use crate::contact::{Contact, hold, insert, write};
use crate::core::{
    Brought, Dismissed, Fate, Fields, LaterMerge, MergeSnapshot, Picks, Reason, SourceFields,
    StoredSuggestion, SuggestionStatus, UndoSnapshot, Word, handed_over, undo_window_open,
    without_merge,
};
use crate::history::{EventKind, NewEvent};
use crate::merge::{put_tags, to_json};
use crate::suggestions::{insert_stored, pair};
use crate::{Actor, ContactError, Contacts};

/// What an undo did.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Undone {
    /// The contact that is back, with the id it had.
    pub contact: Contact,
    /// The one it was merged into.
    pub survivor: Contact,
    /// The entry of the history.
    pub event: Uuid,
    /// The rows that went back, by [`name`](ports::contacts::FollowsContact::name), with those that came since the
    /// merge over an identity of the contact.
    pub moved: BTreeMap<String, Vec<Uuid>>,
    /// Those that were somewhere else by now, or gone, and stay where they are.
    pub skipped: BTreeMap<String, Vec<Uuid>>,
}

#[derive(sqlx::FromRow)]
struct MergeRow {
    kind: EventKind,
    contact_id: Uuid,
    other_contact_id: Option<Uuid>,
    snapshot: Option<Json<MergeSnapshot>>,
    undone_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    now: DateTime<Utc>,
}

const MERGE_ROW: &str = "SELECT kind, contact_id, other_contact_id, CASE WHEN kind = 'merged' THEN snapshot END AS snapshot,
        undone_at, created_at, now() AS now
   FROM contacts.events WHERE id = $1 AND scope_id = $2";

impl MergeRow {
    /// What undo needs, if it is possible: the contact that went, the one that stayed and the snapshot.
    fn undoable(self) -> Result<(Uuid, Uuid, MergeSnapshot), ContactError> {
        let (EventKind::Merged, Some(source)) = (self.kind, self.other_contact_id) else {
            return Err(ContactError::NotUndoable);
        };
        if self.undone_at.is_some() {
            return Err(ContactError::AlreadyUndone);
        }
        match self.snapshot {
            Some(Json(snapshot)) if undo_window_open(self.created_at, self.now) => {
                Ok((source, self.contact_id, snapshot))
            }
            _ => Err(ContactError::SnapshotExpired),
        }
    }
}

impl Contacts {
    /// Undoes a merge. The contact comes back with its id and all that is still at the one it was merged into. What
    /// somebody changed since the merge stays as it is, and later merges into the same contact keep what they brought.
    ///
    /// Call it with no lock of a contact or a conversation held, as [`merge`](Self::merge).
    ///
    /// # Errors
    ///
    /// - [`ContactError::EventNotFound`], [`ContactError::NotUndoable`], [`ContactError::AlreadyUndone`],
    ///   [`ContactError::SnapshotExpired`]
    /// - [`ContactError::SurvivorGone`]: undo first what happened to that one.
    /// - [`ContactError::Protected`]
    /// - [`ContactError::Changed`]: something else changed one of them at the same time. Try again.
    /// - Errors of the channels, of what follows and of the database.
    pub async fn undo_merge(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        event: Uuid,
        actor: Actor,
    ) -> Result<Undone, ContactError> {
        let peeked: Option<MergeRow> = sqlx::query_as(MERGE_ROW)
            .bind(event)
            .bind(scope.as_uuid())
            .fetch_optional(&mut *conn)
            .await?;
        let (_, survivor, snapshot) = peeked.ok_or(ContactError::EventNotFound)?.undoable()?;
        if let Some(channels) = &self.channels {
            let keys = &snapshot.lock_keys;
            channels.lock(conn, scope, keys, survivor).await?;
        }
        let held = hold(conn, scope, &[survivor]).await?.pop();
        lock_merges(conn, scope, survivor).await?;
        // Another undo may have been first.
        let row: Option<MergeRow> = sqlx::query_as(MERGE_ROW)
            .bind(event)
            .bind(scope.as_uuid())
            .fetch_optional(&mut *conn)
            .await?;
        let (source, _, snapshot) = row.ok_or(ContactError::EventNotFound)?.undoable()?;
        let survivor = held.ok_or(ContactError::SurvivorGone)?;
        survivor.unprotected()?;

        let went = &snapshot.source;
        insert(conn, scope, source, &went.fields, Some(went.created_at)).await?;
        let fields = self
            .fields_without(conn, scope, &survivor, event, &snapshot)
            .await?;
        write(conn, scope, survivor.id, &fields).await?;
        self.restore_suggestions(conn, scope, event, &snapshot, (source, survivor.id), actor)
            .await?;
        let Rows {
            moved,
            followed,
            skipped,
        } = self
            .restore_rows(conn, scope, &snapshot, survivor.id, source)
            .await?;
        restore_tags(conn, scope, &snapshot, event, (source, survivor.id)).await?;

        let identities = self.identities(conn, scope, source).await?;
        let identities: Vec<Uuid> = identities.into_iter().map(|one| one.id).collect();
        let count: usize = skipped.values().map(Vec::len).sum();
        let kept = UndoSnapshot {
            skipped: (count > 0).then_some(count),
            followed,
        };
        let undo = NewEvent {
            kind: EventKind::MergeUndone,
            actor,
            contact: (source, &went.fields.display_name),
            other: Some((survivor.id, &fields.display_name)),
            identities: &identities,
            suggestion: None,
            snapshot: if kept == UndoSnapshot::default() {
                None
            } else {
                Some(to_json(&kept)?)
            },
            named: &[],
        };
        let undo = undo.record(conn, scope).await?;
        sqlx::query(
            // The snapshot would only keep values of contacts that may be deleted.
            "UPDATE contacts.events
                SET undone_at = now(), undone_by_event_id = $2, snapshot = NULL, snapshot_names = '{}'
              WHERE id = $1",
        )
        .bind(event)
        .bind(undo)
        .execute(&mut *conn)
        .await?;
        self.match_later(conn, scope, &[source, survivor.id])
            .await?;
        Ok(Undone {
            contact: self.get(conn, scope, source).await?,
            survivor: self.get(conn, scope, survivor.id).await?,
            event: undo,
            moved,
            skipped,
        })
    }

    /// What the contact that stayed has without this merge. Those that came later are changed as if it had never been.
    async fn fields_without(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        survivor: &Contact,
        event: Uuid,
        snapshot: &MergeSnapshot,
    ) -> Result<Fields, ContactError> {
        // The ids grow with each merge into a contact, for its lock is held meanwhile.
        let rows: Vec<LaterRow> = sqlx::query_as(
            "SELECT id, snapshot -> 'source' AS source, snapshot -> 'targetBefore' AS before,
                    snapshot -> 'targetAfter' AS after, snapshot -> 'fields' AS picks
               FROM contacts.events
              WHERE scope_id = $1 AND contact_id = $2 AND kind = 'merged' AND undone_at IS NULL AND id > $3
                AND snapshot IS NOT NULL
              ORDER BY id",
        )
        .bind(scope.as_uuid())
        .bind(survivor.id)
        .bind(event)
        .fetch_all(&mut *conn)
        .await?;
        let (ids, mut later): (Vec<Uuid>, Vec<LaterMerge>) =
            rows.into_iter().map(LaterRow::split).unzip();
        let (before, after) = (&snapshot.target_before, &snapshot.target_after);
        let fields = without_merge(&survivor.fields(), before, after, &mut later, &self.extra);
        if !ids.is_empty() {
            let (before, after): (Vec<_>, Vec<_>) = later
                .into_iter()
                .map(|merge| (Json(merge.before), Json(merge.after)))
                .unzip();
            sqlx::query(
                "UPDATE contacts.events e
                    SET snapshot = e.snapshot || jsonb_build_object('targetBefore', v.before, 'targetAfter', v.after)
                   FROM unnest($1::uuid[], $2::jsonb[], $3::jsonb[]) AS v (id, before, after)
                  WHERE e.id = v.id",
            )
            .bind(ids)
            .bind(before)
            .bind(after)
            .execute(conn)
            .await?;
        }
        Ok(fields)
    }

    /// Moves back what is still there, and what came since over an identity that goes back.
    async fn restore_rows(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        snapshot: &MergeSnapshot,
        from: Uuid,
        to: Uuid,
    ) -> Result<Rows, ContactError> {
        let mut rows = Rows {
            skipped: snapshot.moves.clone(),
            ..Rows::default()
        };
        for follower in &self.followers {
            let ids = snapshot.moves.get(follower.name());
            let mut moved = Vec::new();
            for ids in ids.into_iter().flat_map(|ids| ids.chunks(RESTORE_CHUNK)) {
                moved.extend(follower.restore(conn, scope, ids, from, to).await?);
            }
            moved.sort_unstable();
            if let Some(skipped) = rows.skipped.get_mut(follower.name()) {
                skipped.retain(|id| moved.binary_search(id).is_err());
            }
            rows.moved.insert(follower.name().to_owned(), moved);
        }
        rows.skipped.retain(|_, ids| !ids.is_empty());

        let identities = self.identities(conn, scope, to).await?;
        let identities: Vec<Uuid> = identities.into_iter().map(|one| one.id).collect();
        rows.followed = self
            .follow_identities(conn, scope, &identities, from, to)
            .await?;
        for (name, along) in &rows.followed {
            let moved = rows.moved.entry(name.clone()).or_default();
            moved.extend_from_slice(along);
        }
        if let Some(channels) = &self.channels {
            let latest = channels.last_activity(conn, scope, to).await?;
            sqlx::query(
                "UPDATE contacts.contacts SET last_activity_at = COALESCE($2, last_activity_at) WHERE id = $1",
            )
            .bind(to)
            .bind(latest)
            .execute(conn)
            .await?;
        }
        Ok(rows)
    }

    /// Moves what came over these identities, and returns it by the name of the follower.
    pub(crate) async fn follow_identities(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        identities: &[Uuid],
        from: Uuid,
        to: Uuid,
    ) -> Result<BTreeMap<String, Vec<Uuid>>, ContactError> {
        let mut followed = BTreeMap::new();
        if identities.is_empty() {
            return Ok(followed);
        }
        for follower in &self.followers {
            let along = follower.follow_identities(conn, scope, identities, from, to);
            let along = along.await?;
            if !along.is_empty() {
                followed.insert(follower.name().to_owned(), along);
            }
        }
        Ok(followed)
    }

    /// The accepted suggestion comes back as dismissed: the undo says that these are two people. The others become what
    /// they were, unless another merge says the same about them.
    async fn restore_suggestions(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        event: Uuid,
        snapshot: &MergeSnapshot,
        (source, survivor): (Uuid, Uuid),
        actor: Actor,
    ) -> Result<(), ContactError> {
        let mut rows = Vec::new();
        if let Some(accepted) = &snapshot.suggestion {
            let (contact_a_id, contact_b_id) = pair(source, survivor);
            rows.push(StoredSuggestion {
                id: accepted.id,
                contact_a_id,
                contact_b_id,
                strength: accepted.strength,
                reasons: accepted.reasons.clone(),
                status: SuggestionStatus::Dismissed,
                decided_by: actor.user(),
                decided_at: None,
                created_at: accepted.created_at,
            });
        }
        if let Some(dismissed) = snapshot.dismissed.clone() {
            rows.extend_from_slice(&dismissed.rows);
            let gone = Word { source, dismissed };
            withdraw(conn, scope, event, survivor, &gone).await?;
        }
        insert_stored(conn, scope, &rows).await?;
        Ok(())
    }
}

/// Locks all merges into a contact that stand, in the order in which everybody locks the history. An undo changes some of
/// them besides its own.
async fn lock_merges(
    conn: &mut PgConnection,
    scope: ScopeId,
    survivor: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT FROM contacts.events
          WHERE scope_id = $1 AND contact_id = $2 AND kind = 'merged' AND undone_at IS NULL
          ORDER BY id FOR UPDATE",
    )
    .bind(scope.as_uuid())
    .bind(survivor)
    .execute(conn)
    .await?;
    Ok(())
}

/// A suggestion of the contact that stayed.
#[derive(sqlx::FromRow)]
struct BroughtRow {
    id: Uuid,
    other: Uuid,
    status: SuggestionStatus,
    reasons: Json<Vec<Reason>>,
    decided_by: Option<Uuid>,
    decided_at: Option<DateTime<Utc>>,
}

/// Takes back what a merge did with the suggestions of the contact that stayed, unless another merge says the same.
async fn withdraw(
    conn: &mut PgConnection,
    scope: ScopeId,
    event: Uuid,
    survivor: Uuid,
    gone: &Word,
) -> Result<(), sqlx::Error> {
    let rows: Vec<(Uuid, Uuid, Json<Dismissed>)> = sqlx::query_as(
        "SELECT id, other_contact_id, snapshot -> 'dismissed' AS dismissed
           FROM contacts.events
          WHERE scope_id = $1 AND contact_id = $2 AND kind = 'merged' AND undone_at IS NULL AND id <> $3
            AND other_contact_id IS NOT NULL AND jsonb_typeof(snapshot -> 'dismissed') = 'object'
          ORDER BY id",
    )
    .bind(scope.as_uuid())
    .bind(survivor)
    .bind(event)
    .fetch_all(&mut *conn)
    .await?;
    let (ids, mut standing): (Vec<Uuid>, Vec<Word>) = rows
        .into_iter()
        .map(|(id, source, Json(dismissed))| (id, Word { source, dismissed }))
        .unzip();
    let before = standing.clone();

    let did = &gone.dismissed;
    let touched = [&did.carried[..], &did.carried_open, &did.closed].concat();
    let brought: Vec<BroughtRow> = sqlx::query_as(
        "SELECT id, CASE WHEN contact_a_id = $3 THEN contact_b_id ELSE contact_a_id END AS other, status, reasons,
                decided_by, decided_at
           FROM contacts.suggestions WHERE scope_id = $1 AND id = ANY ($2) ORDER BY id FOR UPDATE",
    )
    .bind(scope.as_uuid())
    .bind(touched)
    .bind(survivor)
    .fetch_all(&mut *conn)
    .await?;
    let (mut goes, mut restated) = (Vec::new(), Vec::new());
    for row in brought {
        let row = Brought {
            id: row.id,
            other: row.other,
            status: row.status,
            reasons: row.reasons.0,
            decided_by: row.decided_by,
            decided_at: row.decided_at,
        };
        match handed_over(&row, gone, &mut standing) {
            Fate::Stays => {}
            Fate::Goes => goes.push(row.id),
            Fate::Restated(what) => restated.push(what),
        }
    }
    sqlx::query("DELETE FROM contacts.suggestions WHERE id = ANY ($1)")
        .bind(goes)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "UPDATE contacts.suggestions s
            SET status = v.status, strength = COALESCE(v.strength, s.strength), reasons = COALESCE(v.reasons, s.reasons),
                decided_by = v.decided_by,
                decided_at = CASE WHEN v.status = 'dismissed' THEN COALESCE(v.decided_at, now()) END,
                updated_at = now()
           FROM jsonb_to_recordset($1)
                AS v (id uuid, status text, strength text, reasons jsonb, decided_by uuid, decided_at timestamptz)
          WHERE s.id = v.id",
    )
    .bind(Json(restated))
    .execute(&mut *conn)
    .await?;
    let changed = ids.into_iter().zip(standing).zip(before);
    let changed = changed.filter(|((_, now), before)| now != before);
    let (ids, changed): (Vec<Uuid>, Vec<_>) = changed
        .map(|((id, now), _)| (id, Json(now.dismissed)))
        .unzip();
    sqlx::query(
        "UPDATE contacts.events e SET snapshot = jsonb_set(e.snapshot, '{dismissed}', v.dismissed)
           FROM unnest($1::uuid[], $2::jsonb[]) AS v (id, dismissed) WHERE e.id = v.id",
    )
    .bind(ids)
    .bind(changed)
    .execute(conn)
    .await?;
    Ok(())
}

/// What a later merge into the same contact made of its fields.
#[derive(sqlx::FromRow)]
struct LaterRow {
    id: Uuid,
    source: Json<SourceFields>,
    before: Json<Fields>,
    after: Json<Fields>,
    picks: Json<Picks>,
}

impl LaterRow {
    fn split(self) -> (Uuid, LaterMerge) {
        let merge = LaterMerge {
            source: self.source.0.fields,
            before: self.before.0,
            after: self.after.0,
            picks: self.picks.0,
        };
        (self.id, merge)
    }
}

#[derive(Default)]
struct Rows {
    moved: BTreeMap<String, Vec<Uuid>>,
    followed: BTreeMap<String, Vec<Uuid>>,
    skipped: BTreeMap<String, Vec<Uuid>>,
}

/// The contact gets its tags back. The other one loses those that only this merge brought.
async fn restore_tags(
    conn: &mut PgConnection,
    scope: ScopeId,
    snapshot: &MergeSnapshot,
    event: Uuid,
    (source, survivor): (Uuid, Uuid),
) -> Result<(), sqlx::Error> {
    put_tags(conn, scope, source, &snapshot.tags.source).await?;
    sqlx::query(
        "DELETE FROM contacts.contact_tags t
          WHERE t.contact_id = $2 AND t.tag_id = ANY ($3)
            AND NOT EXISTS (
                SELECT FROM contacts.events e
                 WHERE e.scope_id = $1 AND e.contact_id = $2 AND e.kind = 'merged' AND e.undone_at IS NULL
                   AND e.id <> $4 AND e.snapshot -> 'tags' -> 'source' ? t.tag_id::text)",
    )
    .bind(scope.as_uuid())
    .bind(survivor)
    .bind(&snapshot.tags.added)
    .bind(event)
    .execute(&mut *conn)
    .await?;
    // A tag that stayed for another merge goes when that one is undone.
    sqlx::query(
        "UPDATE contacts.events e
            SET snapshot = jsonb_set(e.snapshot, '{tags,added}', (
                SELECT jsonb_agg(tag)
                  FROM (SELECT jsonb_array_elements_text(e.snapshot #> '{tags,added}')
                         UNION
                        SELECT added FROM unnest($3) added WHERE e.snapshot #> '{tags,source}' ? added) tags (tag)))
          WHERE e.scope_id = $1 AND e.contact_id = $2 AND e.kind = 'merged' AND e.undone_at IS NULL AND e.id <> $4
            AND e.snapshot #> '{tags,source}' ?| $3",
    )
    .bind(scope.as_uuid())
    .bind(survivor)
    .bind(snapshot.tags.added.iter().map(Uuid::to_string).collect::<Vec<_>>())
    .bind(event)
    .execute(conn)
    .await?;
    Ok(())
}
