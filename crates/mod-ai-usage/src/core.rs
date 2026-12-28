//! Limits and what counts against them, without I/O.

use kit_llm::core::{MAX_ROUTE_CHARS, ModelRoute, model_scope_matches};
use serde::{Deserialize, Serialize};

/// Most limits of a workspace.
pub const MAX_LIMITS: usize = 20;

/// The highest cap of money, in millionths of a US dollar: 100 000 dollars.
pub const MAX_CAP_MICRO_USD: u64 = 100_000_000_000;

/// The highest cap of requests.
pub const MAX_CAP_REQUESTS: u64 = 10_000_000;

/// Longest name of a model or start of one, in characters.
pub const MAX_MODEL_CHARS: usize = MAX_ROUTE_CHARS;

/// What a call is held at before anything is known about its model, in millionths of a US dollar.
pub const DEFAULT_ESTIMATE: u64 = 20_000;

/// The least that a call is held at.
pub const MIN_ESTIMATE: u64 = 1_000;

/// The most that a call is held at.
pub const MAX_ESTIMATE: u64 = 500_000;

/// How long a cap lasts, in the time zone of the workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Period {
    /// From midnight to midnight.
    Day,
    /// From the first of a month to the first of the next.
    Month,
}

impl Period {
    /// Its name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Month => "month",
        }
    }

    /// Reads [`as_str`](Self::as_str) back.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        let all = [Self::Day, Self::Month];
        all.into_iter().find(|period| period.as_str() == name)
    }
}

/// Whose key paid for a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeySource {
    /// That of the workspace.
    Own,
    /// That of the application.
    Shared,
}

impl KeySource {
    /// Its name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Own => "own",
            Self::Shared => "shared",
        }
    }

    /// Reads [`as_str`](Self::as_str) back.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        let all = [Self::Own, Self::Shared];
        all.into_iter().find(|source| source.as_str() == name)
    }
}

/// How much of something was used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// In millionths of a US dollar. Calls of which the cost is not known count as estimated.
    pub micro_usd: u64,
    /// Calls that did not fail, those in flight included.
    pub requests: u64,
}

impl Usage {
    /// Both added up.
    #[must_use]
    pub fn plus(self, other: Self) -> Self {
        Self {
            micro_usd: self.micro_usd.saturating_add(other.micro_usd),
            requests: self.requests.saturating_add(other.requests),
        }
    }
}

/// How long prompts and answers were, in tokens. A call of which the provider does not say it adds nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Tokens {
    /// Those of the prompts, what came from a cache included.
    pub input_tokens: u64,
    /// Those of the answers, reasoning included.
    pub output_tokens: u64,
}

impl Tokens {
    /// Of prompts and of answers.
    #[must_use]
    pub const fn new(input_tokens: u64, output_tokens: u64) -> Self {
        Self {
            input_tokens,
            output_tokens,
        }
    }
}

/// How much may be used in a period. Start with [`LimitRule::new`] and set the rest.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LimitRule {
    /// The task it is for; `None` is every one.
    #[serde(default)]
    pub task: Option<String>,
    /// The route of the model it is for. One that ends in `/` stands for all that start with it, and `None` for every one.
    /// What a gateway chooses by itself, behind a route such as `vendor/auto`, is known only once it has answered.
    #[serde(default)]
    pub model: Option<String>,
    /// How long it lasts.
    pub period: Period,
    /// The most money, in millionths of a US dollar.
    #[serde(default)]
    pub cap_micro_usd: Option<u64>,
    /// The most calls.
    #[serde(default)]
    pub cap_requests: Option<u64>,
    /// Warn once in each period when this much of a cap is used, from 1 to 99.
    #[serde(default)]
    pub warn_percent: Option<u8>,
}

impl LimitRule {
    /// For every task and every model, without a cap yet: at least one is needed.
    #[must_use]
    pub const fn new(period: Period) -> Self {
        Self {
            task: None,
            model: None,
            period,
            cap_micro_usd: None,
            cap_requests: None,
            warn_percent: None,
        }
    }

    /// Whether the numbers and the model make sense. The task is for the caller, who knows them.
    ///
    /// # Errors
    ///
    /// The name of the first field that does not.
    pub fn check(&self) -> Result<(), &'static str> {
        let within = |value: Option<u64>, most| value.is_none_or(|v| (1..=most).contains(&v));
        if !within(self.cap_micro_usd, MAX_CAP_MICRO_USD)
            || (self.cap_micro_usd.is_none() && self.cap_requests.is_none())
        {
            return Err("cap_micro_usd");
        }
        if !within(self.cap_requests, MAX_CAP_REQUESTS) {
            return Err("cap_requests");
        }
        if self.warn_percent.is_some_and(|p| !(1..=99).contains(&p)) {
            return Err("warn_percent");
        }
        if self.model.as_deref().is_some_and(|m| !is_model_scope(m)) {
            return Err("model");
        }
        Ok(())
    }

    /// Whether a call falls under it: one for `task` that asks for the first of `models` and can end up with any other.
    /// Until it is known which one answered, it counts so, too.
    #[must_use]
    pub fn covers(&self, task: &str, models: &[String]) -> bool {
        self.is_for(task) && models.iter().any(|model| self.counts(model))
    }

    /// Whether a call that `model` answered counts against it.
    #[must_use]
    pub fn counts_call(&self, task: &str, model: &str) -> bool {
        self.is_for(task) && self.counts(model)
    }

    /// Whether another call that may cost `estimate` would be too much. For money see [`is_too_much`].
    #[must_use]
    pub fn refuses(&self, used: Usage, estimate: u64) -> bool {
        self.cap_micro_usd
            .is_some_and(|cap| is_too_much(used.micro_usd, estimate, cap))
            || self.cap_requests.is_some_and(|cap| used.requests >= cap)
    }

    /// How much of the cap is used, of the two the one that is further, in percent and rounded down.
    #[must_use]
    pub fn percent(&self, used: Usage) -> u64 {
        let share = |used: u64, cap: Option<u64>| {
            let cap = cap.filter(|cap| *cap > 0)?;
            let percent = u128::from(used) * 100 / u128::from(cap);
            Some(u64::try_from(percent).unwrap_or(u64::MAX))
        };
        let money = share(used.micro_usd, self.cap_micro_usd);
        money
            .max(share(used.requests, self.cap_requests))
            .unwrap_or(0)
    }

    /// Whether it is time to warn.
    #[must_use]
    pub fn warns(&self, used: Usage) -> bool {
        self.warn_percent
            .is_some_and(|at| self.percent(used) >= u64::from(at))
    }

    /// What it is about. Two limits of a workspace never have the same.
    #[must_use]
    pub fn key(&self) -> String {
        let or_all = |name: &Option<String>| name.clone().unwrap_or_else(|| "*".to_owned());
        let (task, model) = (or_all(&self.task), or_all(&self.model));
        format!("{}:{task}:{model}", self.period.as_str())
    }

    /// The name under which a warning about it is remembered: a limit with other numbers warns again.
    #[cfg(feature = "db")]
    pub(crate) fn warning_key(&self) -> String {
        let number = |cap: Option<u64>| cap.map_or_else(String::new, |cap| cap.to_string());
        format!(
            "{}:{}:{}:{}",
            self.key(),
            number(self.cap_micro_usd),
            number(self.cap_requests),
            number(self.warn_percent.map(u64::from))
        )
    }

    fn is_for(&self, task: &str) -> bool {
        self.task.as_deref().is_none_or(|only| only == task)
    }

    fn counts(&self, model: &str) -> bool {
        let scope = self.model.as_deref();
        scope.is_none_or(|scope| model_scope_matches(scope, model))
    }
}

/// Whether this can name models: a route, or the start of one that ends in `/`.
#[must_use]
pub fn is_model_scope(text: &str) -> bool {
    let is_start = || ModelRoute::parse(&format!("{text}x")).is_some();
    ModelRoute::parse(text).is_some() || text == "direct/" || (text.ends_with('/') && is_start())
}

/// Whether a call that may cost `estimate` is too much after `used`, when there may be `cap`.
///
/// The first call of a period always goes: one that costs more than expected would otherwise close a small cap for good,
/// and nothing would ever correct the estimate. A cap of 0 lets none through.
#[must_use]
pub const fn is_too_much(used: u64, estimate: u64, cap: u64) -> bool {
    cap == 0 || (used > 0 && used.saturating_add(estimate) > cap)
}

/// What a call is held at until its cost is known: twice what the last ones of its model cost on average, within bounds.
#[must_use]
pub fn estimate(average: Option<u64>) -> u64 {
    average.map_or(DEFAULT_ESTIMATE, |average| {
        average.saturating_mul(2).clamp(MIN_ESTIMATE, MAX_ESTIMATE)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(cap_micro_usd: Option<u64>, cap_requests: Option<u64>) -> LimitRule {
        LimitRule {
            task: None,
            model: None,
            period: Period::Day,
            cap_micro_usd,
            cap_requests,
            warn_percent: Some(80),
        }
    }

    fn used(micro_usd: u64, requests: u64) -> Usage {
        Usage {
            micro_usd,
            requests,
        }
    }

    #[test]
    fn a_cap_can_be_used_up_but_not_passed() {
        let money = rule(Some(100), None);
        assert!(!money.refuses(used(60, 9), 40));
        assert!(money.refuses(used(60, 9), 41));
        let calls = rule(None, Some(3));
        assert!(!calls.refuses(used(1_000_000, 2), 40));
        assert!(calls.refuses(used(0, 3), 0));
        assert!(rule(Some(1), None).refuses(used(u64::MAX, u64::MAX), u64::MAX));
        assert!(!money.refuses(used(0, 0), 101), "the first one goes");
        assert!(money.refuses(used(1, 1), 100));
        assert!(is_too_much(0, 0, 0));
    }

    #[test]
    fn the_share_is_that_of_the_cap_that_is_further() {
        let both = rule(Some(1_000), Some(10));
        assert_eq!(both.percent(used(799, 1)), 79);
        assert!(!both.warns(used(799, 7)));
        assert!(both.warns(used(800, 1)));
        assert!(both.warns(used(0, 8)));
        assert_eq!(both.percent(used(3_000, 1)), 300);
        assert_eq!(rule(Some(1), None).percent(used(u64::MAX, 0)), u64::MAX);
    }

    #[test]
    fn a_limit_covers_what_a_call_can_end_up_with() {
        let mut limit = rule(Some(1), None);
        let models = ["a/one".to_owned(), "b/two".to_owned()];
        assert!(limit.covers("reply", &models));
        limit.model = Some("b/".to_owned());
        assert!(limit.covers("reply", &models));
        assert!(!limit.counts_call("reply", "a/one"));
        assert!(limit.counts_call("reply", "b/two"));
        limit.task = Some("digest".to_owned());
        assert!(!limit.covers("reply", &models));
        assert_eq!(limit.key(), "day:digest:b/");
        assert_eq!(rule(None, None).key(), "day:*:*");
    }

    #[test]
    fn senseless_limits_are_told_apart() {
        assert_eq!(rule(Some(1), None).check(), Ok(()));
        assert_eq!(rule(None, None).check(), Err("cap_micro_usd"));
        assert_eq!(rule(Some(0), Some(1)).check(), Err("cap_micro_usd"));
        assert_eq!(
            rule(None, Some(MAX_CAP_REQUESTS + 1)).check(),
            Err("cap_requests")
        );
        let mut limit = rule(Some(1), None);
        limit.warn_percent = Some(100);
        assert_eq!(limit.check(), Err("warn_percent"));
        limit.warn_percent = None;
        for (model, good) in [
            ("openai/", true),
            ("a/b-1.5:free", true),
            ("~a+b/", true),
            ("direct/", true),
            ("direct/openai/", true),
            ("direct/openai/a/", true),
            ("direct/nobody/", false),
            ("direct/openai", false),
            ("openai", false),
            ("a//", false),
            ("", false),
            ("/a", false),
            ("a b", false),
        ] {
            limit.model = Some(model.to_owned());
            assert_eq!(limit.check().is_ok(), good, "{model}");
        }
    }

    #[test]
    fn an_estimate_is_twice_the_average_within_bounds() {
        assert_eq!(estimate(None), DEFAULT_ESTIMATE);
        assert_eq!(estimate(Some(0)), MIN_ESTIMATE);
        assert_eq!(estimate(Some(3_000)), 6_000);
        assert_eq!(estimate(Some(u64::MAX)), MAX_ESTIMATE);
    }

    #[test]
    fn names_are_read_back() {
        for period in [Period::Day, Period::Month] {
            assert_eq!(Period::parse(period.as_str()), Some(period));
        }
        for source in [KeySource::Own, KeySource::Shared] {
            assert_eq!(KeySource::parse(source.as_str()), Some(source));
        }
        assert_eq!(Period::parse("year"), None);
        assert_eq!(KeySource::parse(""), None);
    }
}
