//! Serde-deserializable egress configuration (TOML, JSON, env-derived, ...).

use std::time::Duration;

use serde::Deserialize;

use crate::secret::Secret;

/// Reserved route name for a direct (no relay) connection.
pub const DIRECT: &str = "direct";

pub(crate) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Longest accepted `breaker.cooldown_secs`: one day.
pub const MAX_COOLDOWN_SECS: u64 = 86_400;

/// Top-level egress configuration.
///
/// ```toml
/// [[relays]]
/// name = "relay-a"
/// url = "http://192.0.2.10:3128"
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
    /// Circuit breaker tuning, shared by all routes.
    #[serde(default)]
    pub breaker: BreakerConfig,
}

/// An HTTP(S) CONNECT proxy outside the filtered network.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayConfig {
    /// Unique, non-empty name by which rules refer to this relay.
    pub name: String,
    /// `http(s)://host:port`, without credentials (use `username`/`password`).
    pub url: String,
    /// Basic-auth user for the proxy. `None` sends no proxy credentials.
    pub username: Option<Secret>,
    /// Basic-auth password. Requires `username`; `None` with a username means an empty password.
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
    /// Connect timeout in milliseconds, greater than zero. `None` takes the default rule's value,
    /// or 5 s if that is unset too.
    pub connect_timeout_ms: Option<u64>,
    /// Total timeout of one attempt in milliseconds, greater than zero; each failover attempt gets
    /// the full value. `None` takes the default rule's value, or 30 s if that is unset too.
    pub timeout_ms: Option<u64>,
}

/// Policy for hosts that no rule matches. Its timeouts are also inherited by rules that set none.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultRule {
    /// Route names (`direct` or relay names) in order of preference; must not be empty. Defaults to
    /// `["direct"]`.
    #[serde(default = "default_routes")]
    pub routes: Vec<String>,
    /// Connect timeout in milliseconds, greater than zero; `None` means 5 s.
    pub connect_timeout_ms: Option<u64>,
    /// Total timeout of one attempt in milliseconds, greater than zero; `None` means 30 s.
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
/// `failure_threshold` consecutive connect failures. A relay that cannot be reached is skipped for
/// every destination; a destination that cannot be reached only for itself.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BreakerConfig {
    /// Consecutive connect failures that open the breaker; at least 1, default 3.
    pub failure_threshold: u32,
    /// How long an open route is skipped, in seconds; default 30, at most [`MAX_COOLDOWN_SECS`].
    /// After that one more failure re-opens it at once.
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
    /// A relay is named `direct` or has an empty name; holds that name.
    #[error("relay name `{0}` is reserved or empty")]
    ReservedRelayName(String),
    /// Two relays share this name.
    #[error("duplicate relay name `{0}`")]
    DuplicateRelay(String),
    /// A relay's URL or credentials are unacceptable.
    #[error("relay `{name}`: {reason}")]
    InvalidRelay {
        /// The relay's configured name.
        name: String,
        /// What is wrong, as a fixed text without the URL.
        reason: &'static str,
    },
    /// A rule or the default names a route that is neither `direct` nor a configured relay.
    #[error("unknown route `{0}` (expected `direct` or a relay name)")]
    UnknownRoute(String),
    /// A rule or the default lists no route.
    #[error("a rule or the default has an empty route list")]
    EmptyRoutes,
    /// Not a host name or `*.suffix`: only ASCII letters, digits, `-`, `_` and `.` are accepted, so
    /// schemes, ports and other wildcards are refused. Holds the pattern as written.
    #[error("invalid host pattern `{0}`")]
    InvalidHostPattern(String),
    /// A pattern appears twice, compared ignoring case and a trailing dot.
    #[error("host pattern `{0}` is declared more than once")]
    DuplicatePattern(String),
    /// `breaker.failure_threshold` is 0.
    #[error("breaker.failure_threshold must be at least 1")]
    ZeroThreshold,
    /// `breaker.cooldown_secs` is over [`MAX_COOLDOWN_SECS`].
    #[error("breaker.cooldown_secs must be at most {MAX_COOLDOWN_SECS}")]
    CooldownTooLong,
    /// A `connect_timeout_ms` or `timeout_ms` is 0.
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
