//! What becomes of the suggestions that a merge brought along when it is undone, while others into the same contact stand.

use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use super::{Dismissed, Reason, StoredSuggestion, Strength, SuggestionStatus};

/// A suggestion about the contact that stayed, as it is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Brought {
    /// Its id.
    pub id: Uuid,
    /// The contact that it is about besides the one that stayed.
    pub other: Uuid,
    /// What became of it.
    pub status: SuggestionStatus,
    /// Whether it did not change since the merge that is undone.
    pub untouched: bool,
}

/// Another merge into the same contact, which stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Standing {
    /// The contact that went.
    pub source: Uuid,
    /// When it was.
    pub at: DateTime<Utc>,
    /// What it did with suggestions.
    pub dismissed: Dismissed,
}

impl Standing {
    fn about(&self, other: Uuid, status: SuggestionStatus) -> Option<&StoredSuggestion> {
        let mut rows = self.dismissed.rows.iter();
        rows.find(|row| {
            let pair = [row.contact_a_id, row.contact_b_id];
            row.status == status && pair.contains(&self.source) && pair.contains(&other)
        })
    }
}

/// What a suggestion says from now on. `None` leaves a value as it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Restated {
    /// Its id.
    pub id: Uuid,
    /// What became of it.
    pub status: SuggestionStatus,
    /// How strong it is.
    pub strength: Option<Strength>,
    /// What speaks for it.
    pub reasons: Option<Vec<Reason>>,
    /// Who dismissed it.
    pub decided_by: Option<Uuid>,
    /// When.
    pub decided_at: Option<DateTime<Utc>>,
    /// The time of the merge that brought it, if it did not change since.
    pub updated_at: Option<DateTime<Utc>>,
}

/// What to do with a suggestion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fate {
    /// Nothing: somebody decided since.
    Stays,
    /// Nobody says it any more.
    Goes,
    /// Another merge says it as well, or it was there before.
    Restated(Restated),
}

/// What becomes of a suggestion that the merge that is `gone` brought or closed. If one of those that stand says the same,
/// it is noted there, so that it goes or opens when that one is undone.
pub fn handed_over(row: &Brought, gone: &Dismissed, standing: &mut [Standing]) -> Fate {
    use SuggestionStatus::{Dismissed as No, Open};

    let was_there = gone.closed.contains(&row.id);
    let closed_since = standing
        .iter()
        .any(|merge| merge.dismissed.closed.contains(&row.id));
    let as_brought = if gone.carried_open.contains(&row.id) {
        closed_since || (row.status == Open && row.untouched)
    } else {
        row.status == No
    };
    if !as_brought {
        return Fate::Stays;
    }

    let about = |status| {
        let mut merges = standing.iter().enumerate();
        merges.find_map(|(at, merge)| Some((at, merge.about(row.other, status)?.clone())))
    };
    let decided = about(No);
    if was_there {
        let Some((at, no)) = decided else {
            let brought_by = standing
                .iter()
                .find(|merge| merge.dismissed.carried_open.contains(&row.id));
            return Fate::Restated(Restated {
                id: row.id,
                status: Open,
                strength: None,
                reasons: None,
                decided_by: None,
                decided_at: None,
                updated_at: brought_by.map(|merge| merge.at),
            });
        };
        let closed = &mut standing[at].dismissed.closed;
        if !closed.contains(&row.id) {
            closed.push(row.id);
        }
        return Fate::Restated(Restated {
            id: row.id,
            status: No,
            strength: None,
            reasons: None,
            decided_by: no.decided_by,
            decided_at: no.decided_at,
            updated_at: None,
        });
    }

    let heir = decided.or_else(|| about(Open));
    for merge in &mut *standing {
        merge.dismissed.closed.retain(|id| *id != row.id);
    }
    let Some((at, said)) = heir else {
        return Fate::Goes;
    };
    let merge = &mut standing[at];
    if said.status == Open {
        merge.dismissed.carried_open.push(row.id);
    } else {
        merge.dismissed.carried.push(row.id);
    }
    Fate::Restated(Restated {
        id: row.id,
        status: said.status,
        strength: Some(said.strength),
        reasons: Some(said.reasons),
        decided_by: said.decided_by,
        decided_at: said.decided_at,
        updated_at: Some(merge.at),
    })
}
