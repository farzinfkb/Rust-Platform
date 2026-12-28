//! What the history keeps of a merge or a split. Undo reads what earlier versions wrote, so the names and the shapes
//! here never change; new fields need a default.

use std::collections::BTreeMap;
use std::fmt;

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Fields, Picks, Reason, Strength, SuggestionStatus};

/// For how many days a merge can be undone.
pub const MERGE_UNDO_DAYS: i64 = 180;

/// Whether a merge of that time can still be undone.
#[must_use]
pub fn undo_window_open(merged_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now - merged_at < TimeDelta::days(MERGE_UNDO_DAYS)
}

/// Everything that undo needs. It holds personal data and goes when undo is no longer possible.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeSnapshot {
    /// The version of this shape: 1.
    pub v: u8,
    /// The contact that went.
    pub source: SourceFields,
    /// The one that stayed, before the merge.
    pub target_before: Fields,
    /// The one that stayed, after it.
    pub target_after: Fields,
    /// What was chosen.
    pub fields: Picks,
    /// The rows that moved, by the name of what follows contacts.
    pub moves: BTreeMap<String, Vec<Uuid>>,
    /// The tags.
    pub tags: MovedTags,
    /// The locks of the senders that moved.
    pub lock_keys: Vec<String>,
    /// The suggestion that the merge accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<AcceptedSuggestion>,
    /// The other suggestions about the contact that went.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismissed: Option<Dismissed>,
}

/// Without what it holds, which is personal data.
impl fmt::Debug for MergeSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MergeSnapshot(v{})", self.v)
    }
}

/// A contact that went.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceFields {
    /// Its fields.
    #[serde(flatten)]
    pub fields: Fields,
    /// When it was made.
    pub created_at: DateTime<Utc>,
}

/// The tags of a merge.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MovedTags {
    /// Those of the contact that went.
    pub source: Vec<Uuid>,
    /// Those of them that the other did not have.
    pub added: Vec<Uuid>,
}

/// A suggestion that a merge accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcceptedSuggestion {
    /// Its id.
    pub id: Uuid,
    /// How strong it was.
    pub strength: Strength,
    /// What spoke for it.
    pub reasons: Vec<Reason>,
    /// When it was made.
    pub created_at: DateTime<Utc>,
}

/// What a merge did with the other suggestions about the contact that went: "these are two people" stays true for the
/// contact that stays, and so does "these may be one".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dismissed {
    /// The suggestions of the contact that went.
    pub rows: Vec<StoredSuggestion>,
    /// New dismissed ones that say the same about the contact that stays.
    pub carried: Vec<Uuid>,
    /// New open ones.
    #[serde(default, rename = "carriedOpen", skip_serializing_if = "Vec::is_empty")]
    pub carried_open: Vec<Uuid>,
    /// Open ones of the contact that stays, which were dismissed for this.
    pub closed: Vec<Uuid>,
}

/// A suggestion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredSuggestion {
    /// Its id.
    pub id: Uuid,
    /// The contact with the smaller id.
    pub contact_a_id: Uuid,
    /// The other one.
    pub contact_b_id: Uuid,
    /// How strong it was.
    pub strength: Strength,
    /// What spoke for it.
    pub reasons: Vec<Reason>,
    /// What had become of it.
    #[serde(default = "dismissed", skip_serializing_if = "is_dismissed")]
    pub status: SuggestionStatus,
    /// Who dismissed it.
    pub decided_by: Option<Uuid>,
    /// When.
    pub decided_at: Option<DateTime<Utc>>,
    /// When it was made.
    pub created_at: DateTime<Utc>,
}

/// Snapshots without a status have dismissed ones only.
const fn dismissed() -> SuggestionStatus {
    SuggestionStatus::Dismissed
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde calls it with a reference"
)]
fn is_dismissed(status: &SuggestionStatus) -> bool {
    *status == dismissed()
}

impl MergeSnapshot {
    /// The people of the team and the contacts that its suggestions name. When one of them is deleted, it is taken out of
    /// here, too.
    #[must_use]
    pub fn named(&self) -> Vec<Uuid> {
        let accepted = self.suggestion.iter().flat_map(|one| &one.reasons);
        let rows = || self.dismissed.iter().flat_map(|all| &all.rows);
        let reasons = accepted.chain(rows().flat_map(|row| &row.reasons));
        let mut named: Vec<Uuid> = reasons.filter_map(|reason| reason.user_id).collect();
        for row in rows() {
            named.extend([row.contact_a_id, row.contact_b_id]);
            named.extend(row.decided_by);
        }
        named.sort_unstable();
        named.dedup();
        named
    }
}

/// What the history keeps of an undo.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoSnapshot {
    /// How many rows were elsewhere by then and stayed there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<usize>,
    /// Rows that came after the merge and went along, by the name of what follows contacts.
    #[serde(default)]
    pub followed: BTreeMap<String, Vec<Uuid>>,
}

/// What the history keeps of a split. Only ids, so it can stay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitSnapshot {
    /// The version of this shape: 1.
    pub v: u8,
    /// Conversations that moved.
    pub conversations: Vec<Uuid>,
    /// Comments that moved.
    pub comments: Vec<Uuid>,
    /// Whether the phone number moved.
    pub phone_moved: bool,
    /// Other rows that moved, by the name of what follows contacts.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub followed: BTreeMap<String, Vec<Uuid>>,
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    /// As another implementation wrote it, with the fields of its application beside the others.
    fn stored() -> Value {
        json!({
            "v": 1,
            "source": {
                "displayName": "Ann", "phone": "0912", "email": null, "emailSource": null, "avatarUrl": null,
                "aiInstructions": "short", "aiPolicy": "hold", "lastActivityAt": "2026-01-02T03:04:05.678Z",
                "createdAt": "2025-01-02T03:04:05.678Z",
            },
            "targetBefore": {
                "displayName": "Bob", "phone": null, "email": "b@x", "emailSource": "team", "avatarUrl": null,
                "aiInstructions": null, "aiPolicy": "default", "lastActivityAt": null,
            },
            "targetAfter": {
                "displayName": "Ann", "phone": "0912", "email": "b@x", "emailSource": "team", "avatarUrl": null,
                "aiInstructions": "short", "aiPolicy": "hold", "lastActivityAt": "2026-01-02T03:04:05.678Z",
            },
            "fields": {"displayName": "source"},
            "moves": {"identities": [id(1)], "notes": []},
            "tags": {"source": [id(2), id(3)], "added": [id(3)]},
            "lockKeys": [format!("{}:42", id(4))],
            "suggestion": {
                "id": id(5), "strength": "strong", "createdAt": "2026-01-02T03:04:05.678Z",
                "reasons": [{"kind": "same_phone", "value": "912", "at": "2026-01-02T03:04:05.678Z"}],
            },
            "dismissed": {
                "rows": [{
                    "id": id(6), "contactAId": id(7), "contactBId": id(8), "strength": "weak", "reasons": [],
                    "decidedBy": null, "decidedAt": null, "createdAt": "2026-01-02T03:04:05.678Z",
                }],
                "carried": [id(9)], "closed": [],
            },
        })
    }

    #[test]
    fn snapshots_are_read_and_written_alike() {
        let read: MergeSnapshot = serde_json::from_value(stored()).unwrap();
        assert_eq!(read.source.fields.extra.len(), 2);
        assert_eq!(read.source.fields.extra["aiPolicy"], "hold");
        assert_eq!(read.moves["identities"], [id(1)]);
        assert_eq!(serde_json::to_value(&read).unwrap(), stored());
        assert_eq!(format!("{read:?}"), "MergeSnapshot(v1)");
    }

    #[test]
    fn older_snapshots_have_less() {
        let mut old = stored();
        let fields = old.as_object_mut().unwrap();
        fields.remove("suggestion");
        fields.remove("dismissed");
        for side in ["source", "targetBefore", "targetAfter"] {
            fields[side].as_object_mut().unwrap().remove("emailSource");
        }
        let read: MergeSnapshot = serde_json::from_value(old).unwrap();
        assert_eq!(read.target_before.email_source, None);
        assert!(read.suggestion.is_none() && read.dismissed.is_none());
    }

    #[test]
    fn whom_the_suggestions_name() {
        let mut read: MergeSnapshot = serde_json::from_value(stored()).unwrap();
        assert_eq!(read.named(), [id(7), id(8)]);
        read.suggestion.as_mut().unwrap().reasons[0].user_id = Some(id(3));
        read.dismissed.as_mut().unwrap().rows[0].decided_by = Some(id(3));
        assert_eq!(read.named(), [id(3), id(7), id(8)]);
        read.suggestion = None;
        read.dismissed = None;
        assert!(read.named().is_empty());
    }

    #[test]
    fn what_split_and_undo_keep() {
        let split = SplitSnapshot {
            v: 1,
            conversations: vec![id(1)],
            comments: Vec::new(),
            phone_moved: true,
            followed: BTreeMap::new(),
        };
        assert_eq!(
            serde_json::to_value(split).unwrap(),
            json!({"v": 1, "conversations": [id(1)], "comments": [], "phoneMoved": true})
        );
        let undo = json!({"followed": {"comments": [id(1)]}});
        let read: UndoSnapshot = serde_json::from_value(undo.clone()).unwrap();
        assert_eq!(serde_json::to_value(read).unwrap(), undo);
    }

    #[test]
    fn a_merge_can_be_undone_for_half_a_year() {
        let at = DateTime::UNIX_EPOCH;
        let end = at + TimeDelta::days(MERGE_UNDO_DAYS);
        assert!(undo_window_open(at, end - TimeDelta::seconds(1)));
        assert!(!undo_window_open(at, end));
    }
}
