//! Rules that people write: conditions under names, compared with facts, and the first rule that matches.
//!
//! - **The application names the conditions** in a [`RuleSchema`]: which fact each looks at and how it compares. A rule is
//!   stored as plain JSON, `{"keywords": ["price"], "channels": ["mail"]}`.
//! - **All conditions of a rule** must match, and of each condition any value. A rule without a condition matches nothing,
//!   and a fact that is not known matches nothing.
//! - **Words** are found as people write them: [`match_key`] knows the letters that Persian and Arabic writers vary.
//! - **Only what is needed**: [`facts_needed`] says which facts the rules look at, before they are loaded.
//!
//! No I/O, so a page can show with the same code what a rule would do.
//!
//! ```
//! use kit_rules::{Compare, Conditions, Facts, GroupSpec, RuleSchema, first_match};
//! use serde_json::json;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let schema = RuleSchema::new([
//!     GroupSpec::new("keywords", "texts", Compare::Contains).at_most(50, 60),
//!     GroupSpec::new("channels", "channel", Compare::Exact).only(&["mail", "chat"]),
//! ])?;
//! let rules = [
//!     ("mail", Conditions::parse(&schema, &json!({"channels": ["mail"]}))?),
//!     ("price", Conditions::parse(&schema, &json!({"keywords": ["قيمت"], "channels": ["chat"]}))?),
//! ];
//! let facts = Facts::new()
//!     .with("texts", ["سلام، قیمت چنده؟"])
//!     .with("channel", ["chat"]);
//! let found = first_match(&schema, &rules, |rule| &rule.1, &facts);
//! assert_eq!(found.map(|rule| rule.0), Some("price"));
//! # Ok(())
//! # }
//! ```

mod fold;
mod rules;

pub use fold::{contains_key, match_key, normalize};
pub use rules::{
    Compare, ConditionError, Conditions, Facts, GroupSpec, RuleSchema, SchemaError, facts_needed,
    first_match,
};
