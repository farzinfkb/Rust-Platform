//! Asking a provider about a key and about its models.

use std::{cmp::Ordering, collections::HashSet, fmt, time::Duration};

use kit_egress::Secret;
use serde_json::Value;

use super::{
    LlmRouter,
    decimal::scaled_up_json,
    http::{Call, Failure, json},
    provider,
    wire::{take_list, take_text},
};
use crate::core::{ModelRoute, ProviderId};

/// Most models that [`LlmRouter::list_models`] returns.
pub const MAX_LISTED_MODELS: usize = 500;

/// The limit of one question, for a person waits for it.
const TIMEOUT: Duration = Duration::from_secs(10);
/// Largest list read into memory.
const MAX_LIST_BYTES: usize = 8 << 20;

/// What a provider says about a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyCheck {
    /// It works.
    Ok {
        /// What it may spend, in millionths of a US dollar. Only the gateway says.
        limit_micro_usd: Option<u64>,
        /// What it has spent.
        usage_micro_usd: Option<u64>,
    },
    /// The provider does not know it.
    Invalid,
    /// The provider answered 403. The key may be limited to other things than this question, so calls can work all the
    /// same; or the provider does not serve it at all.
    NotPermitted,
    /// The provider did not answer, or not in a way that says anything about the key.
    Unreachable,
}

/// A model that a provider offers for a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedModel {
    /// Its route.
    pub route: String,
    /// Its name for people.
    pub name: String,
}

/// Why there is no list of models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ListError {
    /// The provider does not know the key.
    InvalidKey,
    /// The key may not read the list. Calls can work all the same.
    NotPermitted,
    /// The provider did not answer or not with a list.
    Unreachable,
}

impl fmt::Display for ListError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ListError::InvalidKey => "the provider does not know the key",
            ListError::NotPermitted => "the key may not read the models of the provider",
            ListError::Unreachable => "the provider did not answer with its models",
        })
    }
}

impl std::error::Error for ListError {}

/// How a provider lists its models.
struct Listing {
    path: &'static str,
    /// The field with the list; the answer itself may be the list as well.
    list: &'static str,
    id: &'static str,
    name: &'static str,
}

fn listing(provider: ProviderId) -> Listing {
    let (path, list, id, name) = match provider {
        ProviderId::OpenRouter => ("/models", "data", "id", "name"),
        ProviderId::Anthropic => ("/models?limit=1000", "data", "id", "display_name"),
        ProviderId::Google => ("/models?pageSize=1000", "models", "name", "displayName"),
        ProviderId::Cohere => (
            "/v1/models?endpoint=chat&page_size=1000",
            "models",
            "name",
            "name",
        ),
        ProviderId::Mistral => ("/models", "data", "id", "name"),
        ProviderId::TogetherAi => ("/models", "data", "id", "display_name"),
        _ => ("/models", "data", "id", "id"),
    };
    Listing {
        path,
        list,
        id,
        name,
    }
}

impl LlmRouter {
    /// Asks a provider about a key. The key is sent to that provider only and never logged. Costs nothing.
    pub async fn check_key(&self, provider: ProviderId, key: &Secret) -> KeyCheck {
        let (path, body) = match provider {
            ProviderId::OpenRouter => ("/key", None),
            ProviderId::Cohere => ("/v1/check-api-key", Some(b"{}".to_vec())),
            _ => (listing(provider).path, None),
        };
        let mut answer = match self.ask(provider, key, path, body).await {
            Ok(answer) => answer,
            Err(e) if says_invalid(provider, e) => return KeyCheck::Invalid,
            Err(Failure::Status(403)) => return KeyCheck::NotPermitted,
            // A list that is too long or no JSON came with a good status all the same.
            Err(Failure::Unreadable) if provider != ProviderId::OpenRouter => Value::Null,
            Err(_) => return KeyCheck::Unreachable,
        };
        let mut check = (None, None);
        match provider {
            ProviderId::Cohere if answer.get("valid") == Some(&Value::Bool(false)) => {
                return KeyCheck::Invalid;
            }
            ProviderId::OpenRouter => {
                let Some(data) = answer.get_mut("data").filter(|d| d.is_object()) else {
                    return KeyCheck::Unreachable;
                };
                let money = |field| data.get(field).and_then(|v| scaled_up_json(v, 6));
                check = (money("limit"), money("usage"));
            }
            _ => {}
        }
        KeyCheck::Ok {
            limit_micro_usd: check.0,
            usage_micro_usd: check.1,
        }
    }

    /// The models that a provider offers for a key, by name, at most [`MAX_LISTED_MODELS`]. Those that no route can
    /// name are left out. A list can hold models that do not chat, where the provider does not tell them apart.
    ///
    /// # Errors
    ///
    /// [`ListError`].
    pub async fn list_models(
        &self,
        provider: ProviderId,
        key: &Secret,
    ) -> Result<Vec<ListedModel>, ListError> {
        let how = listing(provider);
        let answer = self.ask(provider, key, how.path, None).await;
        let mut answer = answer.map_err(|e| match e {
            _ if says_invalid(provider, e) => ListError::InvalidKey,
            Failure::Status(403) => ListError::NotPermitted,
            _ => ListError::Unreachable,
        })?;
        let rows = match answer {
            Value::Array(rows) => rows,
            _ if answer.get(how.list).is_some_and(Value::is_array) => {
                take_list(&mut answer, how.list)
            }
            _ => return Err(ListError::Unreachable),
        };
        let mut seen = HashSet::new();
        let mut models: Vec<_> = rows
            .into_iter()
            .filter(|row| chats(provider, row))
            .filter_map(|row| listed(provider, &how, row))
            .filter(|model| seen.insert(model.route.clone()))
            .collect();
        models.sort_unstable_by(by_name);
        models.truncate(MAX_LISTED_MODELS);
        Ok(models)
    }

    async fn ask(
        &self,
        provider: ProviderId,
        key: &Secret,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<Value, Failure> {
        // A key that fits in no header is none.
        let headers = provider::auth(provider, key).ok_or(Failure::Status(401))?;
        let url = format!("{}{path}", self.base_url(provider));
        let call = Call {
            url: &url,
            headers,
            body,
            timeout: TIMEOUT,
            max: MAX_LIST_BYTES,
        };
        let answer = json(&self.egress, call).await;
        if let Err(failure) = &answer {
            tracing::warn!(provider = provider.as_str(), path, failure = ?failure, "llm provider question failed");
        }
        answer
    }
}

/// Google and xAI answer 400 to a key they do not know, and nothing else in these questions could be wrong.
fn says_invalid(provider: ProviderId, failure: Failure) -> bool {
    failure == Failure::Status(401)
        || (matches!(provider, ProviderId::Google | ProviderId::Xai)
            && failure == Failure::Status(400))
}

fn chats(provider: ProviderId, row: &Value) -> bool {
    match provider {
        ProviderId::Google => row
            .get("supportedGenerationMethods")
            .and_then(Value::as_array)
            .is_some_and(|methods| methods.iter().any(|m| m == "generateContent")),
        ProviderId::TogetherAi => row.get("type").is_none_or(|t| t == "chat"),
        _ => true,
    }
}

fn listed(provider: ProviderId, how: &Listing, mut row: Value) -> Option<ListedModel> {
    let name = row.get(how.name).and_then(Value::as_str);
    let name = name.map(str::trim).filter(|n| !n.is_empty());
    let name = name.map(str::to_owned);
    let id = take_text(&mut row, how.id)?;
    let model = match provider {
        ProviderId::Google => id.strip_prefix("models/").unwrap_or(&id),
        _ => &id,
    };
    let route = match provider {
        ProviderId::OpenRouter => model.to_owned(),
        _ => format!("direct/{provider}/{model}"),
    };
    ModelRoute::parse(&route)?;
    let name = name
        .filter(|n| *n != id)
        .unwrap_or_else(|| model.to_owned());
    Some(ListedModel { route, name })
}

fn by_name(a: &ListedModel, b: &ListedModel) -> Ordering {
    let key = |m: &ListedModel| m.name.to_lowercase();
    key(a).cmp(&key(b)).then_with(|| a.route.cmp(&b.route))
}
