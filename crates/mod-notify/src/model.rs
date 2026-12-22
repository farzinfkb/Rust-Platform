//! API types of the template endpoints.

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::catalog::{Channel, Entry};

/// A placeholder the template may use.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TemplateVariable {
    /// Written as `{{name}}`.
    pub name: String,
    /// What the value is, in the language of the request.
    pub description: String,
    /// Value used by the preview.
    pub sample: String,
    /// The body must contain it.
    pub required: bool,
    /// False for secrets such as the login code: never allowed in the subject.
    pub allowed_in_subject: bool,
}

/// The text the code sends when no override is active.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TemplateText {
    /// E-mail only.
    pub subject: Option<String>,
    /// Text of the message, with `{{variable}}` placeholders.
    pub body: String,
}

/// A staff-written replacement.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TemplateOverride {
    /// Replacement subject (e-mail only).
    pub subject: Option<String>,
    /// Replacement text, with `{{variable}}` placeholders.
    pub body: String,
    /// A disabled override is kept but the default is sent.
    pub enabled: bool,
    /// When the override was created.
    pub created_at: DateTime<Utc>,
    /// When the override was last changed.
    pub updated_at: DateTime<Utc>,
    /// Staff member who last changed it.
    pub updated_by: Uuid,
}

/// One customisable message: event x channel x locale.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TemplateView {
    /// Event the message is sent for.
    pub event: String,
    /// Channel the message is sent on.
    pub channel: Channel,
    /// Language of the message (`fa`, `en` or `ar`).
    pub locale: String,
    /// What the message is, in the language of the request.
    pub description: String,
    /// The only placeholders the subject and body may use.
    pub variables: Vec<TemplateVariable>,
    /// Whether the channel has a subject (e-mail).
    pub has_subject: bool,
    /// Longest body accepted, in characters.
    pub max_body_length: u32,
    /// Longest subject accepted, in characters (applies when `has_subject` is true).
    pub max_subject_length: u32,
    /// The built-in text.
    pub default: TemplateText,
    /// The active replacement; `null` when the default is in use.
    #[serde(rename = "override")]
    #[schemars(rename = "override")]
    pub override_: Option<TemplateOverride>,
    /// `0` when no override exists, else the `If-Match` / `ETag` value for the next change.
    pub version: i32,
}

/// Replace (or create) the override of one message.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PutTemplateBody {
    /// Required for e-mail, not allowed for other channels. One line, at most 200 characters.
    pub subject: Option<String>,
    /// Plain text with `{{variable}}` placeholders, at most 5000 characters (4000 for Telegram).
    pub body: String,
    /// Default true.
    pub enabled: Option<bool>,
}

/// A draft to validate and render.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PreviewBody {
    /// Draft subject; required for e-mail, not allowed for other channels.
    pub subject: Option<String>,
    /// Draft text, with `{{variable}}` placeholders.
    pub body: String,
}

/// The template rendered with the sample values (nothing is sent).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TemplatePreview {
    /// Rendered subject; `null` for channels without one.
    pub subject: Option<String>,
    /// Rendered text.
    pub body: String,
}

/// What a change did to an override.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AuditAction {
    /// An override was added where there was none.
    Create,
    /// An existing override was changed.
    Update,
    /// The override was removed, restoring the built-in text.
    Delete,
}

impl AuditAction {
    /// Stable name, as serialized and stored.
    pub fn key(self) -> &'static str {
        match self {
            AuditAction::Create => "create",
            AuditAction::Update => "update",
            AuditAction::Delete => "delete",
        }
    }

    /// Inverse of [`AuditAction::key`]; `None` for any other string.
    pub fn parse(s: &str) -> Option<AuditAction> {
        match s {
            "create" => Some(AuditAction::Create),
            "update" => Some(AuditAction::Update),
            "delete" => Some(AuditAction::Delete),
            _ => None,
        }
    }
}

/// Filters, order and paging of the template change trail. Filters match exactly and combine.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct TemplateAuditQuery {
    /// Which page of the trail to return.
    #[serde(flatten)]
    pub page: kit_api::PageQuery,
    /// Only changes to messages of this event.
    pub event: Option<String>,
    /// Only changes to messages of this channel.
    pub channel: Option<Channel>,
    /// Only changes to messages in this language.
    pub locale: Option<String>,
    /// Only changes made by this staff member.
    pub actor_id: Option<Uuid>,
    /// `-at` (default, newest first) or `at`.
    pub ordering: Option<String>,
}

/// One recorded change of an override.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TemplateAuditEntry {
    /// Id of the entry.
    pub id: Uuid,
    /// Event of the changed message.
    pub event: String,
    /// Channel of the changed message.
    pub channel: Channel,
    /// Language of the changed message.
    pub locale: String,
    /// What the change did.
    pub action: AuditAction,
    /// Staff member who made the change.
    pub actor_id: Uuid,
    /// Display name of `actor_id`; absent when it cannot be resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor_name: Option<String>,
    /// `{subject, body, enabled}` before and after; `null` before a create and after a delete.
    pub before: Option<Value>,
    /// `{subject, body, enabled}` after the change; `null` after a delete.
    pub after: Option<Value>,
    /// Template version after the change (of the removed override for a delete).
    pub version: i32,
    /// When the change was made.
    pub at: DateTime<Utc>,
}

pub(crate) fn variables_of(entry: &Entry) -> Vec<TemplateVariable> {
    entry
        .vars
        .iter()
        .map(|v| TemplateVariable {
            name: v.name.to_owned(),
            description: v.description.get(kit_http::i18n::current()).to_owned(),
            sample: if entry.locale == "fa" {
                v.sample_fa
            } else {
                v.sample
            }
            .to_owned(),
            required: v.required,
            allowed_in_subject: !v.secret,
        })
        .collect()
}

// ------------------------------------------------------------------ examples

fn variables_example() -> Value {
    json!([
        {"name": "brand", "description": "Site brand name", "sample": "Acme", "required": false, "allowed_in_subject": true},
        {"name": "code", "description": "The one-time login code (required: a message without it is useless)", "sample": "123456", "required": true, "allowed_in_subject": false},
        {"name": "valid_minutes", "description": "How many minutes the code stays valid", "sample": "2", "required": false, "allowed_in_subject": true}
    ])
}

pub(crate) fn view_example() -> Value {
    json!({
        "event": "auth.otp",
        "channel": "email",
        "locale": "en",
        "description": "Login code e-mail, English block",
        "variables": variables_example(),
        "has_subject": true,
        "max_body_length": 5000,
        "max_subject_length": 200,
        "default": {
            "subject": "{{brand}} sign-in code",
            "body": "Your {{brand}} sign-in code:\n\n{{code}}\n\nThis code is valid for {{valid_minutes}} minutes."
        },
        "override": {
            "subject": "{{brand}}: your code",
            "body": "{{code}} is your {{brand}} code. It expires in {{valid_minutes}} minutes.",
            "enabled": true,
            "created_at": "2026-12-14T09:00:00Z",
            "updated_at": "2026-12-14T09:30:00Z",
            "updated_by": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a61"
        },
        "version": 2
    })
}

pub(crate) fn list_example() -> Value {
    json!({"results": [view_example()], "count": 1})
}

pub(crate) fn preview_example() -> Value {
    json!({
        "subject": "Acme: your code",
        "body": "123456 is your Acme code. It expires in 2 minutes."
    })
}

pub(crate) fn audit_example() -> Value {
    json!({"results": [{
        "id": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a70",
        "event": "auth.otp",
        "channel": "email",
        "locale": "en",
        "action": "update",
        "actor_id": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a61",
        "actor_name": "Sara Ahmadi",
        "before": {"subject": "{{brand}} code", "body": "{{code}}", "enabled": true},
        "after": {"subject": "{{brand}}: your code", "body": "{{code}} is your code.", "enabled": true},
        "version": 2,
        "at": "2026-12-14T09:30:00Z"
    }], "count": 1})
}
