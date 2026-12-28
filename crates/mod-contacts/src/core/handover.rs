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
    /// What speaks for it.
    pub reasons: Vec<Reason>,
    /// Who dismissed it.
    pub decided_by: Option<Uuid>,
    /// When.
    pub decided_at: Option<DateTime<Utc>>,
}

impl Brought {
    /// Whether the last word about it is this one, so nobody said anything since.
    fn decided_as(&self, said: &StoredSuggestion) -> bool {
        self.status == said.status
            && self.decided_by == said.decided_by
            && self.decided_at == said.decided_at
    }
}

/// A merge, and what it did with suggestions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    /// The contact that went.
    pub source: Uuid,
    /// What was known about it, and what became of that.
    pub dismissed: Dismissed,
}

impl Word {
    /// What was known about the one that went and another. There is at most one suggestion about two contacts.
    fn about(&self, other: Uuid) -> Option<&StoredSuggestion> {
        let mut rows = self.dismissed.rows.iter();
        rows.find(|row| {
            let pair = [row.contact_a_id, row.contact_b_id];
            pair.contains(&self.source) && pair.contains(&other)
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
}

/// What to do with a suggestion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fate {
    /// Nothing: somebody said something since.
    Stays,
    /// Nobody says it any more.
    Goes,
    /// Another merge says it as well, or it was there before.
    Restated(Restated),
}

/// What becomes of a suggestion that the merge that is `gone` brought or closed. If one of those that stand says the same,
/// it is noted there, so that it goes or opens when that one is undone.
pub fn handed_over(row: &Brought, gone: &Word, standing: &mut [Word]) -> Fate {
    use SuggestionStatus::{Dismissed as No, Open};

    let Some(said) = gone.about(row.other) else {
        return Fate::Stays;
    };
    let was_there = gone.dismissed.closed.contains(&row.id);
    let closed_since = said.status == Open
        && standing
            .iter()
            .any(|merge| merge.dismissed.closed.contains(&row.id));
    let as_brought =
        (row.decided_as(said) || closed_since) && (was_there || row.reasons == said.reasons);
    if !as_brought {
        return Fate::Stays;
    }

    let about = |status| {
        let mut merges = standing.iter().enumerate();
        merges.find_map(|(at, merge)| {
            let said = merge.about(row.other)?;
            // One that dismissed it before this merge found it open: somebody knew better since.
            let did = &merge.dismissed;
            let outdated =
                was_there && (did.carried.contains(&row.id) || did.closed.contains(&row.id));
            (said.status == status && !outdated).then(|| (at, said.clone()))
        })
    };
    let decided = about(No);
    if was_there {
        // Its own reasons stay. It opens when nobody says any more that these are two people.
        let no = decided.map(|(at, no)| {
            standing[at].dismissed.closed.push(row.id);
            no
        });
        return Fate::Restated(Restated {
            id: row.id,
            status: if no.is_some() { No } else { Open },
            strength: None,
            reasons: None,
            decided_by: no.as_ref().and_then(|no| no.decided_by),
            decided_at: no.and_then(|no| no.decided_at),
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
    })
}
