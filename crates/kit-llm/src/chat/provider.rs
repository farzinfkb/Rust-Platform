//! What each provider is: its address, its way to take a key and its format.

use kit_egress::{
    Secret,
    header::{self, HeaderName, HeaderValue},
};
use ports::llm_chat::ChatError;
use serde_json::Value;

use super::{
    anthropic, cohere, google, openai,
    wire::{Answer, Ask, Structure},
};
use crate::core::{MAX_ROUTE_CHARS, ProviderId};

/// The API root of a provider.
pub(super) const fn base_url(provider: ProviderId) -> &'static str {
    match provider {
        ProviderId::OpenRouter => "https://openrouter.ai/api/v1",
        ProviderId::Anthropic => "https://api.anthropic.com/v1",
        ProviderId::OpenAi => "https://api.openai.com/v1",
        ProviderId::Google => "https://generativelanguage.googleapis.com/v1beta",
        ProviderId::Mistral => "https://api.mistral.ai/v1",
        ProviderId::Xai => "https://api.x.ai/v1",
        ProviderId::DeepSeek => "https://api.deepseek.com",
        ProviderId::Groq => "https://api.groq.com/openai/v1",
        ProviderId::TogetherAi => "https://api.together.ai/v1",
        ProviderId::Fireworks => "https://api.fireworks.ai/inference/v1",
        ProviderId::Cohere => "https://api.cohere.com",
    }
}

/// The headers that carry a key. `None` when no header can hold it.
pub(super) fn auth(provider: ProviderId, key: &Secret) -> Option<Vec<(HeaderName, HeaderValue)>> {
    let secret = |text: &str| {
        let mut value = HeaderValue::from_str(text).ok()?;
        value.set_sensitive(true);
        Some(value)
    };
    let key = key.expose();
    Some(match provider {
        ProviderId::Anthropic => vec![
            (HeaderName::from_static("x-api-key"), secret(key)?),
            (
                HeaderName::from_static("anthropic-version"),
                HeaderValue::from_static(anthropic::VERSION),
            ),
        ],
        ProviderId::Google => vec![(HeaderName::from_static("x-goog-api-key"), secret(key)?)],
        _ => vec![(header::AUTHORIZATION, secret(&format!("Bearer {key}"))?)],
    })
}

/// How a provider gives structured answers.
pub(super) fn structure(provider: ProviderId) -> Structure {
    match provider {
        ProviderId::Anthropic => Structure::SchemaOnly,
        ProviderId::Google | ProviderId::Cohere => Structure::SchemaWithoutTools,
        _ => openai::preset(provider).structure,
    }
}

/// The path below the API root and the body.
pub(super) fn build(provider: ProviderId, ask: &Ask<'_>) -> Result<(String, Value), ChatError> {
    match provider {
        ProviderId::Anthropic => Ok(("/messages".into(), anthropic::body(ask)?)),
        ProviderId::Google => {
            let path = format!("/models/{}:generateContent", ask.model);
            Ok((path, google::body(ask)?))
        }
        ProviderId::Cohere => Ok(("/v2/chat".into(), cohere::body(ask)?)),
        _ => {
            let preset = openai::preset(provider);
            Ok(("/chat/completions".into(), openai::body(preset, ask)?))
        }
    }
}

/// Reads an answer with a good status.
pub(super) fn parse(
    provider: ProviderId,
    ask: &Ask<'_>,
    answer: Value,
) -> Result<Answer, ChatError> {
    let mut answer = match provider {
        ProviderId::Anthropic => anthropic::parse(answer),
        ProviderId::Google => google::parse(ask, answer),
        ProviderId::Cohere => cohere::parse(ask, answer),
        _ => openai::parse(openai::preset(provider), ask, answer),
    }?;
    answer.settle();
    // It ends up in logs and ledgers.
    let cut = |name: String| name.chars().take(MAX_ROUTE_CHARS).collect();
    answer.served_model = answer.served_model.map(cut);
    Ok(answer)
}
