//! Clients of LLM providers.
//!
//! - [`HttpLlm`] is one provider with one key and one model, set by `LLM_*`, behind `ports::llm::LlmPort`.
//! - [`LlmRouter`] is many providers behind `ports::llm_chat::LlmChatPort`: each call names its model by a route and
//!   the tenant it is for, and the application finds the key ([`KeyResolver`]). It takes tools, files and structured
//!   answers, and lists the models of a provider and checks a key.
//! - [`OpenRouterCatalog`] knows what models can do and cost, behind `ports::llm_catalog::ModelCatalogPort`.
//! - [`TextOnly`] puts a router behind `LlmPort`, for callers that need text only.
//! - [`core`] has the rules about routes and text, which also build for wasm32.
//!
//! # What holds
//!
//! - Every call goes through `kit_egress::Egress`, so the destination follows its rules.
//! - A key is a `kit_egress::Secret` and goes into one header of a request to its own provider.
//! - A time limit for each request, a limit of calls in flight that answers "busy" at once, and a limit for the size
//!   of an answer.
//! - Logs have the provider, the route, the status, the latency and counts. They never have a prompt, an answer, the
//!   input of a tool or the body of an error.
//! - Nothing is tried again on the same route: a completion costs money, so the caller decides.
#![cfg_attr(
    feature = "client",
    doc = r#"
# Example

```no_run
use std::sync::Arc;
use kit_egress::{Egress, EgressConfig, Secret};
use kit_llm::{LlmRouter, StaticKeys, core::ProviderId};
use ports::llm_chat::{CallMeta, ChatMessage, ChatRequest, LlmChatPort};

# async fn demo(key: String) -> Result<(), Box<dyn std::error::Error>> {
let egress = Arc::new(Egress::new(EgressConfig::default())?);
let keys = StaticKeys::new().with(ProviderId::Anthropic, Secret::new(key));
let router = LlmRouter::builder(egress, Arc::new(keys)).build();

let question = ChatMessage::user("Which day follows Monday?");
let route = "direct/anthropic/claude-haiku-5-5";
let answer = router.chat(ChatRequest::new(route, CallMeta::app("demo"), vec![question], 500)).await?;
println!("{} for {} tokens", answer.text(), answer.usage.output_tokens);
# Ok(()) }
```
"#
)]
#![cfg_attr(
    test,
    allow(clippy::unwrap_used, reason = "a failed test should panic")
)]

pub mod core;

#[cfg(feature = "client")]
mod chat;
#[cfg(feature = "client")]
mod text;

#[cfg(feature = "client")]
pub use chat::{
    CatalogConfig, KeyCheck, KeyContext, KeyError, KeyResolver, ListError, ListedModel, LlmRouter,
    LlmRouterBuilder, MAX_LISTED_MODELS, MAX_MEDIA_BYTES, MAX_PART_BYTES, MAX_TEXT_BYTES,
    OpenRouterCatalog, StaticKeys, TextOnly,
};
#[cfg(feature = "client")]
pub use text::{
    DEFAULT_ANTHROPIC_BASE_URL, DEFAULT_ANTHROPIC_MODEL, DEFAULT_MAX_CONCURRENT,
    DEFAULT_TIMEOUT_SECS, EFFORTS, HttpLlm, LlmConfig, MAX_PROMPT_CHARS, Provider, TokenField,
    build,
};
