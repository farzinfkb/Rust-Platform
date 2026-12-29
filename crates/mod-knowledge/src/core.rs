//! What an entry must be like, and which one a text asks for. No database.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use kit_rules::match_key;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Longest question, in characters.
pub const MAX_QUESTION: usize = 300;
/// Longest answer and longest text of a playbook, in characters.
pub const MAX_TEXT: usize = 2_000;
/// Longest name of a playbook, in characters.
pub const MAX_NAME: usize = 80;
/// Longest description of when a playbook applies, in characters.
pub const MAX_APPLIES: usize = 500;
/// Most keywords of an entry.
pub const MAX_KEYWORDS: usize = 50;
/// Longest keyword, in characters.
pub const MAX_KEYWORD: usize = 60;
/// Most files of a playbook.
pub const MAX_ASSETS: usize = 5;

/// A question that customers ask often, and its answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaqDraft {
    /// The question, as a customer would ask it.
    pub question: String,
    /// The answer.
    pub answer: String,
    /// Words that get the answer without a model. None: it is only for the prompt.
    #[serde(default)]
    pub keywords: Vec<String>,
    /// Whether it is used.
    #[serde(default = "yes")]
    pub enabled: bool,
}

/// What happens when a playbook applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybookAction {
    /// The model follows its text.
    Guide,
    /// The customer gets its text and its files.
    SendFiles,
    /// The customer gets its text, or the usual one for this, and a person takes over.
    Hold,
}

impl PlaybookAction {
    /// The name in the database and in JSON.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Guide => "guide",
            Self::SendFiles => "send_files",
            Self::Hold => "hold",
        }
    }

    /// The action with that name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Guide, Self::SendFiles, Self::Hold]
            .into_iter()
            .find(|action| action.as_str() == name)
    }
}

/// What to do in a certain case: "somebody wants to negotiate the price: hand over".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybookDraft {
    /// Its name, one of a kind in the workspace. A model chooses it by this name.
    pub name: String,
    /// When it applies, in plain words for the model.
    pub applies: String,
    /// What happens then.
    pub action: PlaybookAction,
    /// For [`PlaybookAction::Guide`] what the model has to do, else what the customer gets.
    #[serde(default)]
    pub text: String,
    /// The files to send, in this order.
    #[serde(default)]
    pub asset_ids: Vec<Uuid>,
    /// Words that apply it without a model. Not for [`PlaybookAction::Guide`], which needs one.
    #[serde(default)]
    pub keywords: Vec<String>,
    /// Whether it is used.
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

/// A question as it is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FaqItem {
    /// Its id.
    pub id: Uuid,
    /// What it says.
    #[serde(flatten)]
    pub draft: FaqDraft,
    /// When it was added.
    pub created_at: DateTime<Utc>,
    /// When its content last changed. Another place in the order is no change.
    pub updated_at: DateTime<Utc>,
}

/// A playbook as it is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Playbook {
    /// Its id.
    pub id: Uuid,
    /// What it says.
    #[serde(flatten)]
    pub draft: PlaybookDraft,
    /// When it was added.
    pub created_at: DateTime<Utc>,
    /// When its content last changed. Another place in the order is no change.
    pub updated_at: DateTime<Utc>,
}

impl FaqDraft {
    /// Without spaces at the ends and with each keyword once.
    ///
    /// # Errors
    ///
    /// The name of the field that is empty, too long or has too many entries.
    pub fn checked(mut self) -> Result<Self, &'static str> {
        trim(&mut self.question, MAX_QUESTION).ok_or("question")?;
        trim(&mut self.answer, MAX_TEXT).ok_or("answer")?;
        // Of signs alone, it would be the same as every other such question.
        if match_key(&self.question).is_empty() || self.answer.is_empty() {
            return Err(if self.answer.is_empty() {
                "answer"
            } else {
                "question"
            });
        }
        self.keywords = keywords(self.keywords).ok_or("keywords")?;
        Ok(self)
    }
}

impl PlaybookDraft {
    /// Without spaces at the ends, with each keyword once, and without files when it does not send any.
    ///
    /// # Errors
    ///
    /// The name of the field that is empty, too long, has too many entries, or does not go with the action.
    pub fn checked(mut self) -> Result<Self, &'static str> {
        trim(&mut self.name, MAX_NAME).ok_or("name")?;
        trim(&mut self.applies, MAX_APPLIES).ok_or("applies")?;
        trim(&mut self.text, MAX_TEXT).ok_or("text")?;
        self.keywords = keywords(self.keywords).ok_or("keywords")?;
        let sends = self.action == PlaybookAction::SendFiles;
        if !sends {
            self.asset_ids.clear();
        }
        let files: HashSet<_> = self.asset_ids.iter().collect();
        let guide = self.action == PlaybookAction::Guide;
        for (bad, field) in [
            (match_key(&self.name).is_empty(), "name"),
            (self.applies.is_empty(), "applies"),
            (guide && self.text.is_empty(), "text"),
            (guide && !self.keywords.is_empty(), "keywords"),
            (files.len() != self.asset_ids.len(), "asset_ids"),
            (files.len() > MAX_ASSETS, "asset_ids"),
            (sends && files.is_empty(), "asset_ids"),
        ] {
            if bad {
                return Err(field);
            }
        }
        Ok(self)
    }
}

/// `None` when it is too long, or has the NUL that the database refuses.
fn trim(text: &mut String, most: usize) -> Option<()> {
    let trimmed = text.trim();
    if trimmed.len() != text.len() {
        *text = trimmed.to_owned();
    }
    (text.chars().count() <= most && !text.contains('\0')).then_some(())
}

fn keywords(words: Vec<String>) -> Option<Vec<String>> {
    if words.len() > MAX_KEYWORDS {
        return None;
    }
    let mut seen = HashSet::new();
    let mut kept = Vec::with_capacity(words.len());
    for mut word in words {
        trim(&mut word, MAX_KEYWORD)?;
        let key = match_key(&word);
        // It would never be found.
        if key.is_empty() {
            return None;
        }
        if seen.insert(key) {
            kept.push(word);
        }
    }
    Some(kept)
}

/// The first of `words` that `text` has in it, as `kit_rules::contains_key` compares them.
#[must_use]
pub fn first_keyword<'a>(text: &str, words: &'a [String]) -> Option<&'a str> {
    keyword_in(&match_key(text), words)
}

/// The same with a text that is folded already: one message is compared with thousands of words.
fn keyword_in<'a>(key: &str, words: &'a [String]) -> Option<&'a str> {
    let found = words.iter().find(|word| {
        let word = match_key(word);
        !word.is_empty() && key.contains(&word)
    });
    found.map(String::as_str)
}

/// The first playbook that is on and has a keyword in `text`, with that keyword. Never a [`PlaybookAction::Guide`].
#[must_use]
pub fn match_playbook<'a>(
    text: &str,
    playbooks: &'a [Playbook],
) -> Option<(&'a Playbook, &'a str)> {
    let key = match_key(text);
    playbooks
        .iter()
        .filter(|one| one.draft.enabled && one.draft.action != PlaybookAction::Guide)
        .find_map(|one| Some((one, keyword_in(&key, &one.draft.keywords)?)))
}

/// The first question that is on and has a keyword in `text`, with that keyword.
#[must_use]
pub fn match_faq<'a>(text: &str, items: &'a [FaqItem]) -> Option<(&'a FaqItem, &'a str)> {
    let key = match_key(text);
    let mut items = items.iter().filter(|one| one.draft.enabled);
    items.find_map(|one| Some((one, keyword_in(&key, &one.draft.keywords)?)))
}

/// The playbook that a model named. It may write the name in another way: other letter forms, case or spaces.
#[must_use]
pub fn playbook_named<'a>(name: &str, playbooks: &'a [Playbook]) -> Option<&'a Playbook> {
    let key = match_key(name);
    let mut playbooks = playbooks.iter().filter(|one| one.draft.enabled);
    playbooks.find(|one| match_key(&one.draft.name) == key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn faq(question: &str, keywords: &[&str]) -> FaqDraft {
        FaqDraft {
            question: question.to_owned(),
            answer: "Yes".to_owned(),
            keywords: keywords.iter().map(|&word| word.to_owned()).collect(),
            enabled: true,
        }
    }

    fn playbook(name: &str, action: PlaybookAction) -> PlaybookDraft {
        PlaybookDraft {
            name: name.to_owned(),
            applies: "always".to_owned(),
            action,
            text: "Do it".to_owned(),
            asset_ids: Vec::new(),
            keywords: Vec::new(),
            enabled: true,
        }
    }

    fn stored<const N: usize>(drafts: [PlaybookDraft; N]) -> Vec<Playbook> {
        let id = Uuid::nil();
        let at = DateTime::UNIX_EPOCH;
        let stored = |draft| Playbook {
            id,
            draft,
            created_at: at,
            updated_at: at,
        };
        drafts.map(stored).into()
    }

    #[test]
    fn a_question_is_checked() {
        let good = faq("  Open? ", &["hours", " Hours", "ساعت"])
            .checked()
            .unwrap();
        assert_eq!(
            (&*good.question, &good.keywords[..]),
            ("Open?", &["hours".to_owned(), "ساعت".to_owned()][..])
        );
        for (question, words, field) in [
            ("", vec![], "question"),
            ("\u{200C}ـ", vec![], "question"),
            ("a\0", vec![], "question"),
            (&*"x".repeat(301), vec![], "question"),
            ("a", vec![" "], "keywords"),
            ("a", vec!["ـ"], "keywords"),
            ("a", vec!["a\0b"], "keywords"),
            ("a", vec!["x"; 51], "keywords"),
        ] {
            assert_eq!(faq(question, &words).checked(), Err(field), "{question:?}");
        }
        let empty = FaqDraft {
            answer: " ".to_owned(),
            ..faq("a", &[])
        };
        assert_eq!(empty.checked(), Err("answer"));
        let most = "ی".repeat(300);
        assert!(faq(&most, &[]).checked().is_ok(), "characters, not bytes");
    }

    #[test]
    fn a_playbook_goes_with_its_action() {
        use PlaybookAction::{Guide, Hold, SendFiles};
        let files = |n: u128| (1..=n).map(Uuid::from_u128).collect::<Vec<_>>();
        let of = |action, text: &str, asset_ids, keywords: &[&str]| {
            let draft = PlaybookDraft {
                text: text.to_owned(),
                asset_ids,
                keywords: keywords.iter().map(|&word| word.to_owned()).collect(),
                ..playbook("a", action)
            };
            draft.checked().map(|_| ())
        };
        assert_eq!(of(Guide, "ask first", vec![], &[]), Ok(()));
        assert_eq!(of(Guide, " ", vec![], &[]), Err("text"));
        assert_eq!(of(Guide, "ask", vec![], &["a"]), Err("keywords"));
        let files_of_no_use = PlaybookDraft {
            asset_ids: files(9),
            ..playbook("a", Guide)
        };
        assert!(files_of_no_use.checked().unwrap().asset_ids.is_empty());
        assert_eq!(of(SendFiles, "", files(5), &["a"]), Ok(()));
        assert_eq!(of(SendFiles, "", vec![], &[]), Err("asset_ids"));
        assert_eq!(of(SendFiles, "", files(6), &[]), Err("asset_ids"));
        assert_eq!(
            of(SendFiles, "", vec![Uuid::nil(); 2], &[]),
            Err("asset_ids")
        );
        assert_eq!(of(Hold, "", vec![], &["a"]), Ok(()));
        assert_eq!(playbook(" ـ ", Hold).checked(), Err("name"));
        let never = PlaybookDraft {
            applies: String::new(),
            ..playbook("a", Hold)
        };
        assert_eq!(never.checked(), Err("applies"));
        for action in [Guide, SendFiles, Hold] {
            assert_eq!(PlaybookAction::parse(action.as_str()), Some(action));
            assert_eq!(serde_json::to_value(action).unwrap(), action.as_str());
        }
        assert_eq!(PlaybookAction::parse("other"), None);
    }

    #[test]
    fn the_first_with_a_keyword_applies() {
        let with = |name: &str, action, words: &[&str], enabled| PlaybookDraft {
            keywords: words.iter().map(|&word| word.to_owned()).collect(),
            enabled,
            ..playbook(name, action)
        };
        let all = stored([
            with("off", PlaybookAction::Hold, &["ثبت شرکت"], false),
            // Not stored like this, but never applied either.
            with("guide", PlaybookAction::Guide, &["ثبت شرکت"], true),
            with("none", PlaybookAction::Hold, &[], true),
            with(
                "Forms",
                PlaybookAction::SendFiles,
                &["form", "ثبت شرکت"],
                true,
            ),
            with("later", PlaybookAction::Hold, &["ثبت"], true),
        ]);
        let found = |text| match_playbook(text, &all).map(|(one, word)| (&*one.draft.name, word));
        assert_eq!(found("برای ثبت‌شرکت"), Some(("Forms", "ثبت شرکت")));
        assert_eq!(found("ثبت نام"), Some(("later", "ثبت")));
        assert_eq!(found("سلام"), None);
        assert_eq!(found(""), None);

        let named = |name| playbook_named(name, &all).map(|one| &*one.draft.name);
        assert_eq!(named(" forms"), Some("Forms"));
        assert_eq!(named("off"), None);
        assert_eq!(named(""), None);
    }

    #[test]
    fn a_question_with_a_keyword_answers() {
        let id = Uuid::nil();
        let off = FaqDraft {
            enabled: false,
            ..faq("Off", &["price"])
        };
        let items = [
            off,
            faq("Prompt only", &[]),
            faq("Price", &["cost", "price"]),
        ];
        let at = DateTime::UNIX_EPOCH;
        let items = items.map(|draft| FaqItem {
            id,
            draft,
            created_at: at,
            updated_at: at,
        });
        let found = match_faq("What PRICE?", &items).unwrap();
        assert_eq!((&*found.0.draft.question, found.1), ("Price", "price"));
        assert_eq!(match_faq("Hello", &items), None);
        let words = ["agent".to_owned(), "human".to_owned()];
        assert_eq!(first_keyword("a Human, please", &words), Some("human"));
        assert_eq!(first_keyword("", &words), None);
    }
}
