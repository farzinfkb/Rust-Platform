//! Which provider a model is asked from.

use std::fmt;

/// Longest route that [`ModelRoute::parse`] takes.
pub const MAX_ROUTE_CHARS: usize = 200;

/// Start of the route of a model asked from its provider and not from the gateway.
const DIRECT: &str = "direct/";

/// A provider with an adapter. OpenRouter is the gateway in front of all others.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum ProviderId {
    /// OpenRouter.
    OpenRouter,
    /// Anthropic.
    Anthropic,
    /// OpenAI.
    OpenAi,
    /// Google's Gemini API.
    Google,
    /// Mistral.
    Mistral,
    /// xAI.
    Xai,
    /// DeepSeek.
    DeepSeek,
    /// Groq.
    Groq,
    /// Together AI.
    TogetherAi,
    /// Fireworks AI.
    Fireworks,
    /// Cohere.
    Cohere,
}

impl ProviderId {
    /// All of them.
    pub const ALL: &'static [ProviderId] = &[
        ProviderId::OpenRouter,
        ProviderId::Anthropic,
        ProviderId::OpenAi,
        ProviderId::Google,
        ProviderId::Mistral,
        ProviderId::Xai,
        ProviderId::DeepSeek,
        ProviderId::Groq,
        ProviderId::TogetherAi,
        ProviderId::Fireworks,
        ProviderId::Cohere,
    ];

    /// The name used in routes, logs and stored keys.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ProviderId::OpenRouter => "openrouter",
            ProviderId::Anthropic => "anthropic",
            ProviderId::OpenAi => "openai",
            ProviderId::Google => "google",
            ProviderId::Mistral => "mistral",
            ProviderId::Xai => "xai",
            ProviderId::DeepSeek => "deepseek",
            ProviderId::Groq => "groq",
            ProviderId::TogetherAi => "togetherai",
            ProviderId::Fireworks => "fireworks",
            ProviderId::Cohere => "cohere",
        }
    }

    /// Reads [`as_str`](Self::as_str) back.
    #[must_use]
    pub fn parse(name: &str) -> Option<ProviderId> {
        Self::ALL.iter().copied().find(|p| p.as_str() == name)
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where a model is asked and by which name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ModelRoute {
    /// At the gateway, by the gateway's own id (`vendor/model`, `vendor/model:variant`).
    Gateway {
        /// The gateway's id.
        model: String,
    },
    /// At the provider itself, by the provider's own id.
    Direct {
        /// Which provider; never OpenRouter.
        provider: ProviderId,
        /// The provider's id.
        model: String,
    },
}

impl ModelRoute {
    /// Reads `direct/<provider>/<model>`; everything else is an id of the gateway, which names the vendor too. `None`
    /// for an unknown provider, an empty name, one longer than [`MAX_ROUTE_CHARS`] and one with characters that no
    /// model has. A name can become part of an address, so it has no `..` and nothing that would need escaping.
    #[must_use]
    pub fn parse(route: &str) -> Option<ModelRoute> {
        if route.len() > MAX_ROUTE_CHARS {
            return None;
        }
        let Some(rest) = route.strip_prefix(DIRECT) else {
            // The name of a model alone was meant for some other provider.
            let named = route.contains('/') && is_model(route);
            return named.then(|| ModelRoute::Gateway {
                model: route.to_owned(),
            });
        };
        let (provider, model) = rest.split_once('/')?;
        let provider = ProviderId::parse(provider).filter(|p| *p != ProviderId::OpenRouter)?;
        is_model(model).then(|| ModelRoute::Direct {
            provider,
            model: model.to_owned(),
        })
    }

    /// The text that [`parse`](Self::parse) reads back.
    #[must_use]
    pub fn to_id(&self) -> String {
        match self {
            ModelRoute::Gateway { model } => model.clone(),
            ModelRoute::Direct { provider, model } => format!("{DIRECT}{provider}/{model}"),
        }
    }

    /// Whose key is needed.
    #[must_use]
    pub fn provider(&self) -> ProviderId {
        match self {
            ModelRoute::Gateway { .. } => ProviderId::OpenRouter,
            ModelRoute::Direct { provider, .. } => *provider,
        }
    }

    /// The name that this provider knows.
    #[must_use]
    pub fn model(&self) -> &str {
        match self {
            ModelRoute::Gateway { model } | ModelRoute::Direct { model, .. } => model,
        }
    }
}

/// One request to one provider.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Asked {
    /// Who is asked.
    pub provider: ProviderId,
    /// The routes that the request stands for. Only one to the gateway has more than one.
    pub routes: Vec<String>,
}

/// The requests that a model and its fallbacks need, in their order. Models at the gateway that follow each other share
/// one, and the gateway goes through them. `None` when one of them is no route.
///
/// Without `across_providers` there is only the first request, and later models at the gateway join it when it goes there.
#[must_use]
pub fn requests_for(models: &[String], across_providers: bool) -> Option<Vec<Asked>> {
    let mut requests: Vec<Asked> = Vec::new();
    for id in models {
        let provider = ModelRoute::parse(id)?.provider();
        if requests.iter().any(|request| request.routes.contains(id)) {
            continue;
        }
        let at_gateway = provider == ProviderId::OpenRouter;
        match requests.last_mut() {
            Some(last) if at_gateway && last.provider == provider => last.routes.push(id.clone()),
            Some(_) if !across_providers => {}
            _ => requests.push(Asked {
                provider,
                routes: vec![id.clone()],
            }),
        }
    }
    Some(requests)
}

fn is_model(model: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_.:/@+~".contains(c);
    model.chars().all(plain)
        && model
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_route_is_read_and_written_back() {
        for (id, provider, model) in [
            (
                "openai/gpt-4o-mini",
                ProviderId::OpenRouter,
                "openai/gpt-4o-mini",
            ),
            (
                "meta-llama/llama-3.3-70b-instruct:free",
                ProviderId::OpenRouter,
                "meta-llama/llama-3.3-70b-instruct:free",
            ),
            (
                "~openai/gpt-latest",
                ProviderId::OpenRouter,
                "~openai/gpt-latest",
            ),
            (
                "direct/openai/gpt-4o-mini",
                ProviderId::OpenAi,
                "gpt-4o-mini",
            ),
            (
                "direct/fireworks/accounts/fireworks/models/qwen3",
                ProviderId::Fireworks,
                "accounts/fireworks/models/qwen3",
            ),
        ] {
            let route = ModelRoute::parse(id).unwrap();
            assert_eq!((route.provider(), route.model()), (provider, model));
            assert_eq!(route.to_id(), id);
        }
    }

    #[test]
    fn what_is_no_route_is_refused() {
        let long = format!("a/{}", "b".repeat(MAX_ROUTE_CHARS - 1));
        for id in [
            "",
            "gpt-4o-mini",
            "direct/",
            "direct/openai",
            "direct/openai/",
            "direct/nobody/model",
            "direct/OpenAI/model",
            "direct/openrouter/openai/gpt-4o-mini",
            "direct/google/../files",
            "direct/google/a/./b",
            "a//b",
            "/a",
            "a/",
            "a b",
            "a?key=1",
            "a#b",
            "a%2e",
            "a\nb",
            "مدل",
            long.as_str(),
        ] {
            assert_eq!(ModelRoute::parse(id), None, "{id}");
        }
        assert!(ModelRoute::parse(&long[..MAX_ROUTE_CHARS]).is_some());
    }

    #[test]
    fn models_at_the_gateway_share_a_request() {
        let split = |models: &[&str], across| {
            let models: Vec<String> = models.iter().map(|&model| model.to_owned()).collect();
            let requests = requests_for(&models, across)?;
            Some(
                requests
                    .into_iter()
                    .map(|request| request.routes.join(" "))
                    .collect::<Vec<_>>(),
            )
        };
        let mixed = [
            "a/1",
            "b/2",
            "a/1",
            "direct/openai/x",
            "direct/openai/y",
            "c/3",
        ];
        assert_eq!(
            split(&mixed, true).unwrap(),
            ["a/1 b/2", "direct/openai/x", "direct/openai/y", "c/3"]
        );
        assert_eq!(split(&mixed, false).unwrap(), ["a/1 b/2 c/3"]);
        assert_eq!(
            split(&["direct/openai/x", "a/1"], false).unwrap(),
            ["direct/openai/x"]
        );
        assert_eq!(split(&["a/1", "nothing"], false), None);
    }

    #[test]
    fn every_provider_has_its_own_name() {
        for &p in ProviderId::ALL {
            assert_eq!(ProviderId::parse(p.as_str()), Some(p));
            assert_eq!(p.to_string(), p.as_str());
        }
    }
}
