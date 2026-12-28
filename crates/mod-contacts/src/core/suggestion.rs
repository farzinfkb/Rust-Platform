use std::collections::BTreeSet;
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

/// Most reasons that one suggestion keeps. The newest stay.
pub const MAX_REASONS: usize = 20;

/// How much a reason says. A suggestion is as strong as its strongest reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "db", derive(sqlx::Type))]
#[cfg_attr(feature = "db", sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum Strength {
    /// A hint for whoever looks through all of them, such as the same name.
    Weak,
    /// Worth a look, such as a number that somebody wrote.
    Medium,
    /// Hardly a coincidence, such as the same number.
    Strong,
}

/// What became of a suggestion. An accepted one goes with the contact that was merged away.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "db", derive(sqlx::Type))]
#[cfg_attr(feature = "db", sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum SuggestionStatus {
    /// Waits for somebody to decide.
    Open,
    /// Somebody said that these are two people.
    Dismissed,
}

/// Why two contacts may be one person. Reasons with the same kind and value are one.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reason {
    /// What it is, such as `same_phone`. The application can have kinds of its own.
    pub kind: String,
    /// What both have: digits, an address or the key of a name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// The message that says so.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "id_or_none"
    )]
    pub message_id: Option<Uuid>,
    /// The conversation of that message.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "id_or_none"
    )]
    pub conversation_id: Option<Uuid>,
    /// The person of the team who says so.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "id_or_none"
    )]
    pub user_id: Option<Uuid>,
    /// What that person wrote about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// When it was found.
    pub at: DateTime<Utc>,
}

/// An id that is none is as good as missing: the reason counts without it.
fn id_or_none<'de, D: Deserializer<'de>>(from: D) -> Result<Option<Uuid>, D::Error> {
    let id = Option::<String>::deserialize(from)?;
    Ok(id.and_then(|id| id.parse().ok()))
}

impl Reason {
    /// A reason of a kind.
    #[must_use]
    pub fn new(kind: impl Into<String>, at: DateTime<Utc>) -> Self {
        Self {
            kind: kind.into(),
            value: None,
            message_id: None,
            conversation_id: None,
            user_id: None,
            note: None,
            at,
        }
    }

    /// With what both have in common.
    #[must_use]
    pub fn value(mut self, value: impl Into<String>) -> Self {
        self.value = Some(value.into());
        self
    }
}

/// Without the value and the note, which are personal data.
impl fmt::Debug for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Reason({})", self.kind)
    }
}

/// What a new reason did to a suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// There was none for these two.
    Created,
    /// An open one has more reasons now.
    Reinforced,
    /// A dismissed one is open again.
    Reopened,
}

/// What a suggestion becomes. It is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upsert {
    /// What happened to it.
    pub outcome: Outcome,
    /// All its reasons, the oldest first.
    pub reasons: Vec<Reason>,
    /// Its strength.
    pub strength: Strength,
}

/// What new reasons make of the suggestion about two contacts, or `None` when they say nothing new. A dismissed one
/// opens again only for a kind of reason that it never had and that is stronger than all it had: somebody has looked at
/// the others.
#[must_use]
pub fn upsert(
    old: Option<(SuggestionStatus, Strength, &[Reason])>,
    new: &[(Reason, Strength)],
) -> Option<Upsert> {
    let known = old.map_or(&[][..], |(_, _, reasons)| reasons);
    let mut seen: BTreeSet<_> = known.iter().map(|old| (&old.kind, &old.value)).collect();
    let fresh: Vec<_> = new
        .iter()
        .filter(|(reason, _)| seen.insert((&reason.kind, &reason.value)))
        .collect();
    let strongest = fresh.iter().map(|(_, strength)| *strength).max()?;
    let (outcome, strength) = match old {
        None => (Outcome::Created, strongest),
        Some((SuggestionStatus::Open, strength, _)) => {
            (Outcome::Reinforced, strength.max(strongest))
        }
        Some((SuggestionStatus::Dismissed, strength, _)) => {
            let convinces = |(reason, new): &&(Reason, Strength)| {
                *new > strength && known.iter().all(|old| old.kind != reason.kind)
            };
            if !fresh.iter().any(convinces) {
                return None;
            }
            (Outcome::Reopened, strength.max(strongest))
        }
    };
    let mut reasons: Vec<Reason> = known.to_vec();
    reasons.extend(fresh.into_iter().map(|(reason, _)| reason.clone()));
    reasons.drain(..reasons.len().saturating_sub(MAX_REASONS));
    Some(Upsert {
        outcome,
        reasons,
        strength,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn reason(kind: &str, value: &str) -> Reason {
        Reason::new(kind, DateTime::UNIX_EPOCH).value(value)
    }

    #[test]
    fn only_new_reasons_count() {
        let weak = (reason("same_name", "ann b"), Strength::Weak);
        let strong = (reason("same_phone", "1"), Strength::Strong);
        let made = upsert(None, &[weak.clone(), strong.clone(), weak.clone()]).unwrap();
        assert_eq!(
            (made.outcome, made.strength),
            (Outcome::Created, Strength::Strong)
        );
        assert_eq!(made.reasons.len(), 2);

        let open = Some((SuggestionStatus::Open, made.strength, &made.reasons[..]));
        assert_eq!(upsert(open, std::slice::from_ref(&strong)), None);
        let other = (reason("same_name", "ann c"), Strength::Weak);
        let more = upsert(open, &[strong, other.clone()]).unwrap();
        assert_eq!(
            (more.outcome, more.strength),
            (Outcome::Reinforced, Strength::Strong)
        );
        assert_eq!(more.reasons.last(), Some(&other.0));
        assert_eq!(upsert(None, &[]), None);
    }

    #[test]
    fn a_dismissed_one_opens_only_for_something_stronger_of_another_kind() {
        let known = [reason("mentioned", "1")];
        let dismissed = Some((SuggestionStatus::Dismissed, Strength::Medium, &known[..]));
        for (kind, strength) in [
            ("mentioned", Strength::Strong),
            ("hint", Strength::Medium),
            ("same_name", Strength::Weak),
        ] {
            assert_eq!(
                upsert(dismissed, &[(reason(kind, "2"), strength)]),
                None,
                "{kind}"
            );
        }
        let opened = upsert(dismissed, &[(reason("same_phone", "2"), Strength::Strong)]).unwrap();
        assert_eq!(
            (opened.outcome, opened.strength),
            (Outcome::Reopened, Strength::Strong)
        );
        assert_eq!(opened.reasons.len(), 2);
    }

    #[test]
    fn the_newest_reasons_stay() {
        let many: Vec<_> = (0..MAX_REASONS + 5)
            .map(|n| (reason("mentioned", &n.to_string()), Strength::Medium))
            .collect();
        let kept = upsert(None, &many).unwrap().reasons;
        assert_eq!(kept.len(), MAX_REASONS);
        assert_eq!(kept[0].value.as_deref(), Some("5"));
    }

    #[test]
    fn stored_reasons_are_read_and_written_alike() {
        let id = Uuid::from_u128(7);
        let stored = json!({"kind": "mentioned", "value": "1", "messageId": id, "at": "2026-01-02T03:04:05Z"});
        let read: Reason = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(read.message_id, Some(id));
        assert_eq!(serde_json::to_value(&read).unwrap(), stored);
        assert_eq!(format!("{read:?}"), "Reason(mentioned)");
        let odd = json!({"kind": "own", "messageId": "m-1", "at": "2026-01-02T03:04:05.678Z"});
        assert_eq!(
            serde_json::from_value::<Reason>(odd).unwrap().message_id,
            None
        );
    }
}
