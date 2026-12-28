//! Conditions, facts, and whether they match.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde_json::{Map, Value};

use crate::match_key;

/// How the values of a condition compare with a fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Compare {
    /// The fact has the value somewhere in it, as [`contains_key`](crate::contains_key) finds it. For words in a text.
    Contains,
    /// Both are the same as [`match_key`] sees them. For names that people type.
    SameKey,
    /// Both are the same, letter for letter. For codes and ids.
    Exact,
}

/// A condition that rules can have.
#[derive(Debug, Clone, Copy)]
pub struct GroupSpec {
    name: &'static str,
    fact: &'static str,
    compare: Compare,
    max_items: usize,
    max_chars: usize,
    only: Option<&'static [&'static str]>,
}

impl GroupSpec {
    /// The condition `name`, which looks at the fact `fact`. It has at most 30 values of 100 characters.
    #[must_use]
    pub const fn new(name: &'static str, fact: &'static str, compare: Compare) -> Self {
        Self {
            name,
            fact,
            compare,
            max_items: 30,
            max_chars: 100,
            only: None,
        }
    }

    /// Other limits for the number of values and the characters in each.
    #[must_use]
    pub const fn at_most(mut self, items: usize, chars: usize) -> Self {
        self.max_items = items;
        self.max_chars = chars;
        self
    }

    /// Allows these values only.
    #[must_use]
    pub const fn only(mut self, values: &'static [&'static str]) -> Self {
        self.only = Some(values);
        self
    }
}

/// Two conditions of a schema have this name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("two conditions are called {0}")]
pub struct SchemaError(pub &'static str);

/// The conditions that the rules of one kind can have.
#[derive(Debug, Clone)]
pub struct RuleSchema(BTreeMap<&'static str, GroupSpec>);

impl RuleSchema {
    /// With these conditions.
    ///
    /// # Errors
    ///
    /// When two have the same name.
    pub fn new(groups: impl IntoIterator<Item = GroupSpec>) -> Result<Self, SchemaError> {
        let mut all = BTreeMap::new();
        for group in groups {
            if all.insert(group.name, group).is_some() {
                return Err(SchemaError(group.name));
            }
        }
        Ok(Self(all))
    }
}

/// Why conditions are refused. It names the condition when the schema has it, and never repeats what was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ConditionError {
    /// They are no JSON object.
    #[error("conditions are an object of lists")]
    NoObject,
    /// The schema has no condition of a name that is in it.
    #[error("there is no such condition")]
    Unknown,
    /// Not a list of texts.
    #[error("{0} is a list of texts")]
    NoList(&'static str),
    /// It has too many values.
    #[error("{0} has too many values")]
    TooMany(&'static str),
    /// A value is empty, too long or not one of those allowed.
    #[error("{0} has a value that is not allowed")]
    Value(&'static str),
}

/// A value, and what it is compared by.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Item {
    text: String,
    key: String,
}

impl Item {
    fn new(text: String) -> Self {
        let key = match_key(&text);
        Self { text, key }
    }

    fn meets(&self, compare: Compare, fact: &Item) -> bool {
        match compare {
            Compare::Exact => self.text == fact.text,
            // A value of which nothing is left would be in every text.
            _ if self.key.is_empty() => false,
            Compare::Contains => fact.key.contains(&self.key),
            Compare::SameKey => self.key == fact.key,
        }
    }
}

/// The conditions of one rule.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Conditions(BTreeMap<&'static str, Vec<Item>>);

impl Conditions {
    /// Reads them from JSON, an object of lists. Spaces around a value are cut off. A condition with an empty list is the
    /// same as none.
    ///
    /// # Errors
    ///
    /// When they do not follow the schema.
    pub fn parse(schema: &RuleSchema, value: &Value) -> Result<Self, ConditionError> {
        let mut all = BTreeMap::new();
        for (name, values) in value.as_object().ok_or(ConditionError::NoObject)? {
            let group = schema.0.get(&**name).ok_or(ConditionError::Unknown)?;
            let values = values
                .as_array()
                .ok_or(ConditionError::NoList(group.name))?;
            if values.len() > group.max_items {
                return Err(ConditionError::TooMany(group.name));
            }
            let mut items = Vec::with_capacity(values.len());
            for value in values {
                let text = value.as_str().ok_or(ConditionError::NoList(group.name))?;
                let text = text.trim();
                // The database cannot store NUL.
                if text.is_empty()
                    || text.contains('\0')
                    || text.chars().count() > group.max_chars
                    || group.only.is_some_and(|only| !only.contains(&text))
                {
                    return Err(ConditionError::Value(group.name));
                }
                items.push(Item::new(text.to_owned()));
            }
            all.insert(group.name, items);
        }
        Ok(Self(all))
    }

    /// The JSON to store, which [`parse`](Self::parse) reads.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let groups = self.0.iter().map(|(name, items)| {
            let texts = items.iter().map(|item| item.text.clone().into());
            ((*name).to_owned(), Value::Array(texts.collect()))
        });
        Value::Object(groups.collect::<Map<_, _>>())
    }

    /// Whether there is no condition, so that the rule matches nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.set().next().is_none()
    }

    /// Whether every condition matches one of its values. A condition that the schema does not have never does.
    #[must_use]
    pub fn matches(&self, schema: &RuleSchema, facts: &Facts) -> bool {
        !self.is_empty()
            && self.set().all(|(name, items)| {
                let Some(group) = schema.0.get(name) else {
                    return false;
                };
                let facts = facts.0.get(group.fact).map_or(&[][..], Vec::as_slice);
                items
                    .iter()
                    .any(|item| facts.iter().any(|fact| item.meets(group.compare, fact)))
            })
    }

    fn set(&self) -> impl Iterator<Item = (&'static str, &[Item])> {
        let all = self.0.iter();
        all.filter(|(_, items)| !items.is_empty())
            .map(|(name, items)| (*name, items.as_slice()))
    }
}

/// What the rules are compared with. One that is left out, or has no value, matches no condition.
#[derive(Clone, Default)]
pub struct Facts(BTreeMap<&'static str, Vec<Item>>);

/// The names and how many values each has: they are what people wrote.
impl fmt::Debug for Facts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let all = self.0.iter();
        f.debug_map()
            .entries(all.map(|(name, values)| (name, values.len())))
            .finish()
    }
}

impl Facts {
    /// None.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds values of a fact: one, several, or none with an [`Option`].
    #[must_use]
    pub fn with<V: Into<String>>(
        mut self,
        name: &'static str,
        values: impl IntoIterator<Item = V>,
    ) -> Self {
        let values = values.into_iter().map(|value| Item::new(value.into()));
        self.0.entry(name).or_default().extend(values);
        self
    }
}

/// The first rule that matches, in the order given. For more than the conditions, filter the rules before.
pub fn first_match<R>(
    schema: &RuleSchema,
    rules: impl IntoIterator<Item = R>,
    conditions: impl Fn(&R) -> &Conditions,
    facts: &Facts,
) -> Option<R> {
    let mut rules = rules.into_iter();
    rules.find(|rule| conditions(rule).matches(schema, facts))
}

/// The facts that these conditions look at. The others need not be loaded.
pub fn facts_needed<'a>(
    schema: &RuleSchema,
    conditions: impl IntoIterator<Item = &'a Conditions>,
) -> BTreeSet<&'static str> {
    let names = conditions.into_iter().flat_map(Conditions::set);
    names
        .filter_map(|(name, _)| schema.0.get(name).map(|group| group.fact))
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const MOODS: &[&str] = &["happy", "upset", "angry"];

    fn schema() -> RuleSchema {
        RuleSchema::new([
            GroupSpec::new("keywords", "texts", Compare::Contains).at_most(50, 60),
            GroupSpec::new("categories", "category", Compare::SameKey).at_most(30, 40),
            GroupSpec::new("moods", "mood", Compare::Exact).only(MOODS),
            GroupSpec::new("tagIds", "tags", Compare::Exact),
        ])
        .unwrap()
    }

    fn facts() -> Facts {
        Facts::new()
            .with("texts", ["سلام، میلگرد ۱۶ می‌خوام", "Rebar 16?"])
            .with("category", Some("آهن"))
            .with("mood", Some("angry"))
            .with("tags", ["t1", "t2"])
    }

    fn parse(value: &Value) -> Conditions {
        Conditions::parse(&schema(), value).unwrap()
    }

    #[test]
    fn every_condition_and_any_value() {
        for (conditions, expected) in [
            (json!({"keywords": ["ميلگرد", "تیرآهن"]}), true),
            (json!({"keywords": ["می خوام"]}), true),
            (json!({"keywords": ["REBAR"]}), true),
            (json!({"keywords": ["ـ"]}), false),
            (
                json!({"keywords": ["میلگرد"], "categories": ["قیر"]}),
                false,
            ),
            (json!({"categories": ["اهن"], "tagIds": ["t9", "t1"]}), true),
            (json!({"categories": ["آه"]}), false),
            (json!({"moods": ["upset", "angry"]}), true),
            (json!({"moods": ["happy"]}), false),
            (json!({"tagIds": ["T1"]}), false),
            (json!({"tagIds": ["t"]}), false),
            (json!({"keywords": ["میلگرد"], "moods": []}), true),
            (json!({"keywords": []}), false),
            (json!({}), false),
        ] {
            let parsed = parse(&conditions);
            assert_eq!(
                parsed.matches(&schema(), &facts()),
                expected,
                "{conditions}"
            );
            assert_eq!(parsed.to_json(), conditions, "as it was stored");
        }
    }

    #[test]
    fn a_fact_that_is_not_known_matches_nothing() {
        let bare = Facts::new().with("mood", None::<String>);
        for conditions in [
            json!({"keywords": ["a"]}),
            json!({"categories": ["a"]}),
            json!({"moods": ["angry"]}),
            json!({"tagIds": ["t1"]}),
        ] {
            assert!(
                !parse(&conditions).matches(&schema(), &bare),
                "{conditions}"
            );
        }
        // Rules that were stored for another schema.
        let less = RuleSchema::new([]).unwrap();
        assert!(!parse(&json!({"tagIds": ["t1"]})).matches(&less, &facts()));
    }

    #[test]
    fn what_a_schema_refuses() {
        let long = "x".repeat(61);
        for (value, error) in [
            (json!([]), ConditionError::NoObject),
            (json!({"withinHours": 2}), ConditionError::Unknown),
            (json!({"moods": "angry"}), ConditionError::NoList("moods")),
            (json!({"moods": [1]}), ConditionError::NoList("moods")),
            (
                json!({"moods": ["furious"]}),
                ConditionError::Value("moods"),
            ),
            (
                json!({"keywords": ["  "]}),
                ConditionError::Value("keywords"),
            ),
            (
                json!({"keywords": ["a\0b"]}),
                ConditionError::Value("keywords"),
            ),
            (
                json!({"keywords": [long]}),
                ConditionError::Value("keywords"),
            ),
            (
                json!({"keywords": vec!["x"; 51]}),
                ConditionError::TooMany("keywords"),
            ),
        ] {
            assert_eq!(Conditions::parse(&schema(), &value), Err(error), "{value}");
        }
        let trimmed = parse(&json!({"keywords": [" iron ", "م".repeat(60)]}));
        assert_eq!(trimmed.to_json()["keywords"][0], "iron");
        let twice = [GroupSpec::new("a", "b", Compare::Exact); 2];
        assert_eq!(RuleSchema::new(twice).unwrap_err(), SchemaError("a"));
    }

    #[test]
    fn the_first_that_matches() {
        let rules = [
            ("a", parse(&json!({"moods": ["happy"]}))),
            ("b", parse(&json!({"moods": ["angry"]}))),
            ("c", parse(&json!({"keywords": ["rebar"]}))),
        ];
        let first = |facts: &Facts, without: &str| {
            let rules = rules.iter().filter(|rule| rule.0 != without);
            first_match(&schema(), rules, |rule| &rule.1, facts).map(|rule| rule.0)
        };
        assert_eq!(first(&facts(), ""), Some("b"));
        assert_eq!(first(&facts(), "b"), Some("c"));
        assert_eq!(first(&Facts::new(), ""), None);
        let needed = facts_needed(&schema(), rules.iter().map(|rule| &rule.1));
        assert_eq!(needed.into_iter().collect::<Vec<_>>(), ["mood", "texts"]);
        let empty = parse(&json!({"tagIds": []}));
        assert!(facts_needed(&schema(), [&empty]).is_empty());
    }

    #[test]
    fn facts_are_not_printed() {
        let shown = format!("{:?}", Facts::new().with("texts", ["hush"]));
        assert_eq!(shown, r#"{"texts": 1}"#);
    }
}
