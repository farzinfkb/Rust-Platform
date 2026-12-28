//! The rules without I/O: what the platforms allow, what a new state means and what a send does next.

mod action;
mod cursor;
mod delivery;
mod draft;
mod kinds;
mod text;
mod window;

pub use action::{ActionRefusal, ActionRules, Sent, action_refusal};
pub use cursor::{Cursor, SortTime};
pub use delivery::{
    AfterUnclear, Attempt, Limits, Next, Outcome, Plan, Situation, after, plan, refusal,
};
pub use draft::{
    Attachment, Button, Draft, DraftProblem, MAX_DRAFT_BYTES, TemplateRef, TextLimits,
};
pub use kinds::{
    AccountStatus, Action, Author, ConversationStatus, Direction, Failure, MessageStatus, Priority,
};
#[cfg(feature = "db")]
pub(crate) use text::start;
pub use text::{
    MAX_NAME_CHARS, MAX_TEXT_CHARS, MAX_URL_BYTES, PREVIEW_CHARS, address, clean, clean_json,
    comment_lock_key, name, preview, sender_lock_key,
};
pub use window::{ReplyWindow, Then, Window, WindowState};
