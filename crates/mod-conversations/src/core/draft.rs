use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::clean_json;

/// Most bytes of a draft as JSON.
pub const MAX_DRAFT_BYTES: usize = 64 << 10;

/// Something that hangs on a message: a file, a place, a card.
///
/// The words come from the adapter of a channel and from the application; this module only keeps them.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Attachment {
    /// What it is, such as `image` or `location`.
    pub kind: String,
    /// Its name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Its media type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    /// Its size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Where the content is. Nothing secret, such as an address with a token in it.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub source: Value,
    /// The rest, such as the length of a voice message.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub details: Value,
}

impl Attachment {
    /// One of this kind.
    #[must_use]
    pub fn new(kind: impl Into<String>, source: Value) -> Self {
        Self {
            kind: kind.into(),
            name: None,
            mime: None,
            size: None,
            source,
            details: Value::Null,
        }
    }

    /// The card with which somebody shared their own phone number. Only for a channel that vouches for it: another
    /// contact with this number is taken for the same person.
    #[must_use]
    pub fn own_card(phone: impl Into<String>) -> Self {
        Self {
            details: json!({"phone": phone.into(), "own": true}),
            ..Self::new("contact", Value::Null)
        }
    }

    /// The number of an [`own_card`](Self::own_card).
    #[must_use]
    pub fn own_phone(&self) -> Option<&str> {
        (self.kind == "contact" && self.details["own"] == true)
            .then(|| self.details["phone"].as_str())?
    }
}

/// Redacted: the name of a file and the source of it can tell who somebody is.
impl fmt::Debug for Attachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Attachment")
            .field("kind", &self.kind)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// A button under a message.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Button {
    /// What it says.
    pub text: String,
    /// What comes back when somebody presses it.
    pub data: String,
}

/// Redacted.
impl fmt::Debug for Button {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Button").finish_non_exhaustive()
    }
}

/// A template that the platform approved, with what goes into its gaps.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateRef {
    /// Its name.
    pub name: String,
    /// Its language.
    pub language: String,
    /// For each gap its name, where it has one, and the text.
    pub parameters: Vec<(Option<String>, String)>,
}

/// Redacted: the gaps hold names and numbers of people.
impl fmt::Debug for TemplateRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TemplateRef")
            .field("name", &self.name)
            .field("language", &self.language)
            .field("parameters", &self.parameters.len())
            .finish()
    }
}

/// What is to be sent.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Draft {
    /// Words.
    Text {
        /// The words.
        text: String,
        /// Buttons under them.
        #[serde(default)]
        buttons: Vec<Button>,
    },
    /// A file, for which the provider finds the content by its source.
    File {
        /// The file.
        file: Attachment,
        /// Words under it.
        #[serde(default)]
        caption: Option<String>,
    },
    /// A template. It may be sent when nothing else may.
    Template {
        /// Which one.
        template: TemplateRef,
        /// How it reads with its gaps filled, for the history.
        #[serde(default)]
        text: Option<String>,
    },
}

/// Redacted: counts only.
impl fmt::Debug for Draft {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text { text, buttons } => {
                write!(f, "Text({} bytes, {} buttons)", text.len(), buttons.len())
            }
            Self::File { file, .. } => write!(f, "File({file:?})"),
            Self::Template { template, .. } => write!(f, "Template({template:?})"),
        }
    }
}

/// Most characters that a channel takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextLimits {
    /// Of a message.
    pub text: usize,
    /// Of the words under a file.
    pub caption: usize,
}

/// Why a draft cannot be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftProblem {
    /// It says nothing.
    Empty,
    /// It has more characters than the channel takes, or more than [`MAX_DRAFT_BYTES`] in all.
    TooLong,
    /// It has the zero character, which cannot be stored.
    Unreadable,
}

impl Draft {
    /// Words only.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            buttons: Vec::new(),
        }
    }

    /// The words of it.
    #[must_use]
    pub fn words(&self) -> Option<&str> {
        match self {
            Self::Text { text, .. } => Some(text),
            Self::File { caption, .. } => caption.as_deref(),
            Self::Template { text, .. } => text.as_deref(),
        }
    }

    /// Its file.
    #[must_use]
    pub fn file(&self) -> Option<&Attachment> {
        match self {
            Self::File { file, .. } => Some(file),
            _ => None,
        }
    }

    /// Its buttons.
    #[must_use]
    pub fn buttons(&self) -> &[Button] {
        match self {
            Self::Text { buttons, .. } => buttons,
            _ => &[],
        }
    }

    /// Its template.
    #[must_use]
    pub fn template(&self) -> Option<&TemplateRef> {
        match self {
            Self::Template { template, .. } => Some(template),
            _ => None,
        }
    }

    /// Whether a channel with these limits can take it.
    ///
    /// # Errors
    ///
    /// What is wrong with it.
    pub fn check(&self, limits: TextLimits) -> Result<(), DraftProblem> {
        let blank = |text: &str| text.trim().is_empty();
        let empty = match self {
            Self::Text { text, buttons } => {
                blank(text) || buttons.iter().any(|b| blank(&b.text) || b.data.is_empty())
            }
            Self::File { file, .. } => blank(&file.kind),
            Self::Template { template, .. } => blank(&template.name) || blank(&template.language),
        };
        if empty {
            return Err(DraftProblem::Empty);
        }
        let most = match self {
            Self::Text { .. } => limits.text,
            Self::File { .. } => limits.caption,
            Self::Template { .. } => usize::MAX,
        };
        let long = self.words().is_some_and(|text| text.chars().count() > most);
        let value = self.value();
        if long || value.to_string().len() > MAX_DRAFT_BYTES {
            return Err(DraftProblem::TooLong);
        }
        if clean_json(value.clone()) != value {
            return Err(DraftProblem::Unreadable);
        }
        Ok(())
    }

    /// The same for two drafts, each an answer to `reply_to`, exactly when they say the same. It tells a repeated
    /// request from another one.
    #[must_use]
    pub fn fingerprint(&self, reply_to: Option<Uuid>) -> [u8; 32] {
        let mut value = json!([self.value(), reply_to]);
        value.sort_all_objects();
        Sha256::digest(value.to_string()).into()
    }

    fn value(&self) -> Value {
        // Nothing in it can fail to be JSON.
        serde_json::to_value(self).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: TextLimits = TextLimits {
        text: 10,
        caption: 3,
    };

    fn file(source: Value, caption: Option<&str>) -> Draft {
        Draft::File {
            file: Attachment::new("image", source),
            caption: caption.map(str::to_owned),
        }
    }

    #[test]
    fn a_draft_says_something_and_fits() {
        use DraftProblem::{Empty, TooLong, Unreadable};
        let button = |text: &str, data: &str| Draft::Text {
            text: "a".to_owned(),
            buttons: vec![Button {
                text: text.to_owned(),
                data: data.to_owned(),
            }],
        };
        let template = |name: &str| Draft::Template {
            template: TemplateRef {
                name: name.to_owned(),
                language: "fa".to_owned(),
                parameters: vec![],
            },
            text: Some("longer than ten".to_owned()),
        };
        for (draft, want) in [
            (Draft::text("سلام سلام!"), Ok(())),
            (Draft::text("سلام سلام!!"), Err(TooLong)),
            (Draft::text(" \n"), Err(Empty)),
            (Draft::text("a\0"), Err(Unreadable)),
            (Draft::text("\\u0000"), Ok(())),
            (button("ok", "1"), Ok(())),
            (button(" ", "1"), Err(Empty)),
            (button("ok", ""), Err(Empty)),
            (file(json!("k"), None), Ok(())),
            (file(json!("k"), Some("abcd")), Err(TooLong)),
            (file(json!("k".repeat(MAX_DRAFT_BYTES)), None), Err(TooLong)),
            (template("hello"), Ok(())),
            (template(""), Err(Empty)),
        ] {
            assert_eq!(draft.check(LIMITS), want, "{draft:?}");
        }
    }

    #[test]
    fn fingerprints_go_by_what_is_said() {
        let print = |text: &str| {
            let source: Value = serde_json::from_str(text).unwrap();
            file(source, None).fingerprint(None)
        };
        assert_eq!(
            print(r#"{"a":1,"b":{"c":2,"d":3}}"#),
            print(r#"{"b":{"d":3,"c":2},"a":1}"#)
        );
        assert_ne!(print(r#"{"a":1}"#), print(r#"{"a":2}"#));
        assert_ne!(
            Draft::text("a").fingerprint(None),
            file(json!("a"), None).fingerprint(None)
        );
        let answer = Draft::text("a").fingerprint(Some(Uuid::nil()));
        assert_ne!(Draft::text("a").fingerprint(None), answer);
        // It is stored: the same draft has the same one in every version.
        let hex: String = Draft::text("a")
            .fingerprint(None)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let want = Sha256::digest(br#"[{"buttons":[],"kind":"text","text":"a"},null]"#);
        let want: String = want.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, want);
    }

    #[test]
    fn nothing_personal_is_printed() {
        let secret = "SECRET";
        let mut attached = Attachment::new("image", json!(secret));
        attached.name = Some(secret.to_owned());
        let drafts = [
            Draft::Text {
                text: secret.to_owned(),
                buttons: vec![Button {
                    text: secret.to_owned(),
                    data: secret.to_owned(),
                }],
            },
            Draft::File {
                file: attached,
                caption: Some(secret.to_owned()),
            },
            Draft::Template {
                template: TemplateRef {
                    name: "hello".to_owned(),
                    language: "fa".to_owned(),
                    parameters: vec![(None, secret.to_owned())],
                },
                text: Some(secret.to_owned()),
            },
        ];
        let told = format!("{drafts:?} {:?}", drafts[0].buttons());
        assert!(!told.contains(secret), "{told}");
    }
}
