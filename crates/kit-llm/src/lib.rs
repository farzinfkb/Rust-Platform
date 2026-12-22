//! LLM provider client behind [`ports::llm::LlmPort`] (decisions §110, INT-21).
//!
//! Two provider kinds, chosen by `LLM_PROVIDER`:
//!
//! * `anthropic`: `POST {base}/v1/messages` (`x-api-key`, `anthropic-version`). Structured output
//!   goes in `output_config.format`.
//! * `openai_compatible`: `POST {base}/chat/completions` (`Authorization: Bearer`), the shape
//!   most hosted and self-hosted gateways speak. Structured output goes in `response_format`.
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

#![cfg_attr(test, allow(clippy::unwrap_used))]

use std::{sync::Arc, time::Duration, time::Instant};

use async_trait::async_trait;
use kit_egress::{BodyError, Egress, EgressError, ErrorKind, ResponseExt, Secret, header};
use ports::llm::{
    LlmError, LlmPort, LlmRequest, LlmResponse, LlmRole, LlmStopReason, LlmUsage, NotConfigured,
};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

pub const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-5-5";
pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2023-06-01";
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;
pub const DEFAULT_MAX_CONCURRENT: usize = 4;
/// Largest provider answer read into memory.
const MAX_ANSWER_BYTES: usize = 1 << 20;
/// Largest prompt accepted, in characters (a guard against a runaway caller).
pub const MAX_PROMPT_CHARS: usize = 200_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Anthropic,
    OpenAiCompatible,
}

impl Provider {
    pub fn parse(s: &str) -> Option<Provider> {
        match s.trim().to_ascii_lowercase().as_str() {
            "anthropic" => Some(Provider::Anthropic),
            "openai_compatible" => Some(Provider::OpenAiCompatible),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct LlmConfig {
    pub provider: Provider,
    /// No trailing slash.
    pub base_url: String,
    pub api_key: Secret,
    pub model: String,
    pub timeout: Duration,
    pub max_concurrent: usize,
}

impl std::fmt::Debug for LlmConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmConfig")
            .field("provider", &self.provider)
            .field("base_url_host", &host_of(&self.base_url))
            .field("model", &self.model)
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
    /// `LLM_TIMEOUT_SECS` / `LLM_MAX_CONCURRENT` through `get`.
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
        if !url.username().is_empty() || url.password().is_some() || url.query().is_some() {
            return Err("LLM_BASE_URL must not carry credentials or a query".into());
        }
        let model = match (var("LLM_MODEL"), provider) {
            (Some(m), _) => m,
            (None, Provider::Anthropic) => DEFAULT_ANTHROPIC_MODEL.to_owned(),
            (None, Provider::OpenAiCompatible) => {
                return Err("LLM_MODEL is required for openai_compatible".into());
            }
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

pub struct HttpLlm {
    cfg: LlmConfig,
    egress: Arc<Egress>,
    permits: Arc<Semaphore>,
}

impl HttpLlm {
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
        match self.cfg.provider {
            Provider::Anthropic => (
                format!("{}/v1/messages", self.cfg.base_url),
                anthropic_body(&self.cfg.model, req),
            ),
            Provider::OpenAiCompatible => (
                format!("{}/chat/completions", self.cfg.base_url),
                openai_body(&self.cfg.model, req),
            ),
        }
    }
}

fn anthropic_body(model: &str, req: &LlmRequest) -> Value {
    let messages: Vec<Value> = req
        .messages
        .iter()
        .map(|m| json!({"role": m.role.as_str(), "content": m.content}))
        .collect();
    let mut body = json!({"model": model, "max_tokens": req.max_tokens, "messages": messages});
    if !req.system.is_empty() {
        body["system"] = json!(req.system);
    }
    if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    if let Some(schema) = &req.response_format {
        body["output_config"] = json!({"format": {"type": "json_schema", "schema": schema}});
    }
    body
}

fn openai_body(model: &str, req: &LlmRequest) -> Value {
    let mut messages = Vec::with_capacity(req.messages.len() + 1);
    if !req.system.is_empty() {
        messages.push(json!({"role": "system", "content": req.system}));
    }
    for m in &req.messages {
        messages.push(json!({"role": m.role.as_str(), "content": m.content}));
    }
    let mut body = json!({"model": model, "max_tokens": req.max_tokens, "messages": messages});
    if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    if let Some(schema) = &req.response_format {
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

fn parse_anthropic(v: &Value) -> Option<LlmResponse> {
    let text: String = v
        .get("content")?
        .as_array()?
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect();
    let usage = v.get("usage").cloned().unwrap_or(Value::Null);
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
            input_tokens: u32_at(&usage, "input_tokens"),
            output_tokens: u32_at(&usage, "output_tokens"),
        },
        stop_reason,
    })
}

fn parse_openai(v: &Value) -> Option<LlmResponse> {
    let choice = v.get("choices")?.as_array()?.first()?;
    let text = choice
        .get("message")?
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let usage = v.get("usage").cloned().unwrap_or(Value::Null);
    let stop_reason = match choice.get("finish_reason").and_then(Value::as_str) {
        Some("stop") | None => LlmStopReason::EndTurn,
        Some("length") => LlmStopReason::MaxTokens,
        Some("content_filter") => LlmStopReason::Refusal,
        Some(other) => LlmStopReason::Other(short(other)),
    };
    Some(LlmResponse {
        text,
        usage: LlmUsage {
            input_tokens: u32_at(&usage, "prompt_tokens"),
            output_tokens: u32_at(&usage, "completion_tokens"),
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
        if request.prompt_chars() > MAX_PROMPT_CHARS {
            return Err(LlmError::InvalidRequest("prompt too large"));
        }
        let Ok(_permit) = self.permits.clone().try_acquire_owned() else {
            tracing::warn!("llm concurrency cap reached");
            return Err(LlmError::Busy);
        };

        let (url, body) = self.build_call(&request);
        let bytes = serde_json::to_vec(&body).map_err(|_| LlmError::InvalidRequest("encode"))?;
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
                Provider::Anthropic => parse_anthropic(&v),
                Provider::OpenAiCompatible => parse_openai(&v),
            });
        let Some(out) = parsed else {
            tracing::warn!(provider, status, latency_ms, "llm answer unreadable");
            return Err(LlmError::BadResponse);
        };
        tracing::info!(
            provider,
            latency_ms,
            prompt_chars = request.prompt_chars(),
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
        assert_eq!(c.model, "claude-sonnet-5-5");
        assert_eq!(c.base_url, "https://api.anthropic.com");
        assert_eq!(c.max_concurrent, 4);
        assert!(!format!("{c:?}").contains("sk-secret"));
    }

    #[test]
    fn bad_config_is_named_without_values() {
        let e = |p: &[(&str, &str)]| LlmConfig::from_lookup(lookup(p)).unwrap_err();
        assert!(e(&[("LLM_PROVIDER", "nope")]).contains("LLM_PROVIDER"));
        assert!(e(&[("LLM_PROVIDER", "anthropic")]).contains("LLM_API_KEY"));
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
    }

    #[test]
    fn request_debug_hides_text() {
        let r = LlmRequest::new("secret system", vec![LlmMessage::user("secret user")], 10);
        let d = format!("{r:?}");
        assert!(!d.contains("secret"));
        assert!(d.contains("prompt_chars"));
    }
}
