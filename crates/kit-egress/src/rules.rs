//! Destination rule matching.

use std::{collections::HashMap, time::Duration};

use crate::config::{
    ConfigError, DEFAULT_CONNECT_TIMEOUT, DEFAULT_TIMEOUT, DefaultRule, RuleConfig,
};

/// Resolved routing policy for a destination.
#[derive(Debug, Clone)]
pub(crate) struct Policy {
    /// Indexes into the route table, in preference order.
    pub routes: Vec<usize>,
    pub connect_timeout: Duration,
    pub timeout: Duration,
}

/// Lower-cases and strips a trailing dot (`Example.COM.` -> `example.com`).
pub(crate) fn normalize_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// A host, or everything below one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostPattern {
    /// `example.com`
    Exact(String),
    /// `*.example.com`, held as `.example.com`: any depth below, not the host itself.
    Under(String),
}

impl HostPattern {
    pub(crate) fn parse(pattern: &str) -> Result<Self, ConfigError> {
        let host = normalize_host(pattern);
        let name = host.strip_prefix("*.");
        if !valid_name(name.unwrap_or(&host)) {
            return Err(ConfigError::InvalidHostPattern(pattern.to_owned()));
        }
        Ok(match name {
            Some(name) => Self::Under(format!(".{name}")),
            None => Self::Exact(host),
        })
    }

    /// `host` in lower case.
    pub(crate) fn matches(&self, host: &str) -> bool {
        match self {
            Self::Exact(h) => host == h,
            Self::Under(suffix) => is_under(host, suffix),
        }
    }
}

fn is_under(host: &str, suffix: &str) -> bool {
    host.len() > suffix.len() && host.ends_with(suffix)
}

#[derive(Debug)]
pub(crate) struct RuleSet {
    exact: HashMap<String, usize>,
    /// `(".suffix", rule index)`, longest suffix first.
    wildcards: Vec<(String, usize)>,
    policies: Vec<Policy>,
    default: Policy,
}

impl RuleSet {
    pub(crate) fn build(
        rules: &[RuleConfig],
        default: &DefaultRule,
        route_index: &HashMap<String, usize>,
    ) -> Result<Self, ConfigError> {
        let default_policy = policy(
            &default.routes,
            default.connect_timeout_ms,
            default.timeout_ms,
            None,
            route_index,
        )?;
        let mut exact = HashMap::new();
        let mut wildcards = Vec::new();
        let mut policies = Vec::with_capacity(rules.len());
        for (i, rule) in rules.iter().enumerate() {
            policies.push(policy(
                &rule.routes,
                rule.connect_timeout_ms,
                rule.timeout_ms,
                Some(&default_policy),
                route_index,
            )?);
            for pattern in &rule.hosts {
                let taken = match HostPattern::parse(pattern)? {
                    HostPattern::Under(suffix) => {
                        let taken = wildcards.iter().any(|(s, _)| *s == suffix);
                        wildcards.push((suffix, i));
                        taken
                    }
                    HostPattern::Exact(host) => exact.insert(host, i).is_some(),
                };
                if taken {
                    return Err(ConfigError::DuplicatePattern(pattern.clone()));
                }
            }
        }
        // Longest (most specific) suffix first; duplicates are rejected above so
        // there are no ties between equal-length suffixes that could both match.
        wildcards.sort_by_key(|(s, _)| std::cmp::Reverse(s.len()));
        Ok(Self {
            exact,
            wildcards,
            policies,
            default: default_policy,
        })
    }

    /// Precedence: exact host > longest `*.suffix` > default.
    /// `*.example.com` matches `a.example.com` and `a.b.example.com`, not `example.com`.
    pub(crate) fn lookup(&self, host: &str) -> &Policy {
        if let Some(&i) = self.exact.get(host) {
            return &self.policies[i];
        }
        for (suffix, i) in &self.wildcards {
            if is_under(host, suffix) {
                return &self.policies[*i];
            }
        }
        &self.default
    }
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('.')
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn policy(
    routes: &[String],
    connect_ms: Option<u64>,
    total_ms: Option<u64>,
    fallback: Option<&Policy>,
    route_index: &HashMap<String, usize>,
) -> Result<Policy, ConfigError> {
    if routes.is_empty() {
        return Err(ConfigError::EmptyRoutes);
    }
    let routes = routes
        .iter()
        .map(|name| {
            route_index
                .get(name)
                .copied()
                .ok_or_else(|| ConfigError::UnknownRoute(name.clone()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let pick = |ms: Option<u64>, inherited: Option<Duration>, dflt: Duration| match ms {
        Some(0) => Err(ConfigError::ZeroTimeout),
        Some(ms) => Ok(Duration::from_millis(ms)),
        None => Ok(inherited.unwrap_or(dflt)),
    };
    Ok(Policy {
        routes,
        connect_timeout: pick(
            connect_ms,
            fallback.map(|p| p.connect_timeout),
            DEFAULT_CONNECT_TIMEOUT,
        )?,
        timeout: pick(total_ms, fallback.map(|p| p.timeout), DEFAULT_TIMEOUT)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(hosts: &[&str], routes: &[&str]) -> RuleConfig {
        RuleConfig {
            hosts: hosts.iter().map(|s| (*s).to_owned()).collect(),
            routes: routes.iter().map(|s| (*s).to_owned()).collect(),
            connect_timeout_ms: None,
            timeout_ms: None,
        }
    }

    fn index() -> HashMap<String, usize> {
        [("direct", 0), ("a", 1), ("b", 2), ("c", 3)]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect()
    }

    fn set(rules: &[RuleConfig]) -> RuleSet {
        RuleSet::build(rules, &DefaultRule::default(), &index()).unwrap()
    }

    fn routes_for(set: &RuleSet, host: &str) -> Vec<usize> {
        set.lookup(&normalize_host(host)).routes.clone()
    }

    #[test]
    fn exact_beats_wildcard_regardless_of_declaration_order() {
        let s = set(&[
            rule(&["*.example.com"], &["a"]),
            rule(&["api.example.com"], &["b"]),
        ]);
        assert_eq!(routes_for(&s, "api.example.com"), [2]);
        assert_eq!(routes_for(&s, "other.example.com"), [1]);
    }

    #[test]
    fn longest_wildcard_suffix_wins() {
        let s = set(&[
            rule(&["*.example.com"], &["a"]),
            rule(&["*.eu.example.com"], &["b"]),
        ]);
        assert_eq!(routes_for(&s, "x.eu.example.com"), [2]);
        assert_eq!(routes_for(&s, "x.us.example.com"), [1]);
        assert_eq!(routes_for(&s, "deep.x.eu.example.com"), [2]);
    }

    #[test]
    fn wildcard_does_not_match_apex_or_lookalikes() {
        let s = set(&[rule(&["*.example.com"], &["a"])]);
        assert_eq!(routes_for(&s, "example.com"), [0]);
        assert_eq!(routes_for(&s, "badexample.com"), [0]);
        assert_eq!(routes_for(&s, "example.com.evil.org"), [0]);
    }

    #[test]
    fn matching_is_case_insensitive_and_ignores_trailing_dot() {
        let s = set(&[rule(&["API.Example.com"], &["a"])]);
        assert_eq!(routes_for(&s, "api.EXAMPLE.com."), [1]);
    }

    #[test]
    fn default_and_route_order_and_timeout_inheritance() {
        let mut def = DefaultRule {
            routes: vec!["c".into()],
            connect_timeout_ms: Some(111),
            timeout_ms: None,
        };
        def.timeout_ms = Some(222);
        let mut r = rule(&["x.org"], &["b", "a", "direct"]);
        r.timeout_ms = Some(999);
        let s = RuleSet::build(&[r], &def, &index()).unwrap();
        let p = s.lookup("x.org");
        assert_eq!(p.routes, [2, 1, 0]);
        assert_eq!(p.connect_timeout, Duration::from_millis(111));
        assert_eq!(p.timeout, Duration::from_millis(999));
        let d = s.lookup("unmatched.org");
        assert_eq!(d.routes, [3]);
        assert_eq!(d.timeout, Duration::from_millis(222));
    }

    #[test]
    fn invalid_configs_are_rejected() {
        let build = |rules: &[RuleConfig]| RuleSet::build(rules, &DefaultRule::default(), &index());
        assert!(matches!(
            build(&[rule(&["x.org"], &["nope"])]),
            Err(ConfigError::UnknownRoute(_))
        ));
        assert!(matches!(
            build(&[rule(&["x.org"], &[])]),
            Err(ConfigError::EmptyRoutes)
        ));
        for bad in [
            "",
            "*",
            "*.",
            "a.*.com",
            "http://x.org",
            "x.org:443",
            "a b",
            ".x.org",
        ] {
            assert!(
                matches!(
                    build(&[rule(&[bad], &["a"])]),
                    Err(ConfigError::InvalidHostPattern(_))
                ),
                "{bad}"
            );
        }
        assert!(matches!(
            build(&[rule(&["x.org"], &["a"]), rule(&["X.org"], &["b"])]),
            Err(ConfigError::DuplicatePattern(_))
        ));
        assert!(matches!(
            build(&[rule(&["*.x.org"], &["a"]), rule(&["*.x.org"], &["b"])]),
            Err(ConfigError::DuplicatePattern(_))
        ));
        let mut r = rule(&["x.org"], &["a"]);
        r.timeout_ms = Some(0);
        assert!(matches!(build(&[r]), Err(ConfigError::ZeroTimeout)));
    }
}
