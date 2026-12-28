//! Finding a model of a provider in the list of the gateway.

use super::{ModelRoute, ProviderId, served::without_date};

/// A model name for comparing: lower case, without a `:variant`, dots as dashes. Lists and providers write versions
/// both ways (`claude-3.7-sonnet`, `claude-3-7-sonnet`).
#[must_use]
pub fn normal_model_id(id: &str) -> String {
    let base = id.split(':').next().unwrap_or_default();
    base.to_ascii_lowercase().replace('.', "-")
}

/// The name of the gateway's vendor for a provider's own models. `None` for those that host models of others.
fn vendor(provider: ProviderId) -> Option<&'static str> {
    match provider {
        ProviderId::Anthropic => Some("anthropic"),
        ProviderId::OpenAi => Some("openai"),
        ProviderId::Google => Some("google"),
        ProviderId::Mistral => Some("mistralai"),
        ProviderId::Xai => Some("x-ai"),
        ProviderId::DeepSeek => Some("deepseek"),
        ProviderId::Cohere => Some("cohere"),
        ProviderId::OpenRouter
        | ProviderId::Groq
        | ProviderId::TogetherAi
        | ProviderId::Fireworks => None,
    }
}

fn last_segment(id: &str) -> &str {
    id.rsplit('/').next().unwrap_or(id)
}

/// The id in the gateway's list `ids` that a route stands for.
///
/// A gateway id is itself. A direct one is looked for among the vendor's models, or by its last segment in the whole
/// list when the provider hosts models of others. The date of a release does not matter, but unless the vendor has
/// the very name only a single match counts. A `:variant` has a price of its own
/// and is never taken for a direct route.
pub fn catalog_id_of<'a>(ids: impl IntoIterator<Item = &'a str>, route: &str) -> Option<&'a str> {
    let route = ModelRoute::parse(route)?;
    let ids = ids.into_iter();
    let (provider, model) = match &route {
        ModelRoute::Gateway { model } => return ids.into_iter().find(|id| id == model),
        ModelRoute::Direct { provider, model } => (*provider, model.as_str()),
    };
    let vendor = vendor(provider);
    let same = |name: &str| without_date(&normal_model_id(name)).to_owned();
    let want = same(if vendor.is_some() {
        model
    } else {
        last_segment(model)
    });
    let mut found = None;
    let mut several = false;
    for id in ids.filter(|id| !id.contains(':')) {
        let name = match vendor {
            Some(v) => match id.strip_prefix(v).and_then(|r| r.strip_prefix('/')) {
                Some(name) => name,
                None => continue,
            },
            None => last_segment(id),
        };
        if vendor.is_some() && name == model {
            return Some(id);
        }
        if same(name) == want {
            several |= found.is_some();
            found = Some(id);
        }
    }
    found.filter(|_| !several)
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDS: [&str; 12] = [
        "anthropic/claude-sonnet-4.5",
        "openai/gpt-4o-mini",
        "openai/gpt-4o-mini:free",
        "mistralai/mistral-large",
        "x-ai/grok-4",
        "google/gemini-2.5-flash",
        "meta-llama/llama-3.3-70b-instruct",
        "one/shared",
        "two/shared",
        "cohere/a.b",
        "cohere/a-b",
        "openai/only-free:free",
    ];

    #[test]
    fn routes_are_found_in_the_list() {
        for (route, id) in [
            ("openai/gpt-4o-mini", Some("openai/gpt-4o-mini")),
            ("openai/gpt-4o-mini:free", Some("openai/gpt-4o-mini:free")),
            ("openai/gpt-5", None),
            (
                "direct/anthropic/claude-sonnet-4-5",
                Some("anthropic/claude-sonnet-4.5"),
            ),
            (
                "direct/anthropic/claude-sonnet-4-5-20250929",
                Some("anthropic/claude-sonnet-4.5"),
            ),
            ("direct/openai/gpt-4o-mini", Some("openai/gpt-4o-mini")),
            (
                "direct/mistral/mistral-large",
                Some("mistralai/mistral-large"),
            ),
            ("direct/xai/grok-4", Some("x-ai/grok-4")),
            (
                "direct/google/gemini-2.5-flash",
                Some("google/gemini-2.5-flash"),
            ),
            // Hosts of others' models: the last segment, if one model has it.
            (
                "direct/groq/llama-3.3-70b-instruct",
                Some("meta-llama/llama-3.3-70b-instruct"),
            ),
            (
                "direct/togetherai/meta-llama/Llama-3.3-70B-Instruct",
                Some("meta-llama/llama-3.3-70b-instruct"),
            ),
            ("direct/fireworks/accounts/x/models/shared", None),
            // The name as it is wins over one that only looks like it.
            ("direct/cohere/a-b", Some("cohere/a-b")),
            ("direct/cohere/a.b", Some("cohere/a.b")),
            // Never a variant.
            ("direct/openai/only-free", None),
            // The model of another vendor is not found.
            ("direct/openai/grok-4", None),
            ("direct/nobody/x", None),
        ] {
            assert_eq!(catalog_id_of(IDS, route), id, "{route}");
        }
    }
}
