//! Egress-aware HTTP client: the only way modules make outbound HTTP calls.
//!
//! Each destination host is mapped by rules to an ordered list of routes
//! (`direct` or an authenticated HTTP(S) CONNECT relay). One `reqwest::Client`
//! (rustls) is kept per route and connect-timeout. Idempotent requests (or ones
//! marked [`EgressRequest::retryable`]) fail over to the next route on connect
//! errors and timeouts; a per-route circuit breaker skips routes that keep
//! failing to connect.
//!
//! ```no_run
//! # async fn demo(cfg: kit_egress::EgressConfig) -> Result<(), Box<dyn std::error::Error>> {
//! let egress = kit_egress::Egress::new(cfg)?;
//! let resp = egress.get("https://api.telegram.org/bot.../getMe")?.send().await?;
//! # Ok(()) }
//! ```
//!
//! Redirects are **not** followed: a redirect target may belong to a different
//! rule (and route), so callers must re-issue the request through [`Egress`].
//! Request bodies are buffered (no streaming) so they can be replayed.
//!
//! Logging: spans/events carry only destination host, route name, method,
//! status, latency and error kind — never the path, query, headers, bodies or
//! proxy credentials. `reqwest` errors are stripped of their URL before being
//! returned.

#![cfg_attr(test, allow(clippy::unwrap_used))]

mod body;
mod breaker;
mod config;
mod egress;
mod rules;
mod secret;

pub use body::{BodyError, ResponseExt};
pub use config::{
    BreakerConfig, ConfigError, DIRECT, DefaultRule, EgressConfig, RelayConfig, RuleConfig,
};
pub use egress::{Egress, EgressError, EgressRequest, ErrorKind, RouteHealth};
pub use reqwest::{self, Method, Response, StatusCode, Url, header};
pub use secret::Secret;
