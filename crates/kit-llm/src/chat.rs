//! Many providers behind [`ports::llm_chat::LlmChatPort`].

mod admin;
mod anthropic;
mod catalog;
mod check;
mod cohere;
mod decimal;
mod google;
mod http;
mod keys;
mod openai;
mod provider;
mod router;
mod text_only;
mod wire;

#[cfg(test)]
mod tests;

pub use admin::{KeyCheck, ListError, ListedModel, MAX_LISTED_MODELS};
pub use catalog::{CatalogConfig, OpenRouterCatalog};
pub use check::{MAX_MEDIA_BYTES, MAX_PART_BYTES, MAX_TEXT_BYTES};
pub use keys::{KeyContext, KeyError, KeyResolver, StaticKeys};
pub use router::{LlmRouter, LlmRouterBuilder};
pub use text_only::TextOnly;
