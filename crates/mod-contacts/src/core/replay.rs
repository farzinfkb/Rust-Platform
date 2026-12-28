use serde_json::Value;

use super::{ExtraField, FieldProblem, Fields, Pick, Picks, merged_fields};

/// A merge into the same contact that came after the one that is undone, and still holds.
#[derive(Debug, Clone, PartialEq)]
pub struct LaterMerge {
    /// The contact that went.
    pub source: Fields,
    /// The one that stayed, before it.
    pub before: Fields,
    /// The one that stayed, after it.
    pub after: Fields,
    /// What was chosen.
    pub picks: Picks,
}

/// Takes a merge out of what happened to a contact, and returns what the contact has then. `before` and `after` are what
/// the merge made of it, `later` are those since, the oldest first: they become what they would have been without it, so
/// that they can be undone, too.
///
/// A value that somebody changed since is not one of the merge any more and stays.
#[must_use]
pub fn without_merge(
    now: &Fields,
    before: &Fields,
    after: &Fields,
    later: &mut [LaterMerge],
    extra: &[ExtraField],
) -> Fields {
    let (mut with, mut without) = (after.clone(), before.clone());
    for merge in later {
        let before = undone_fields(&merge.before, &without, &with);
        let again = merged_again(&merge.source, &before, &merge.picks, extra);
        // Where nothing changed before it, it did what it did, also when the application has other rules by now.
        let after = by_field(&before, &merge.before, &merge.after, &again);
        with = std::mem::replace(&mut merge.after, after.clone());
        without = after;
        merge.before = before;
    }
    undone_fields(now, &without, &with)
}

/// As [`merged_fields`], without the choices that are not possible now.
fn merged_again(source: &Fields, target: &Fields, picks: &Picks, extra: &[ExtraField]) -> Fields {
    let mut picks = picks.clone();
    loop {
        match merged_fields(source, target, &picks, extra) {
            Ok(merged) => return merged,
            Err(FieldProblem::Choice(key)) => drop(picks.remove(&key)),
            Err(FieldProblem::TooLong(_)) => picks.retain(|_, pick| *pick != Pick::Both),
        }
    }
}

/// What the contact that stayed has after an undo. A field that the merge changed goes back to what it was `before`,
/// unless somebody changed it since: then it is no longer what it was right `after` the merge.
#[must_use]
pub fn undone_fields(now: &Fields, before: &Fields, after: &Fields) -> Fields {
    by_field(now, after, before, now)
}

/// Each field of `equal` where `one` and `other` agree about it, and of `different` where they do not.
fn by_field(one: &Fields, other: &Fields, equal: &Fields, different: &Fields) -> Fields {
    fn of<T: PartialEq + Clone>(
        [one, other, equal, different]: [&Fields; 4],
        field: impl Fn(&Fields) -> T,
    ) -> T {
        field(if field(one) == field(other) {
            equal
        } else {
            different
        })
    }
    let all = [one, other, equal, different];
    let mut extra = different.extra.clone();
    for key in equal.extra.keys().chain(different.extra.keys()) {
        let value = of(all, |fields| -> Value {
            fields.extra.get(key).cloned().unwrap_or_default()
        });
        if !value.is_null() || extra.contains_key(key) {
            extra.insert(key.clone(), value);
        }
    }
    // Who wrote an address goes with it.
    let (email, email_source) = of(all, |fields| (fields.email.clone(), fields.email_source));
    Fields {
        display_name: of(all, |fields| fields.display_name.clone()),
        phone: of(all, |fields| fields.phone.clone()),
        email,
        email_source,
        avatar_url: of(all, |fields| fields.avatar_url.clone()),
        last_activity_at: of(all, |fields| fields.last_activity_at),
        extra,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::core::{EmailSource, MergeRule};

    const RULES: &[(&str, MergeRule)] = &[
        ("replies", MergeRule::Stricter(&["on", "held", "off"])),
        (
            "advice",
            MergeRule::Join {
                separator: "+",
                max_chars: 5,
                too_long_code: "advice_too_long",
            },
        ),
    ];

    fn rules() -> Vec<ExtraField> {
        let rules = RULES.iter();
        rules
            .map(|(key, rule)| ExtraField::new(key, *rule))
            .collect()
    }

    fn fields(value: Value) -> Fields {
        serde_json::from_value(value).unwrap()
    }

    /// Merges the contacts one after the other into one with `start`, undoes the merges in this order, and returns what
    /// is there after each.
    fn undone(start: Value, sources: &[(Value, &[(&str, Pick)])], order: &[usize]) -> Vec<Fields> {
        let mut now = fields(start);
        let mut merges = Vec::new();
        for (nth, (source, picks)) in sources.iter().enumerate() {
            let picks = picks.iter().map(|(key, pick)| ((*key).to_owned(), *pick));
            let (source, picks) = (fields(source.clone()), Picks::from_iter(picks));
            let after = merged_fields(&source, &now, &picks, &rules()).unwrap();
            let before = std::mem::replace(&mut now, after.clone());
            merges.push((
                nth,
                LaterMerge {
                    source,
                    before,
                    after,
                    picks,
                },
            ));
        }
        let mut seen = Vec::new();
        for nth in order {
            let at = merges.iter().position(|(id, _)| id == nth).unwrap();
            let (_, gone) = merges.remove(at);
            let (ids, mut later): (Vec<_>, Vec<_>) = merges.drain(at..).unzip();
            now = without_merge(&now, &gone.before, &gone.after, &mut later, &rules());
            merges.extend(ids.into_iter().zip(later));
            seen.push(now.clone());
        }
        seen
    }

    #[test]
    fn an_undo_leaves_what_changed_since() {
        let before =
            fields(json!({"displayName": "A", "phone": "1", "city": "x", "replies": "on"}));
        let after = fields(json!({
            "displayName": "B", "phone": "1", "email": "b@x", "emailSource": "team", "city": "y", "replies": "off",
            "plan": "p",
        }));
        assert_eq!(
            undone_fields(&after, &before, &after),
            Fields {
                extra: fields(json!({"city": "x", "replies": "on", "plan": null})).extra,
                ..before.clone()
            }
        );
        let mut now = after.clone();
        now.display_name = "C".into();
        now.phone = Some("2".into());
        now.email = Some("c@x".into());
        now.extra.insert("city".into(), json!("z"));
        now.extra.insert("since".into(), json!(1));
        let undone = undone_fields(&now, &before, &after);
        assert_eq!(undone.display_name, "C");
        assert_eq!(undone.phone.as_deref(), Some("2"));
        assert_eq!(undone.email.as_deref(), Some("c@x"));
        assert_eq!(undone.email_source, Some(EmailSource::Team));
        assert_eq!(undone.extra["city"], "z");
        assert_eq!(undone.extra["replies"], "on");
        assert_eq!(undone.extra["since"], 1);
    }

    #[test]
    fn a_value_goes_with_the_contact_it_came_from() {
        let one = |value: &str| json!({"phone": value});
        let picked: &[_] = &[("phone", Pick::Source)];
        let phones = |sources: &[_], order: &[usize]| -> Vec<Option<String>> {
            let seen = undone(json!({}), sources, order);
            seen.into_iter().map(|fields| fields.phone).collect()
        };
        let some = |value: &str| Some(value.to_owned());
        // The second number took the place of the first.
        let sources = [(one("1"), &[][..]), (one("2"), picked)];
        assert_eq!(phones(&sources, &[0, 1]), [some("2"), None]);
        assert_eq!(phones(&sources, &[1, 0]), [some("1"), None]);
        // The first was in the way of the second.
        let sources = [(one("1"), &[][..]), (one("2"), &[])];
        assert_eq!(phones(&sources, &[0, 1]), [some("2"), None]);
        // Both have the same.
        let sources = [(one("1"), &[][..]), (one("1"), &[])];
        assert_eq!(phones(&sources, &[0, 1]), [some("1"), None]);
        assert_eq!(phones(&sources, &[1, 0]), [some("1"), None]);
        // Three, from the middle.
        let sources = [(one("1"), &[][..]), (one("2"), picked), (one("3"), picked)];
        assert_eq!(phones(&sources, &[1, 2, 0]), [some("3"), some("1"), None]);
        assert_eq!(phones(&sources, &[1, 0, 2]), [some("3"), some("3"), None]);
    }

    #[test]
    fn strict_stays_strict_while_somebody_wants_it() {
        let off = || (json!({"replies": "off"}), &[][..]);
        for order in [[0, 1], [1, 0]] {
            let seen = undone(json!({"replies": "on"}), &[off(), off()], &order);
            let replies: Vec<_> = seen.iter().map(|one| &one.extra["replies"]).collect();
            assert_eq!(replies, ["off", "on"]);
        }
    }

    #[test]
    fn a_choice_that_is_impossible_now_is_left_out() {
        let advice = |text: &str| json!({"advice": text});
        let seen = undone(
            advice("abcd"),
            &[
                (advice("x"), &[("advice", Pick::Source)]),
                (advice("yz"), &[("advice", Pick::Both)]),
            ],
            &[0, 1],
        );
        let texts: Vec<_> = seen.iter().map(|one| &one.extra["advice"]).collect();
        assert_eq!(texts, ["abcd", "abcd"], "together they are too long");

        let mut later = LaterMerge {
            source: fields(advice("a")),
            before: fields(advice("b")),
            after: fields(advice("a")),
            picks: Picks::from([("advice".to_owned(), Pick::Source)]),
        };
        let (before, after) = (fields(advice("c")), fields(advice("b")));
        let now = later.after.clone();
        // The application has no such rule any more.
        let undone = without_merge(&now, &before, &after, std::slice::from_mut(&mut later), &[]);
        assert_eq!(undone.extra["advice"], "c");
    }

    #[test]
    fn a_change_between_two_merges_stays() {
        let mut later = LaterMerge {
            source: fields(json!({"displayName": "C"})),
            before: fields(json!({"displayName": "B", "phone": "5"})),
            after: fields(json!({"displayName": "B", "phone": "5"})),
            picks: Picks::new(),
        };
        let kept = later.clone();
        let (before, after) = (
            fields(json!({"displayName": "B"})),
            fields(json!({"displayName": "B", "phone": "1"})),
        );
        let now = later.after.clone();
        let undone = without_merge(&now, &before, &after, std::slice::from_mut(&mut later), &[]);
        assert_eq!((undone, later), (now, kept));
    }
}
