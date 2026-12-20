//! Serde-deserializable egress configuration (TOML, JSON, env-derived, ...).

use std::time::Duration;

use serde::Deserialize;

use crate::secret::Secret;

/// Reserved route name for a direct (no relay) connection.
pub const DIRECT: &str = "direct";

pub(crate) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Top-level egress configuration.
///
/// ```toml
/// [[relays]]
/// name = "relay-a"
/// url = "http://49.13.151.189:3128"
/// username = "svc"
/// password = "..."
///
/// [[rules]]
/// hosts = ["api.telegram.org", "*.googleapis.com"]
/// routes = ["relay-a", "relay-b"]
/// connect_timeout_ms = 3000
///
/// [[rules]]
/// hosts = ["*.zibal.ir"]
/// routes = ["direct"]
///
/// [default]
/// routes = ["direct"]
/// ```
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EgressConfig {
    /// Named relays; the name `direct` is reserved.
    #[serde(default)]
    pub relays: Vec<RelayConfig>,
    /// Destination rules. Precedence: exact host, then the longest `*.suffix`.
    #[serde(default)]
    pub rules: Vec<RuleConfig>,
    /// Used when no rule matches. Defaults to `direct`.
    #[serde(default)]
    pub default: DefaultRule,
    #[serde(default)]
    pub breaker: BreakerConfig,
}

/// An HTTP(S) CONNECT proxy outside the filtered network.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayConfig {
    pub name: String,
    /// `http(s)://host:port`, without credentials (use `username`/`password`).
    pub url: String,
    pub username: Option<Secret>,
    pub password: Option<Secret>,
}

/// Maps host patterns to an ordered list of routes (first = preferred).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleConfig {
    /// `example.com` (exact) or `*.example.com` (subdomains only, not the apex).
    pub hosts: Vec<String>,
    /// Route names: `direct` or relay names, tried in order on failover.
    pub routes: Vec<String>,
    pub connect_timeout_ms: Option<u64>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultRule {
    #[serde(default = "default_routes")]
    pub routes: Vec<String>,
    pub connect_timeout_ms: Option<u64>,
    pub timeout_ms: Option<u64>,
}

impl Default for DefaultRule {
    fn default() -> Self {
        Self {
            routes: default_routes(),
            connect_timeout_ms: None,
            timeout_ms: None,
        }
    }
}

fn default_routes() -> Vec<String> {
    vec![DIRECT.to_owned()]
}

/// Circuit breaker: skip a route for `cooldown_secs` after
/// `failure_threshold` consecutive connect failures.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BreakerConfig {
    pub failure_threshold: u32,
    pub cooldown_secs: u64,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 3,
            cooldown_secs: 30,
        }
    }
}

/// Invalid configuration. Messages never contain relay URLs or credentials.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("relay name `{0}` is reserved or empty")]
    ReservedRelayName(String),
    #[error("duplicate relay name `{0}`")]
    DuplicateRelay(String),
    #[error("relay `{name}`: {reason}")]
    InvalidRelay { name: String, reason: &'static str },
    #[error("unknown route `{0}` (expected `direct` or a relay name)")]
    UnknownRoute(String),
    #[error("a rule or the default has an empty route list")]
    EmptyRoutes,
    #[error("invalid host pattern `{0}`")]
    InvalidHostPattern(String),
    #[error("host pattern `{0}` is declared more than once")]
    DuplicatePattern(String),
    #[error("breaker.failure_threshold must be at least 1")]
    ZeroThreshold,
    #[error("timeouts must be greater than zero")]
    ZeroTimeout,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_from_toml_and_redacts_debug() {
        let cfg: EgressConfig = toml::from_str(
            r#"
            [[relays]]
            name = "a"
            url = "http://10.0.0.1:3128"
            username = "svc-user"
            password = "p4ss-w0rd"

            [[rules]]
            hosts = ["api.telegram.org", "*.googleapis.com"]
            routes = ["a", "direct"]
            timeout_ms = 1000

            [breaker]
            failure_threshold = 2
            "#,
        )
        .unwrap();
        assert_eq!(cfg.relays.len(), 1);
        assert_eq!(cfg.default.routes, ["direct"]);
        assert_eq!(cfg.breaker.failure_threshold, 2);
        assert_eq!(cfg.breaker.cooldown_secs, 30);
        let dbg = format!("{cfg:?} {cfg:#?}");
        assert!(!dbg.contains("p4ss-w0rd"));
        assert!(!dbg.contains("svc-user"));
        assert!(dbg.contains("REDACTED"));
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let r: Result<EgressConfig, _> = toml::from_str("bogus = 1");
        assert!(r.is_err());
    }
}
