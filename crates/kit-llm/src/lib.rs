//! LLM provider client behind [`ports::llm::LlmPort`].
//!
//! Two provider kinds, chosen by `LLM_PROVIDER`:
//!
//! * `anthropic`: `POST {base}/v1/messages` (`x-api-key`, `anthropic-version`). Structured output
//!   goes in `output_config.format`. The temperature is not sent: current models refuse it. Thinking counts
//!   towards the token limit; `LLM_EFFORT` says how much of it to do.
//! * `openai_compatible`: `POST {base}/chat/completions` (`Authorization: Bearer`), the shape
//!   most hosted and self-hosted gateways speak. Structured output goes in `response_format`, the token
//!   limit in `max_tokens`, or in `max_completion_tokens` with `LLM_TOKEN_FIELD` (OpenAI's own newer models).
//!
//! Structured output is strict. Give [`LlmRequest::response_format`] a schema in which **every**
//! object, nested ones included, has `additionalProperties: false` and lists all of its properties
//! in `required` (an optional value is a required one that may be `null`). `openai_compatible` needs
//! both, `anthropic` at least the first. The schema is not checked here: the provider refuses a bad
//! one, usually with [`LlmError::Provider`] of status 400.
//!
//! Every call goes through [`kit_egress::Egress`], so the destination host follows the egress
//! rules (a relay for filtered hosts, `APP_EGRESS_FILE`). Safety properties:
//!
//! * the key lives in a [`kit_egress::Secret`] and only reaches the `Authorization`/`x-api-key`
//!   header; `Debug` of the config and of every error prints no key;
//! * a hard per-request timeout and a per-process cap on in-flight calls (a full cap answers
//!   [`LlmError::Busy`] at once instead of queueing);
//! * logs carry the provider kind, status, latency, token counts and prompt size, never a prompt,
//!   an answer or a provider error body;
//! * no retry: a completion is not idempotent, the caller decides.

#![cfg_attr(
    test,
    allow(clippy::unwrap_used, reason = "a failed test should panic")
)]

use std::{sync::Arc, time::Duration, time::Instant};

use async_trait::async_trait;
use kit_egress::{BodyError, Egress, EgressError, ErrorKind, ResponseExt, Secret, header};
use ports::llm::{
    LlmError, LlmPort, LlmRequest, LlmResponse, LlmRole, LlmStopReason, LlmUsage, NotConfigured,
};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

/// Model used for the `anthropic` provider when `LLM_MODEL` is unset.
pub const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-5-6";
/// API root used for the `anthropic` provider when `LLM_BASE_URL` is unset.
pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Per-request timeout, in seconds, when `LLM_TIMEOUT_SECS` is unset.
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;
/// Cap on calls in flight when `LLM_MAX_CONCURRENT` is unset.
pub const DEFAULT_MAX_CONCURRENT: usize = 4;
/// Largest provider answer read into memory.
const MAX_ANSWER_BYTES: usize = 1 << 20;
/// Largest prompt accepted, in characters (a guard against a runaway caller).
pub const MAX_PROMPT_CHARS: usize = 200_000;

/// The values of `LLM_EFFORT`. Not every model takes the last two.
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The wire protocol spoken to the model provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    /// The Anthropic Messages API.
    Anthropic,
    /// A chat completions API in the OpenAI format, hosted or self-hosted.
    OpenAiCompatible,
}

/// The field that carries the answer's token limit to an `openai_compatible` server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TokenField {
    /// `max_tokens`: what most gateways and self-hosted servers read.
    #[default]
    MaxTokens,
    /// `max_completion_tokens`: OpenAI's own newer models refuse the other one.
    MaxCompletionTokens,
}

impl TokenField {
    /// The name of the field, which is also the value of `LLM_TOKEN_FIELD`.
    pub fn as_str(self) -> &'static str {
        match self {
            TokenField::MaxTokens => "max_tokens",
            TokenField::MaxCompletionTokens => "max_completion_tokens",
        }
    }
}

impl Provider {
    /// Reads `anthropic` or `openai_compatible`, ignoring case and surrounding whitespace; `None`
    /// for anything else.
    pub fn parse(s: &str) -> Option<Provider> {
        match s.trim().to_ascii_lowercase().as_str() {
            "anthropic" => Some(Provider::Anthropic),
            "openai_compatible" => Some(Provider::OpenAiCompatible),
            _ => None,
        }
    }
}

/// Settings of one provider connection. [`from_lookup`](Self::from_lookup) validates them; a value
/// built by hand is used as it is. `Debug` shows only the host of the base URL and never the key.
#[derive(Clone)]
pub struct LlmConfig {
    /// Which protocol to speak.
    pub provider: Provider,
    /// API root the endpoint path is appended to: no trailing slash, query or fragment.
    pub base_url: String,
    /// Credential sent with every request. With an `http` base URL it travels unencrypted.
    pub api_key: Secret,
    /// Model name, sent as is.
    pub model: String,
    /// How much work the model puts into an answer, thinking included: one of [`EFFORTS`]; `None`
    /// leaves the model's default. `anthropic` only.
    pub effort: Option<String>,
    /// Where the token limit goes. `openai_compatible` only.
    pub token_field: TokenField,
    /// Limit for one request, including reading the answer.
    pub timeout: Duration,
    /// Calls allowed in flight at once; further ones fail with [`LlmError::Busy`].
    pub max_concurrent: usize,
}

impl std::fmt::Debug for LlmConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmConfig")
            .field("provider", &self.provider)
            .field("base_url_host", &host_of(&self.base_url))
            .field("model", &self.model)
            .field("effort", &self.effort)
            .field("token_field", &self.token_field)
            .field("timeout", &self.timeout)
            .field("max_concurrent", &self.max_concurrent)
            .finish_non_exhaustive()
    }
}

fn host_of(url: &str) -> String {
    kit_egress::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default()
}

impl LlmConfig {
    /// Reads `LLM_PROVIDER`, `LLM_BASE_URL`, `LLM_API_KEY`, `LLM_MODEL` and the optional
    /// `LLM_EFFORT` / `LLM_TOKEN_FIELD` / `LLM_TIMEOUT_SECS` / `LLM_MAX_CONCURRENT` through `get`.
    ///
    /// `Ok(None)` when `LLM_PROVIDER` is unset or blank (the feature is off). A provider with a
    /// missing or invalid companion setting is an error naming the variable (never its value).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Option<LlmConfig>, String> {
        let var = |k: &str| {
            get(k)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let Some(kind) = var("LLM_PROVIDER") else {
            return Ok(None);
        };
        let provider = Provider::parse(&kind)
            .ok_or("LLM_PROVIDER must be `anthropic` or `openai_compatible`".to_owned())?;
        let api_key = var("LLM_API_KEY").ok_or("LLM_API_KEY is required with LLM_PROVIDER")?;
        if header::HeaderValue::from_str(&api_key).is_err() {
            return Err("LLM_API_KEY has a character that no HTTP header can carry".into());
        }
        let base_url = match (var("LLM_BASE_URL"), provider) {
            (Some(u), _) => u,
            (None, Provider::Anthropic) => DEFAULT_ANTHROPIC_BASE_URL.to_owned(),
            (None, Provider::OpenAiCompatible) => {
                return Err("LLM_BASE_URL is required for openai_compatible".into());
            }
        };
        let base_url = base_url.trim_end_matches('/').to_owned();
        let url = kit_egress::Url::parse(&base_url).map_err(|_| "LLM_BASE_URL is not a url")?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err("LLM_BASE_URL must be an http(s) url with a host".into());
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err("LLM_BASE_URL must not carry credentials".into());
        }
        // The endpoint path is appended: after a `?` or `#` it would not be part of the path.
        if url.query().is_some() || url.fragment().is_some() {
            return Err("LLM_BASE_URL must not have a query or a fragment".into());
        }
        let model = match (var("LLM_MODEL"), provider) {
            (Some(m), _) => m,
            (None, Provider::Anthropic) => DEFAULT_ANTHROPIC_MODEL.to_owned(),
            (None, Provider::OpenAiCompatible) => {
                return Err("LLM_MODEL is required for openai_compatible".into());
            }
        };
        let effort = var("LLM_EFFORT").map(|e| e.to_ascii_lowercase());
        if let Some(e) = &effort {
            if provider != Provider::Anthropic {
                return Err("LLM_EFFORT works with LLM_PROVIDER=anthropic only".into());
            }
            if !EFFORTS.contains(&e.as_str()) {
                return Err(format!("LLM_EFFORT must be one of {}", EFFORTS.join(", ")));
            }
        }
        let token_field = match var("LLM_TOKEN_FIELD").map(|f| f.to_ascii_lowercase()) {
            None => TokenField::default(),
            Some(_) if provider != Provider::OpenAiCompatible => {
                return Err(
                    "LLM_TOKEN_FIELD works with LLM_PROVIDER=openai_compatible only".into(),
                );
            }
            Some(f) => [TokenField::MaxTokens, TokenField::MaxCompletionTokens]
                .into_iter()
                .find(|t| t.as_str() == f)
                .ok_or("LLM_TOKEN_FIELD must be max_tokens or max_completion_tokens")?,
        };
        let timeout = match var("LLM_TIMEOUT_SECS") {
            None => DEFAULT_TIMEOUT_SECS,
            Some(v) => v
                .parse::<u64>()
                .ok()
                .filter(|n| (1..=600).contains(n))
                .ok_or("LLM_TIMEOUT_SECS must be 1..=600")?,
        };
        let max_concurrent = match var("LLM_MAX_CONCURRENT") {
            None => DEFAULT_MAX_CONCURRENT,
            Some(v) => v
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=64).contains(n))
                .ok_or("LLM_MAX_CONCURRENT must be 1..=64")?,
        };
        Ok(Some(LlmConfig {
            provider,
            base_url,
            api_key: Secret::new(api_key),
            model,
            effort,
            token_field,
            timeout: Duration::from_secs(timeout),
            max_concurrent,
        }))
    }

    /// From the process environment.
    pub fn from_env() -> Result<Option<LlmConfig>, String> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }
}

/// The configured port, or the not-configured one when `cfg` is `None`.
pub fn build(cfg: Option<LlmConfig>, egress: Arc<Egress>) -> Arc<dyn LlmPort> {
    match cfg {
        Some(cfg) => Arc::new(HttpLlm::new(cfg, egress)),
        None => Arc::new(NotConfigured),
    }
}

/// [`LlmPort`] over HTTP. The concurrency cap belongs to the instance, so share one per process.
pub struct HttpLlm {
    cfg: LlmConfig,
    egress: Arc<Egress>,
    permits: Arc<Semaphore>,
}

impl HttpLlm {
    /// A client for `cfg` that sends through `egress`.
    ///
    /// # Panics
    /// When `cfg.max_concurrent` exceeds [`Semaphore::MAX_PERMITS`].
    pub fn new(cfg: LlmConfig, egress: Arc<Egress>) -> Self {
        let permits = Arc::new(Semaphore::new(cfg.max_concurrent));
        HttpLlm {
            cfg,
            egress,
            permits,
        }
    }

    /// The URL and JSON body for `req` (exposed for tests; contains the prompt, never log it).
    pub fn build_call(&self, req: &LlmRequest) -> (String, Value) {
        self.call(req.clone())
    }

    /// Takes the request so that the prompt moves into the body instead of being copied.
    fn call(&self, req: LlmRequest) -> (String, Value) {
        match self.cfg.provider {
            Provider::Anthropic => (
                format!("{}/v1/messages", self.cfg.base_url),
                anthropic_body(&self.cfg.model, self.cfg.effort.as_deref(), req),
            ),
            Provider::OpenAiCompatible => (
                format!("{}/chat/completions", self.cfg.base_url),
                openai_body(&self.cfg.model, self.cfg.token_field, req),
            ),
        }
    }
}

/// One turn. `json!` copies the values it is given, so the text is put in afterwards.
fn turn(role: &str, content: String) -> Value {
    let mut turn = json!({"role": role});
    turn["content"] = Value::String(content);
    turn
}

fn anthropic_body(model: &str, effort: Option<&str>, req: LlmRequest) -> Value {
    let messages = req.messages.into_iter();
    let mut body = json!({"model": model, "max_tokens": req.max_tokens});
    body["messages"] = messages.map(|m| turn(m.role.as_str(), m.content)).collect();
    if !req.system.is_empty() {
        body["system"] = Value::String(req.system);
    }
    // `req.temperature` is left out on purpose: see the crate docs.
    if let Some(schema) = req.response_format {
        body["output_config"]["format"] = json!({"type": "json_schema", "schema": schema});
    }
    if let Some(effort) = effort {
        body["output_config"]["effort"] = json!(effort);
    }
    body
}

fn openai_body(model: &str, token_field: TokenField, req: LlmRequest) -> Value {
    let mut messages = Vec::with_capacity(req.messages.len() + 1);
    if !req.system.is_empty() {
        messages.push(turn("system", req.system));
    }
    for m in req.messages {
        messages.push(turn(m.role.as_str(), m.content));
    }
    let mut body = json!({"model": model});
    body["messages"] = Value::Array(messages);
    body[token_field.as_str()] = json!(req.max_tokens);
    // The models that want `max_completion_tokens` refuse a temperature.
    if let Some(t) = req.temperature
        && token_field == TokenField::MaxTokens
    {
        body["temperature"] = json!(t);
    }
    if let Some(schema) = req.response_format {
        body["response_format"] = json!({
            "type": "json_schema",
            "json_schema": {"name": "response", "schema": schema, "strict": true}
        });
    }
    body
}

fn u32_at(v: &Value, key: &str) -> u32 {
    v.get(key)
        .and_then(Value::as_u64)
        .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX))
}

/// The text parts of an answer joined; the only one, as a rule, is moved and not copied.
fn joined(parts: Vec<Value>) -> String {
    let mut text = String::new();
    for mut part in parts {
        if part.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        match part.get_mut("text").map(Value::take) {
            Some(Value::String(s)) if text.is_empty() => text = s,
            Some(Value::String(s)) => text.push_str(&s),
            _ => {}
        }
    }
    text
}

fn parse_anthropic(mut v: Value) -> Option<LlmResponse> {
    let Value::Array(parts) = v.get_mut("content")?.take() else {
        return None;
    };
    let text = joined(parts);
    let usage = &v["usage"];
    let stop_reason = match v.get("stop_reason").and_then(Value::as_str) {
        Some("end_turn" | "stop_sequence") => LlmStopReason::EndTurn,
        Some("max_tokens") => LlmStopReason::MaxTokens,
        Some("refusal") => LlmStopReason::Refusal,
        Some(other) => LlmStopReason::Other(short(other)),
        None => return None,
    };
    Some(LlmResponse {
        text,
        usage: LlmUsage {
            input_tokens: u32_at(usage, "input_tokens"),
            output_tokens: u32_at(usage, "output_tokens"),
        },
        stop_reason,
    })
}

fn parse_openai(mut v: Value) -> Option<LlmResponse> {
    let choices = v.get_mut("choices")?.as_array_mut()?;
    let mut choice = choices.first_mut()?.take();
    let message = choice.get_mut("message")?;
    // A refusal comes with `finish_reason: "stop"` and no content: only this field tells it from an
    // empty answer. Its wording is for the user of a chat, not an answer, so it is not returned.
    let refused = message
        .get("refusal")
        .and_then(Value::as_str)
        .is_some_and(|r| !r.is_empty());
    let text = match message.get_mut("content").map(Value::take) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s,
        // Some gateways answer in parts, as requests may be written.
        Some(Value::Array(parts)) => joined(parts),
        Some(_) => return None,
    };
    let usage = &v["usage"];
    // Some compatible servers leave the reason out of a complete answer.
    let stop_reason = match choice.get("finish_reason").and_then(Value::as_str) {
        _ if refused => LlmStopReason::Refusal,
        Some("stop") | None => LlmStopReason::EndTurn,
        Some("length") => LlmStopReason::MaxTokens,
        Some("content_filter") => LlmStopReason::Refusal,
        Some(other) => LlmStopReason::Other(short(other)),
    };
    Some(LlmResponse {
        text,
        usage: LlmUsage {
            input_tokens: u32_at(usage, "prompt_tokens"),
            output_tokens: u32_at(usage, "completion_tokens"),
        },
        stop_reason,
    })
}

/// A provider token kept short and plain so it is safe to log.
fn short(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(40)
        .collect()
}

fn transport(e: &EgressError) -> LlmError {
    if e.kind() == ErrorKind::Timeout {
        LlmError::Timeout
    } else {
        LlmError::Transport
    }
}

#[async_trait]
impl LlmPort for HttpLlm {
    fn is_configured(&self) -> bool {
        true
    }

    async fn complete(&self, request: LlmRequest) -> Result<LlmResponse, LlmError> {
        if request.messages.is_empty() {
            return Err(LlmError::InvalidRequest("no messages"));
        }
        if request.max_tokens == 0 {
            return Err(LlmError::InvalidRequest("max_tokens is zero"));
        }
        if request.messages.first().map(|m| m.role) != Some(LlmRole::User) {
            return Err(LlmError::InvalidRequest(
                "first message must be from the user",
            ));
        }
        if request.messages.last().map(|m| m.role) != Some(LlmRole::User) {
            return Err(LlmError::InvalidRequest(
                "last message must be from the user",
            ));
        }
        let prompt_chars = request.prompt_chars();
        if prompt_chars > MAX_PROMPT_CHARS {
            return Err(LlmError::InvalidRequest("prompt too large"));
        }
        let Ok(_permit) = self.permits.clone().try_acquire_owned() else {
            tracing::warn!("llm concurrency cap reached");
            return Err(LlmError::Busy);
        };

        let (url, body) = self.call(request);
        let bytes = serde_json::to_vec(&body).map_err(|_| LlmError::InvalidRequest("encode"))?;
        // A call can last minutes: only the encoded prompt stays in memory meanwhile.
        drop(body);
        let key = self.cfg.api_key.expose();
        let mut call = self
            .egress
            .post(&url)
            .map_err(|_| LlmError::Transport)?
            .timeout(self.cfg.timeout)
            .header(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("application/json"),
            )
            .body(bytes);
        let secret_header = |v: String| {
            header::HeaderValue::from_str(&v).map_err(|_| LlmError::InvalidRequest("api key"))
        };
        call = match self.cfg.provider {
            Provider::Anthropic => call
                .header(header::HeaderName::from_static("x-api-key"), {
                    let mut v = secret_header(key.to_owned())?;
                    v.set_sensitive(true);
                    v
                })
                .header(
                    header::HeaderName::from_static("anthropic-version"),
                    header::HeaderValue::from_static(ANTHROPIC_VERSION),
                ),
            Provider::OpenAiCompatible => call.header(
                header::AUTHORIZATION,
                secret_header(format!("Bearer {key}"))?,
            ),
        };

        let started = Instant::now();
        let provider = match self.cfg.provider {
            Provider::Anthropic => "anthropic",
            Provider::OpenAiCompatible => "openai_compatible",
        };
        let resp = call.send().await.map_err(|e| {
            tracing::warn!(provider, error = %e, "llm request failed");
            transport(&e)
        })?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let latency_ms = started.elapsed().as_millis() as u64;
            tracing::warn!(provider, status, latency_ms, "llm provider error");
            return Err(LlmError::Provider(status));
        }
        let body = match resp.bytes_capped(MAX_ANSWER_BYTES).await {
            Ok(b) => Some(b),
            Err(BodyError::TooLarge { .. }) => None,
            Err(BodyError::Read(e)) => {
                let timeout = e.is_timeout();
                tracing::warn!(provider, error = %e.without_url(), "llm answer interrupted");
                return Err(if timeout {
                    LlmError::Timeout
                } else {
                    LlmError::Transport
                });
            }
        };
        let latency_ms = started.elapsed().as_millis() as u64;
        let parsed = body
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| match self.cfg.provider {
                Provider::Anthropic => parse_anthropic(v),
                Provider::OpenAiCompatible => parse_openai(v),
            });
        let Some(out) = parsed else {
            tracing::warn!(provider, status, latency_ms, "llm answer unreadable");
            return Err(LlmError::BadResponse);
        };
        tracing::info!(
            provider,
            latency_ms,
            prompt_chars,
            input_tokens = out.usage.input_tokens,
            output_tokens = out.usage.output_tokens,
            "llm completion"
        );
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ports::llm::LlmMessage;

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    #[test]
    fn unset_provider_is_off() {
        assert!(LlmConfig::from_lookup(lookup(&[])).unwrap().is_none());
        assert!(
            LlmConfig::from_lookup(lookup(&[("LLM_PROVIDER", "  ")]))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn anthropic_defaults() {
        let c = LlmConfig::from_lookup(lookup(&[
            ("LLM_PROVIDER", "anthropic"),
            ("LLM_API_KEY", "sk-secret"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(c.model, "claude-sonnet-5-6");
        assert_eq!(c.base_url, "https://api.anthropic.com");
        assert_eq!(c.max_concurrent, 4);
        assert_eq!(c.effort, None);
        assert!(!format!("{c:?}").contains("sk-secret"));
    }

    #[test]
    fn bad_config_is_named_without_values() {
        let e = |p: &[(&str, &str)]| LlmConfig::from_lookup(lookup(p)).unwrap_err();
        assert!(e(&[("LLM_PROVIDER", "nope")]).contains("LLM_PROVIDER"));
        assert!(e(&[("LLM_PROVIDER", "anthropic")]).contains("LLM_API_KEY"));
        let broken = e(&[("LLM_PROVIDER", "anthropic"), ("LLM_API_KEY", "sk-1\nsk-2")]);
        assert!(
            broken.contains("LLM_API_KEY") && !broken.contains("sk-"),
            "{broken}"
        );
        assert!(
            e(&[("LLM_PROVIDER", "openai_compatible"), ("LLM_API_KEY", "k")])
                .contains("LLM_BASE_URL")
        );
        assert!(
            e(&[
                ("LLM_PROVIDER", "openai_compatible"),
                ("LLM_API_KEY", "k"),
                ("LLM_BASE_URL", "https://x.example/v1"),
            ])
            .contains("LLM_MODEL")
        );
        assert!(
            e(&[
                ("LLM_PROVIDER", "anthropic"),
                ("LLM_API_KEY", "k"),
                ("LLM_BASE_URL", "ftp://x"),
            ])
            .contains("LLM_BASE_URL")
        );
        assert!(
            e(&[
                ("LLM_PROVIDER", "anthropic"),
                ("LLM_API_KEY", "k"),
                ("LLM_TIMEOUT_SECS", "0"),
            ])
            .contains("LLM_TIMEOUT_SECS")
        );
        for (provider, effort) in [("anthropic", "huge"), ("openai_compatible", "low")] {
            let e = e(&[
                ("LLM_PROVIDER", provider),
                ("LLM_API_KEY", "k"),
                ("LLM_BASE_URL", "https://x.example/v1"),
                ("LLM_MODEL", "m"),
                ("LLM_EFFORT", effort),
            ]);
            assert!(e.contains("LLM_EFFORT") && !e.contains("huge"), "{e}");
        }
    }

    #[test]
    fn a_base_url_is_a_plain_root() {
        let parse = |url: &str| {
            LlmConfig::from_lookup(lookup(&[
                ("LLM_PROVIDER", "anthropic"),
                ("LLM_API_KEY", "k"),
                ("LLM_BASE_URL", url),
            ]))
        };
        let ok = parse("https://x.example/v1/").unwrap().unwrap();
        assert_eq!(ok.base_url, "https://x.example/v1");
        for bad in [
            "https://x.example/v1#part",
            "https://x.example/#",
            "https://x.example/?a=b",
            "https://user:pw@x.example/",
        ] {
            let e = parse(bad).unwrap_err();
            assert!(e.contains("LLM_BASE_URL"), "{bad}: {e}");
            assert!(!e.contains("x.example"), "{e}");
        }
    }

    #[test]
    fn request_debug_hides_text() {
        let r = LlmRequest::new("secret system", vec![LlmMessage::user("secret user")], 10);
        let d = format!("{r:?}");
        assert!(!d.contains("secret"));
        assert!(d.contains("prompt_chars"));
    }

    #[test]
    fn the_whole_body_of_each_provider() {
        let schema = json!({"type": "object"});
        let mut r = LlmRequest::new(
            "Be brief.",
            vec![
                LlmMessage::user("Hi \"there\"\n"),
                LlmMessage::assistant("Yes?"),
                LlmMessage::user("\u{633}\u{644}\u{627}\u{645}"),
            ],
            300,
        );
        r.temperature = Some(0.5);
        r.response_format = Some(schema.clone());
        let turns = [
            json!({"role": "user", "content": "Hi \"there\"\n"}),
            json!({"role": "assistant", "content": "Yes?"}),
            json!({"role": "user", "content": "\u{633}\u{644}\u{627}\u{645}"}),
        ];
        assert_eq!(
            anthropic_body("m", Some("low"), r.clone()),
            json!({
                "model": "m", "max_tokens": 300, "system": "Be brief.", "messages": turns,
                "output_config": {
                    "effort": "low", "format": {"type": "json_schema", "schema": schema}
                }
            })
        );
        let mut all = vec![json!({"role": "system", "content": "Be brief."})];
        all.extend(turns);
        assert_eq!(
            openai_body("m", TokenField::MaxTokens, r),
            json!({
                "model": "m", "max_tokens": 300, "temperature": 0.5, "messages": all,
                "response_format": {"type": "json_schema", "json_schema": {
                    "name": "response", "schema": schema, "strict": true
                }}
            })
        );
        let bare = LlmRequest::new("", vec![LlmMessage::user("x")], 1);
        assert_eq!(
            anthropic_body("m", None, bare),
            json!({"model": "m", "max_tokens": 1, "messages": [{"role": "user", "content": "x"}]})
        );
    }

    #[test]
    fn the_token_field_is_a_setting_of_openai_compatible_servers() {
        let with = |provider, field| {
            LlmConfig::from_lookup(lookup(&[
                ("LLM_PROVIDER", provider),
                ("LLM_API_KEY", "k"),
                ("LLM_BASE_URL", "https://llm.example.com/v1"),
                ("LLM_MODEL", "m"),
                ("LLM_TOKEN_FIELD", field),
            ]))
        };
        let mut request = LlmRequest::new("", vec![LlmMessage::user("Hi")], 300);
        request.temperature = Some(0.5);
        for (field, sent, absent) in [
            ("", "max_tokens", "max_completion_tokens"),
            ("max_tokens", "max_tokens", "max_completion_tokens"),
            (
                "Max_Completion_Tokens",
                "max_completion_tokens",
                "max_tokens",
            ),
        ] {
            let c = with("openai_compatible", field).unwrap().unwrap();
            let body = openai_body(&c.model, c.token_field, request.clone());
            assert_eq!(body[sent], 300, "{field}");
            assert!(body.get(absent).is_none(), "{field}");
            let warm = body.get("temperature").is_some();
            assert_eq!(warm, sent == "max_tokens", "{field}");
        }
        assert!(with("openai_compatible", "tokens").is_err());
        assert!(with("anthropic", "max_tokens").is_err());
    }
}
