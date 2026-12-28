use std::collections::BTreeMap;
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Who wrote the address of a contact. One that a program read from a chat proves nothing about its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "db", derive(sqlx::Type))]
#[cfg_attr(feature = "db", sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum EmailSource {
    /// A person of the team.
    Team,
    /// A program that read it somewhere.
    Ai,
}

/// What a merge decides about a contact and an undo gives back. In JSON the fields of the application stand beside the
/// others.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Fields {
    /// The name that is shown.
    pub display_name: String,
    /// Phone number as somebody typed it.
    pub phone: Option<String>,
    /// E-mail address as somebody typed it.
    pub email: Option<String>,
    /// Who wrote `email`; `None` when nobody knows.
    pub email_source: Option<EmailSource>,
    /// Where the picture is.
    pub avatar_url: Option<String>,
    /// When something last happened with the contact.
    pub last_activity_at: Option<DateTime<Utc>>,
    /// Fields of the application, by [`ExtraField::key`].
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Without the values, which are personal data.
impl fmt::Debug for Fields {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fields")
            .field("phone", &self.phone.is_some())
            .field("email", &self.email.is_some())
            .field("extra", &self.extra.len())
            .finish_non_exhaustive()
    }
}

/// Which side's value a merge keeps. A side without a value never wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pick {
    /// That of the contact which stays.
    Target,
    /// That of the contact which goes.
    Source,
    /// Both, for a field with [`MergeRule::Join`].
    Both,
}

/// The choices of a merge, by the name of the field in JSON: `displayName`, `phone`, `email`, `avatarUrl` or the key of
/// an [`ExtraField`]. Fields without a choice keep the value of the contact that stays.
pub type Picks = BTreeMap<String, Pick>;

/// What a merge does with a field of the application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MergeRule {
    /// The contact that stays keeps its value, or takes the other's when it has none.
    TargetFirst,
    /// The same, unless the merge picks the other side.
    Choice,
    /// The stricter value wins and nobody can choose. The values, from the loosest to the strictest; any other counts
    /// as the loosest.
    Stricter(&'static [&'static str]),
    /// Like `Choice`, and the texts of both sides can be joined.
    Join {
        /// What stands between the two.
        separator: &'static str,
        /// Most characters of the result.
        max_chars: usize,
        /// The code of the error for a longer one.
        too_long_code: &'static str,
    },
}

/// A field that the application keeps on contacts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtraField {
    key: &'static str,
    rule: MergeRule,
}

/// Names in the JSON of a snapshot that are taken.
const OWN: [&str; 7] = [
    "displayName",
    "phone",
    "email",
    "emailSource",
    "avatarUrl",
    "lastActivityAt",
    "createdAt",
];

impl ExtraField {
    /// A field with its name in JSON. Snapshots of merges keep the name, so it never changes.
    ///
    /// # Panics
    ///
    /// When the contact has a field of that name already.
    #[must_use]
    pub fn new(key: &'static str, rule: MergeRule) -> Self {
        assert!(!OWN.contains(&key), "{key} is a field of every contact");
        Self { key, rule }
    }

    /// Its name.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        self.key
    }

    /// What a merge does with it.
    #[must_use]
    pub const fn rule(&self) -> MergeRule {
        self.rule
    }
}

/// Why fields cannot be merged as asked.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FieldProblem {
    /// Nobody can choose this for this field, or there is no such field.
    Choice(String),
    /// The joined text is too long; the code of [`MergeRule::Join`].
    TooLong(&'static str),
}

/// What the contact that stays has after a merge. A field of the application without a rule follows
/// [`MergeRule::TargetFirst`].
///
/// # Errors
///
/// A choice that is not possible, or two texts that are too long together.
pub fn merged_fields(
    source: &Fields,
    target: &Fields,
    picks: &Picks,
    extra: &[ExtraField],
) -> Result<Fields, FieldProblem> {
    let rule_of = |key: &str| {
        let field = extra.iter().find(|field| field.key == key);
        field.map_or(MergeRule::TargetFirst, |field| field.rule)
    };
    for (key, pick) in picks {
        let possible = match key.as_str() {
            "displayName" | "phone" | "email" | "avatarUrl" => *pick != Pick::Both,
            key => match rule_of(key) {
                MergeRule::Choice => *pick != Pick::Both,
                MergeRule::Join { .. } => true,
                MergeRule::TargetFirst | MergeRule::Stricter(_) => false,
            },
        };
        if !possible {
            return Err(FieldProblem::Choice(key.clone()));
        }
    }
    let from_source = |key: &str| picks.get(key) == Some(&Pick::Source);
    let either = |key: &str, source: &Option<String>, target: &Option<String>| {
        let (first, second) = if from_source(key) {
            (source, target)
        } else {
            (target, source)
        };
        first.clone().or_else(|| second.clone())
    };
    // Who wrote an address goes with it, so one that a program wrote never becomes the team's.
    let of_source = if from_source("email") {
        source.email.is_some()
    } else {
        target.email.is_none()
    };
    let with_email = if of_source { source } else { target };

    let mut merged = Map::new();
    for key in target.extra.keys().chain(source.extra.keys()) {
        let side = |fields: &Fields| {
            fields
                .extra
                .get(key)
                .filter(|value| !value.is_null())
                .cloned()
        };
        let value = extra_value(
            rule_of(key),
            picks.get(key).copied(),
            side(source),
            side(target),
        )?;
        merged.insert(key.clone(), value.unwrap_or_default());
    }
    Ok(Fields {
        display_name: if from_source("displayName") {
            source.display_name.clone()
        } else {
            target.display_name.clone()
        },
        phone: either("phone", &source.phone, &target.phone),
        email: with_email.email.clone(),
        email_source: with_email
            .email_source
            .filter(|_| with_email.email.is_some()),
        avatar_url: either("avatarUrl", &source.avatar_url, &target.avatar_url),
        last_activity_at: source.last_activity_at.max(target.last_activity_at),
        extra: merged,
    })
}

fn extra_value(
    rule: MergeRule,
    pick: Option<Pick>,
    source: Option<Value>,
    target: Option<Value>,
) -> Result<Option<Value>, FieldProblem> {
    let (Some(source), Some(target)) = (&source, &target) else {
        return Ok(target.or(source));
    };
    let value = match (rule, pick) {
        (MergeRule::Stricter(order), _) => {
            let rank = |value: &Value| order.iter().position(|known| value == known);
            if rank(source) > rank(target) {
                source
            } else {
                target
            }
        }
        (
            MergeRule::Join {
                separator,
                max_chars,
                too_long_code,
            },
            Some(Pick::Both),
        ) => match (source.as_str(), target.as_str()) {
            (Some(source), Some(target)) if source != target => {
                let joined = format!("{target}{separator}{source}");
                if joined.chars().count() > max_chars {
                    return Err(FieldProblem::TooLong(too_long_code));
                }
                return Ok(Some(joined.into()));
            }
            _ => target,
        },
        (_, Some(Pick::Source)) => source,
        _ => target,
    };
    Ok(Some(value.clone()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn rules() -> [ExtraField; 4] {
        [
            ExtraField::new("plan", MergeRule::TargetFirst),
            ExtraField::new("city", MergeRule::Choice),
            ExtraField::new("replies", MergeRule::Stricter(&["on", "held", "off"])),
            ExtraField::new(
                "advice",
                MergeRule::Join {
                    separator: "\n\n",
                    max_chars: 12,
                    too_long_code: "advice_too_long",
                },
            ),
        ]
    }

    fn fields(value: Value) -> Fields {
        serde_json::from_value(value).unwrap()
    }

    fn picks(picks: &[(&str, Pick)]) -> Picks {
        picks
            .iter()
            .map(|(key, pick)| ((*key).to_owned(), *pick))
            .collect()
    }

    fn merged(source: Value, target: Value, chosen: &[(&str, Pick)]) -> Value {
        let merged = merged_fields(&fields(source), &fields(target), &picks(chosen), &rules());
        serde_json::to_value(merged.unwrap()).unwrap()
    }

    #[test]
    fn a_side_without_a_value_never_wins() {
        for key in ["phone", "email", "avatarUrl", "city", "advice", "plan"] {
            let (none, a, b) = (json!({}), json!({key: "a"}), json!({key: "b"}));
            assert_eq!(merged(a.clone(), none.clone(), &[])[key], "a", "{key}");
            assert_eq!(merged(none.clone(), b.clone(), &[])[key], "b", "{key}");
            assert_eq!(merged(a.clone(), b.clone(), &[])[key], "b", "{key}");
            if key != "plan" {
                let chosen = [(key, Pick::Source)];
                assert_eq!(merged(a, b.clone(), &chosen)[key], "a", "{key}");
                assert_eq!(merged(none.clone(), b.clone(), &chosen)[key], "b", "{key}");
                assert_eq!(merged(json!({key: null}), b, &chosen)[key], "b", "{key}");
            }
        }
        let named = |name: &str| json!({"displayName": name});
        assert_eq!(merged(named("a"), named("b"), &[])["displayName"], "b");
        let chosen = [("displayName", Pick::Source)];
        assert_eq!(merged(named("a"), named("b"), &chosen)["displayName"], "a");
    }

    #[test]
    fn who_wrote_an_address_goes_with_it() {
        let ai = json!({"email": "a@x", "emailSource": "ai"});
        let team = json!({"email": "b@x", "emailSource": "team"});
        let unknown = json!({"email": "c@x"});
        assert_eq!(merged(ai.clone(), team.clone(), &[])["emailSource"], "team");
        let source = [("email", Pick::Source)];
        assert_eq!(merged(ai.clone(), team, &source)["emailSource"], "ai");
        assert_eq!(merged(ai.clone(), json!({}), &[])["emailSource"], "ai");
        assert_eq!(merged(ai.clone(), unknown, &[])["emailSource"], Value::Null);
        assert_eq!(merged(json!({}), ai, &source)["emailSource"], "ai");
    }

    #[test]
    fn the_stricter_value_and_the_later_time_win() {
        for (a, b, wins) in [
            ("on", "off", "off"),
            ("off", "held", "off"),
            ("held", "on", "held"),
            ("new", "on", "on"),
        ] {
            let (a, b) = (json!({"replies": a}), json!({"replies": b}));
            assert_eq!(merged(a, b, &[])["replies"], wins);
        }
        let at = |time: &str| json!({"lastActivityAt": time});
        let (early, late) = (at("2026-01-01T00:00:00Z"), at("2026-02-01T00:00:00Z"));
        let last = "2026-02-01T00:00:00Z";
        assert_eq!(
            merged(early.clone(), late.clone(), &[])["lastActivityAt"],
            last
        );
        assert_eq!(merged(late.clone(), early, &[])["lastActivityAt"], last);
        assert_eq!(merged(json!({}), late, &[])["lastActivityAt"], last);
    }

    #[test]
    fn texts_are_joined_when_they_fit() {
        let both = [("advice", Pick::Both)];
        let advice = |text: &str| json!({"advice": text});
        assert_eq!(
            merged(advice("سلام!"), advice("گفتن"), &both)["advice"],
            "گفتن\n\nسلام!"
        );
        assert_eq!(
            merged(advice("same"), advice("same"), &both)["advice"],
            "same"
        );
        assert_eq!(merged(advice("one"), json!({}), &both)["advice"], "one");
        let (a, b) = (fields(advice("seven..")), fields(advice("four")));
        assert_eq!(
            merged_fields(&a, &b, &picks(&both), &rules()),
            Err(FieldProblem::TooLong("advice_too_long"))
        );
    }

    #[test]
    fn impossible_choices_are_refused() {
        for (key, pick) in [
            ("phone", Pick::Both),
            ("city", Pick::Both),
            ("replies", Pick::Source),
            ("plan", Pick::Source),
            ("lastActivityAt", Pick::Source),
            ("nothing", Pick::Target),
        ] {
            let none = Fields::default();
            assert_eq!(
                merged_fields(&none, &none, &picks(&[(key, pick)]), &rules()),
                Err(FieldProblem::Choice(key.to_owned()))
            );
        }
    }

    #[test]
    #[should_panic(expected = "a field of every contact")]
    fn a_name_has_one_meaning() {
        let _ = ExtraField::new("createdAt", MergeRule::Choice);
    }

    #[test]
    fn values_stay_out_of_logs() {
        let shown = format!(
            "{:?}",
            fields(json!({"displayName": "Ann", "phone": "0912"}))
        );
        assert!(!shown.contains("Ann") && !shown.contains("0912"), "{shown}");
    }
}
