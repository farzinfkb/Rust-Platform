//! The rules without I/O: how names and numbers compare, what a merge keeps, what an undo gives back and what a new
//! reason does to a suggestion.

mod fields;
mod handover;
mod mentions;
mod name;
mod phone;
mod replay;
mod snapshot;
mod suggestion;

pub use fields::{
    EmailSource, ExtraField, FieldProblem, Fields, MergeRule, Pick, Picks, merged_fields,
};
pub use handover::{Brought, Fate, Restated, Standing, handed_over};
pub use mentions::{MAX_MENTIONS, Mentions, email_key, mentions_in};
pub use name::{name_key, name_key_is_specific};
pub use phone::{phone_digits, same_phone};
pub use replay::{LaterMerge, undone_fields, without_merge};
pub use snapshot::{
    AcceptedSuggestion, Dismissed, MERGE_UNDO_DAYS, MergeSnapshot, MovedTags, SourceFields,
    SplitSnapshot, StoredSuggestion, UndoSnapshot, undo_window_open,
};
pub use suggestion::{MAX_REASONS, Outcome, Reason, Strength, SuggestionStatus, Upsert, upsert};
