//! Finding the provider and the key for a call, and the way through its fallbacks.

use std::{
    collections::HashMap,
    fmt,
    sync::Arc,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use kit_egress::Egress;
use ports::llm_chat::{
    CallMeta, ChatError, ChatRequest, ChatResponse, ContactData, LlmChatPort, ModelSelector,
};
use tokio::sync::Semaphore;

use super::{
    check::{Size, check, withhold},
    http::{Call, json},
    keys::{KeyContext, KeyError, KeyResolver},
    provider,
    wire::{Ask, Shape},
};
use crate::{
    core::{ModelRoute, ProviderId, served_model_of},
    text::{DEFAULT_MAX_CONCURRENT, DEFAULT_TIMEOUT_SECS, MAX_ANSWER_BYTES},
};

/// [`LlmChatPort`] over all providers of [`ProviderId`].
///
/// The route of a request says where it goes, and the [`KeyResolver`] finds the key for the provider and the tenant.
/// Fallbacks at the gateway travel within the request to it, and the gateway goes through them.
///
/// Whether a single model can read a picture or call a tool is not checked here; ask
/// [`OpenRouterCatalog`](super::OpenRouterCatalog) before. What the provider cannot take is refused with
/// [`ChatError::Unsupported`] before anything is sent.
///
/// The limit of calls in flight belongs to the instance, so share one per process.
pub struct LlmRouter {
    pub(super) egress: Arc<Egress>,
    keys: Arc<dyn KeyResolver>,
    permits: Semaphore,
    base_urls: HashMap<ProviderId, String>,
    timeout: Duration,
    client_fallbacks: bool,
    contact_data: bool,
}

impl fmt::Debug for LlmRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlmRouter")
            .field("timeout", &self.timeout)
            .field("free", &self.permits.available_permits())
            .field("client_fallbacks", &self.client_fallbacks)
            .field("contact_data", &self.contact_data)
            .finish_non_exhaustive()
    }
}

/// Settings of an [`LlmRouter`].
#[must_use]
pub struct LlmRouterBuilder {
    router: LlmRouter,
}

impl fmt::Debug for LlmRouterBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.router.fmt(f)
    }
}

impl LlmRouterBuilder {
    /// The limit of one request, finding the key and the answer included, unless the call has its own. The default is
    /// 60 seconds.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.router.timeout = timeout;
        self
    }

    /// How many calls may be in flight; one more is [`ChatError::Busy`]. The default is 4.
    ///
    /// # Panics
    ///
    /// When it exceeds [`Semaphore::MAX_PERMITS`].
    pub fn max_concurrent(mut self, calls: usize) -> Self {
        self.router.permits = Semaphore::new(calls);
        self
    }

    /// Whether the router itself asks the next model when a provider does not answer, answers 429 or fails with 5xx.
    /// Off by default: it can double the time and the cost of a call. Without it only fallbacks at the gateway of a
    /// model at the gateway are used.
    pub fn client_fallbacks(mut self, on: bool) -> Self {
        self.router.client_fallbacks = on;
        self
    }

    /// Whether requests may ask for [`ContactData::Allowed`]. Off by default, and such a request is then refused.
    pub fn allow_contact_data(mut self, on: bool) -> Self {
        self.router.contact_data = on;
        self
    }

    /// Another address for a provider, like one for a region or a proxy: what stands before `/chat/completions` and
    /// its like. The keys of the provider are sent there, so it comes from the deployment and never from a tenant.
    pub fn base_url(mut self, provider: ProviderId, url: impl Into<String>) -> Self {
        let url = url.into().trim_end_matches('/').to_owned();
        self.router.base_urls.insert(provider, url);
        self
    }

    /// The router.
    #[must_use]
    pub fn build(self) -> LlmRouter {
        self.router
    }
}

/// One request to one provider, with the routes that it stands for.
struct Attempt {
    provider: ProviderId,
    /// The models by the names of the provider.
    models: Vec<String>,
    /// The same as routes.
    routes: Vec<String>,
}

/// How an attempt ended without an answer.
struct Failed {
    error: ChatError,
    /// The next one may do better.
    passing: bool,
}

impl From<ChatError> for Failed {
    fn from(error: ChatError) -> Self {
        let passing = match &error {
            ChatError::Provider(status) => *status == 429 || *status >= 500,
            _ => false,
        };
        Failed { error, passing }
    }
}

impl LlmRouter {
    /// Starts with the defaults.
    pub fn builder(egress: Arc<Egress>, keys: Arc<dyn KeyResolver>) -> LlmRouterBuilder {
        LlmRouterBuilder {
            router: LlmRouter {
                egress,
                keys,
                permits: Semaphore::new(DEFAULT_MAX_CONCURRENT),
                base_urls: HashMap::new(),
                timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
                client_fallbacks: false,
                contact_data: false,
            },
        }
    }

    pub(super) fn base_url(&self, provider: ProviderId) -> &str {
        self.base_urls
            .get(&provider)
            .map_or(provider::base_url(provider), String::as_str)
    }

    /// The requests to make, in order. Models at the gateway that follow each other share one.
    fn attempts(&self, model: &ModelSelector) -> Result<Vec<Attempt>, ChatError> {
        let ids = std::iter::once(&model.route).chain(&model.fallbacks);
        let mut attempts: Vec<Attempt> = Vec::new();
        for id in ids {
            let route = ModelRoute::parse(id).ok_or(ChatError::InvalidRequest("model route"))?;
            if attempts.iter().any(|a| a.routes.contains(id)) {
                continue;
            }
            let provider = route.provider();
            let at_gateway = provider == ProviderId::OpenRouter;
            match attempts.last_mut() {
                Some(last) if at_gateway && last.provider == provider => {
                    last.models.push(route.model().to_owned());
                    last.routes.push(id.clone());
                }
                // Left to the gateway alone, only its own models can stand in.
                Some(_) if !self.client_fallbacks => {}
                _ => attempts.push(Attempt {
                    provider,
                    models: vec![route.model().to_owned()],
                    routes: vec![id.clone()],
                }),
            }
        }
        Ok(attempts)
    }

    async fn attempt(
        &self,
        attempt: &Attempt,
        request: &ChatRequest,
        size: Size,
    ) -> Result<ChatResponse, Failed> {
        let provider = attempt.provider;
        let (model, instead) = attempt
            .models
            .split_first()
            .ok_or(ChatError::InvalidRequest("model route"))?;
        let ask = Ask {
            request,
            model,
            instead,
            shape: Shape::of(request, provider::structure(provider))?,
        };
        let (path, body) = provider::build(provider, &ask)?;
        let bytes = serde_json::to_vec(&body).map_err(|_| ChatError::InvalidRequest("encode"))?;
        // A call can last minutes, and the files are in here once more.
        drop(body);
        let limit = request.options.timeout.unwrap_or(self.timeout);
        let asked = Instant::now();
        let key = tokio::time::timeout(limit, self.key(provider, &request.meta));
        let key = key.await.map_err(|_| ChatError::KeysUnavailable)??;
        let headers = provider::auth(provider, &key)
            .ok_or_else(|| ChatError::KeyMissing(provider.as_str().to_owned()))?;
        drop(key);

        let started = Instant::now();
        let url = format!("{}{path}", self.base_url(provider));
        let call = Call {
            url: &url,
            headers,
            body: Some(bytes),
            timeout: limit.saturating_sub(asked.elapsed()),
            max: MAX_ANSWER_BYTES,
        };
        let route = attempt.routes.first().map_or("", String::as_str);
        let CallMeta {
            scope,
            task,
            trace_id,
        } = &request.meta;
        let scope = scope.map(tracing::field::display);
        let answer = match json(&self.egress, call).await {
            Ok(answer) => provider::parse(provider, &ask, answer).map_err(Failed::from),
            Err(failure) => Err(Failed {
                error: failure.into(),
                passing: failure.is_passing(),
            }),
        };
        let latency_ms = started.elapsed().as_millis() as u64;
        let mut answer = answer.inspect_err(|failed| {
            tracing::warn!(
                provider = provider.as_str(), route, task, scope, trace_id, latency_ms,
                error = %failed.error, "llm call failed"
            );
        })?;
        let structured = answer.structured(ask.shape);
        tracing::info!(
            provider = provider.as_str(),
            route,
            task,
            scope,
            trace_id,
            latency_ms,
            text_bytes = size.text,
            media_bytes = size.media,
            input_tokens = answer.usage.input_tokens,
            output_tokens = answer.usage.output_tokens,
            "llm call"
        );
        // The gateway may answer with a name that is none of those asked for.
        let served = served_model_of(answer.served_model.as_deref(), &attempt.routes);
        let route = attempt.routes.iter().find(|r| *r == served);
        let route = route.or(attempt.routes.first()).cloned();
        let mut response = ChatResponse::new(route.unwrap_or_default(), answer.parts, answer.stop);
        response.structured = structured;
        response.usage = answer.usage;
        response.served_model = answer.served_model;
        Ok(response)
    }

    async fn key(
        &self,
        provider: ProviderId,
        meta: &CallMeta,
    ) -> Result<kit_egress::Secret, ChatError> {
        let context = KeyContext::new(meta.scope, provider, &meta.task);
        self.keys.resolve(&context).await.map_err(|e| match e {
            KeyError::Missing => ChatError::KeyMissing(provider.as_str().to_owned()),
            KeyError::Unavailable => ChatError::KeysUnavailable,
        })
    }
}

#[async_trait]
impl LlmChatPort for LlmRouter {
    fn is_configured(&self) -> bool {
        self.keys.is_configured()
    }

    async fn chat(&self, mut request: ChatRequest) -> Result<ChatResponse, ChatError> {
        if !self.is_configured() {
            return Err(ChatError::NotConfigured);
        }
        let attempts = self.attempts(&request.model)?;
        let withheld = request.options.contact_data == ContactData::Withheld;
        if !withheld && !self.contact_data {
            return Err(ChatError::InvalidRequest("contact data not permitted"));
        }
        let size = check(&request)?;
        let Ok(_permit) = self.permits.try_acquire() else {
            tracing::warn!("llm concurrency cap reached");
            return Err(ChatError::Busy);
        };
        if withheld {
            withhold(&mut request);
        }
        let mut failed = None;
        for attempt in &attempts {
            match self.attempt(attempt, &request, size).await {
                Ok(response) => return Ok(response),
                // A fallback that cannot be asked at all says less than the failure before it.
                Err(Failed {
                    error:
                        ChatError::KeyMissing(_)
                        | ChatError::KeysUnavailable
                        | ChatError::Unsupported(_),
                    ..
                }) if failed.is_some() => {}
                Err(Failed { error, passing }) => {
                    if !passing {
                        return Err(error);
                    }
                    failed = Some(error);
                }
            }
        }
        Err(failed.unwrap_or(ChatError::BadResponse))
    }
}
