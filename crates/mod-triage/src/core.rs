//! What sets a priority and a topic. No database and no model.

use std::collections::HashSet;

use kit_rules::match_key;
use serde::{Deserialize, Serialize};

/// Most topics of a workspace.
pub const MAX_TOPICS: usize = 30;
/// Longest name of a topic or a category, in characters.
pub const MAX_NAME: usize = 40;
/// Most categories of a workspace.
pub const MAX_CATEGORIES: usize = 30;
/// Most keywords of a topic.
pub const MAX_KEYWORDS: usize = 20;
/// Longest keyword, in characters.
pub const MAX_KEYWORD: usize = 60;

/// An enum whose values have a name in the database and in JSON.
macro_rules! named {
    ($(#[$about:meta])* $name:ident { $($(#[$doc:meta])* $value:ident = $text:literal,)+ }) => {
        $(#[$about])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($(#[$doc])* $value,)+ }

        impl $name {
            /// All of them.
            pub const ALL: &[Self] = &[$(Self::$value,)+];

            /// The name in the database and in JSON.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$value => $text,)+ }
            }

            /// The one with that name.
            #[must_use]
            pub fn parse(name: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|one| one.as_str() == name)
            }
        }
    };
}

named! {
    /// How soon a person should look at a conversation.
    Priority {
        /// Before the others.
        High = "high",
        /// In its turn.
        Normal = "normal",
        /// After the others.
        Low = "low",
    }
}

named! {
    /// Who set a priority.
    PrioritySource {
        /// The model, or nobody yet.
        Auto = "auto",
        /// A rule.
        Rule = "rule",
        /// A person. Nothing else changes it then.
        Manual = "manual",
    }
}

named! {
    /// Who set a topic. The first one stays, and only a person changes it.
    TopicSource {
        /// A keyword of the topic was in the text.
        Keyword = "keyword",
        /// The model.
        Ai = "ai",
        /// A person, also when they said that there is none.
        Manual = "manual",
    }
}

named! {
    /// How the customer seems to feel.
    Mood {
        /// Content.
        Happy = "happy",
        /// Nothing shows.
        Neutral = "neutral",
        /// Does not understand something.
        Confused = "confused",
        /// Fears that something goes wrong.
        Worried = "worried",
        /// Disappointed.
        Upset = "upset",
        /// About to leave, or worse.
        Angry = "angry",
    }
}

/// A priority and where it comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriorityState {
    /// The priority.
    pub priority: Priority,
    /// Who set it.
    pub source: PrioritySource,
    /// Why: the name of the rule, or what the model says.
    pub reason: Option<String>,
}

/// The priority of a score between 0 and 100.
#[must_use]
pub const fn priority_from_score(score: u8) -> Priority {
    match score {
        70.. => Priority::High,
        31..70 => Priority::Normal,
        ..=30 => Priority::Low,
    }
}

/// What the priority becomes, or `None` when it stays as it is.
///
/// A person's stays. Then the rule decides, if one matches, and then the score of the model. A priority that a rule had
/// set goes back to normal when no rule matches any more and there is no score. Give the score from before when the model
/// did not answer this time.
#[must_use]
pub fn decide_priority(
    source: PrioritySource,
    rule: Option<(Priority, &str)>,
    score: Option<(u8, Option<&str>)>,
) -> Option<PriorityState> {
    let set = |priority, source, reason: Option<&str>| {
        let reason = reason.map(str::to_owned);
        Some(PriorityState {
            priority,
            source,
            reason,
        })
    };
    match (source, rule, score) {
        (PrioritySource::Manual, ..) | (PrioritySource::Auto, None, None) => None,
        (_, Some((priority, name)), _) => set(priority, PrioritySource::Rule, Some(name)),
        (_, None, Some((score, reason))) => {
            set(priority_from_score(score), PrioritySource::Auto, reason)
        }
        (PrioritySource::Rule, None, None) => set(Priority::Normal, PrioritySource::Auto, None),
    }
}

/// Something that customers write about: a product, a service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Topic {
    /// Its name, one of a kind in the workspace.
    pub name: String,
    /// Words that set it without a model.
    #[serde(default)]
    pub keywords: Vec<String>,
}

/// The topics without spaces at the ends of names and keywords, and with each keyword once.
///
/// # Errors
///
/// `topics` for too many or two with the same name, `topic_name` or `topic_keywords`.
pub fn checked_topics(mut topics: Vec<Topic>) -> Result<Vec<Topic>, &'static str> {
    let mut names = HashSet::new();
    if topics.len() > MAX_TOPICS {
        return Err("topics");
    }
    for topic in &mut topics {
        topic.name = topic.name.trim().to_owned();
        let key = match_key(&topic.name);
        if key.is_empty() || !fits(&topic.name, MAX_NAME) {
            return Err("topic_name");
        }
        if !names.insert(key) {
            return Err("topics");
        }
        let mut seen = HashSet::new();
        let words = topic.keywords.iter().map(|word| word.trim().to_owned());
        topic.keywords = words.filter(|word| seen.insert(match_key(word))).collect();
        let good = |word: &String| !match_key(word).is_empty() && fits(word, MAX_KEYWORD);
        if topic.keywords.len() > MAX_KEYWORDS || !topic.keywords.iter().all(good) {
            return Err("topic_keywords");
        }
    }
    Ok(topics)
}

/// The categories without spaces at their ends and with each once.
///
/// # Errors
///
/// `categories` for too many, or one that is empty or too long.
pub fn checked_categories(categories: Vec<String>) -> Result<Vec<String>, &'static str> {
    let mut seen = HashSet::new();
    let mut kept = Vec::with_capacity(categories.len().min(MAX_CATEGORIES));
    for name in &categories {
        let name = name.trim();
        let key = match_key(name);
        if key.is_empty() || !fits(name, MAX_NAME) {
            return Err("categories");
        }
        if seen.insert(key) {
            kept.push(name.to_owned());
        }
        if kept.len() > MAX_CATEGORIES {
            return Err("categories");
        }
    }
    Ok(kept)
}

fn fits(text: &str, chars: usize) -> bool {
    text.chars().count() <= chars && !text.contains('\0')
}

/// The first topic of the list with a keyword in one of the texts.
#[must_use]
pub fn topic_by_keyword<'a, T: AsRef<str>>(topics: &'a [Topic], texts: &[T]) -> Option<&'a Topic> {
    // Once for each text: there can be hundreds of keywords.
    let texts: Vec<_> = texts.iter().map(|text| match_key(text.as_ref())).collect();
    let within = |word: &String| {
        let word = match_key(word);
        !word.is_empty() && texts.iter().any(|text| text.contains(&word))
    };
    topics
        .iter()
        .find(|topic| topic.keywords.iter().any(within))
}

/// The name in the list that this one stands for: letter forms and spaces do not matter.
#[must_use]
pub fn name_in<'a>(name: &str, mut names: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let key = match_key(name);
    names.find(|one| !key.is_empty() && match_key(one) == key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn topic(name: &str, keywords: &[&str]) -> Topic {
        Topic {
            name: name.to_owned(),
            keywords: keywords.iter().map(|word| (*word).to_owned()).collect(),
        }
    }

    #[test]
    fn a_score_becomes_a_priority() {
        for (score, priority) in [
            (0, Priority::Low),
            (30, Priority::Low),
            (31, Priority::Normal),
            (69, Priority::Normal),
            (70, Priority::High),
            (100, Priority::High),
        ] {
            assert_eq!(priority_from_score(score), priority, "{score}");
        }
    }

    #[test]
    fn a_person_goes_before_a_rule_and_a_rule_before_the_model() {
        use PrioritySource::{Auto, Manual, Rule};
        let rule = Some((Priority::Low, "spam"));
        let score = Some((90, Some("ready to buy")));
        let state = |priority, source, reason: Option<&str>| {
            Some(PriorityState {
                priority,
                source,
                reason: reason.map(str::to_owned),
            })
        };
        assert_eq!(decide_priority(Manual, rule, score), None);
        for source in [Auto, Rule] {
            let by_rule = state(Priority::Low, Rule, Some("spam"));
            assert_eq!(decide_priority(source, rule, score), by_rule);
            let by_model = state(Priority::High, Auto, Some("ready to buy"));
            assert_eq!(decide_priority(source, None, score), by_model);
        }
        assert_eq!(decide_priority(Auto, None, None), None);
        let back = state(Priority::Normal, Auto, None);
        assert_eq!(decide_priority(Rule, None, None), back);
    }

    #[test]
    fn topics_are_cleaned_and_checked() {
        let topics = vec![topic("  Shoes ", &["boot", " Boot ", "heel"])];
        let clean = checked_topics(topics).unwrap();
        assert_eq!(clean, [topic("Shoes", &["boot", "heel"])]);
        for (bad, field) in [
            (vec![topic(" ", &[])], "topic_name"),
            (vec![topic(&"x".repeat(41), &[])], "topic_name"),
            (vec![topic("a\0", &[])], "topic_name"),
            (vec![topic("كيف", &[]), topic("کیف", &[])], "topics"),
            (vec![topic("a", &[""])], "topic_keywords"),
            (vec![topic("a", &[&"x".repeat(61)])], "topic_keywords"),
        ] {
            assert_eq!(checked_topics(bad), Err(field));
        }
        let many = (0..31).map(|n| topic(&n.to_string(), &[])).collect();
        assert_eq!(checked_topics(many), Err("topics"));
        let words: Vec<_> = (0..21).map(|n| n.to_string()).collect();
        let words: Vec<_> = words.iter().map(String::as_str).collect();
        assert_eq!(
            checked_topics(vec![topic("a", &words)]),
            Err("topic_keywords")
        );
    }

    #[test]
    fn categories_are_cleaned_and_checked() {
        let checked = |names: &[&str]| {
            checked_categories(names.iter().map(|name| (*name).to_owned()).collect())
        };
        assert_eq!(
            checked(&[" Sales", "sales ", "Help"]).unwrap(),
            ["Sales", "Help"]
        );
        let many: Vec<_> = (0..=MAX_CATEGORIES).map(|n| n.to_string()).collect();
        assert!(checked_categories(many[1..].to_vec()).is_ok());
        assert_eq!(checked_categories(many), Err("categories"));
        for bad in [" ", "a\0", &"x".repeat(MAX_NAME + 1)] {
            assert_eq!(checked(&[bad]), Err("categories"));
        }
    }

    #[test]
    fn the_first_topic_of_the_list_wins() {
        let topics = [topic("Shoes", &["boot"]), topic("Bags", &["كيف", "bag"])];
        let found = |texts: &[&str]| topic_by_keyword(&topics, texts).map(|one| one.name.as_str());
        assert_eq!(found(&["a BAG", "and boots"]), Some("Shoes"));
        assert_eq!(found(&["یک کیف"]), Some("Bags"));
        assert_eq!(found(&["hello"]), None);
        assert_eq!(found(&[]), None);
        let names = || topics.iter().map(|one| one.name.as_str());
        assert_eq!(name_in(" shoes", names()), Some("Shoes"));
        assert_eq!(name_in("Hats", names()), None);
        assert_eq!(name_in("", ["", "a"].into_iter()), None);
    }

    #[test]
    fn a_name_is_read_back() {
        for mood in Mood::ALL {
            assert_eq!(Mood::parse(mood.as_str()), Some(*mood));
        }
        assert_eq!(Priority::parse("urgent"), None);
        assert_eq!(TopicSource::parse("ai"), Some(TopicSource::Ai));
        assert_eq!(PrioritySource::parse("rule"), Some(PrioritySource::Rule));
    }
}
