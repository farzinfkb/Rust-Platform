//! Which of the models asked for has answered, and which rule covers it.

use super::{ModelRoute, normal_model_id};

/// The route of `asked` (a model, then its fallbacks) that `served` stands for: the same name, the name without its
/// `:variant`, or a dated release of it (`-2024-07-18`, `-20241022`, `-2411`). `served` itself when it is none of
/// them, and the first of `asked` when the provider did not say.
#[must_use]
pub fn served_model_of<'a>(served: Option<&'a str>, asked: &'a [String]) -> &'a str {
    let Some(served) = served.filter(|s| !s.is_empty()) else {
        return asked.first().map_or("", String::as_str);
    };
    // A dated fallback is a model of its own: the exact name goes first.
    if let Some(id) = asked.iter().find(|id| *id == served) {
        return id;
    }
    let plain = normal_model_id(served);
    asked
        .iter()
        .find(|id| {
            let route = ModelRoute::parse(id);
            let name = route.as_ref().map_or(id.as_str(), ModelRoute::model);
            let name = normal_model_id(name);
            plain == name || is_release_of(&plain, name.strip_suffix("-latest").unwrap_or(&name))
        })
        .map_or(served, String::as_str)
}

/// How providers write the date of a release at the end of a name; `0` is any digit.
const DATES: [&str; 2] = ["-0000-00-00", "-00000000"];
/// The same with year and month only, or month and day.
const SHORT_DATE: &str = "-0000";

fn is_release_of(served: &str, model: &str) -> bool {
    let mut shapes = DATES.into_iter().chain([SHORT_DATE]);
    shapes.any(|shape| without(served, shape) == Some(model))
}

/// The name without the full date of its release.
pub(super) fn without_date(id: &str) -> &str {
    let base = DATES.into_iter().find_map(|shape| without(id, shape));
    base.unwrap_or(id)
}

/// The start of `id` when its end has this shape.
fn without<'a>(id: &'a str, shape: &str) -> Option<&'a str> {
    let (base, end) = id.split_at_checked(id.len().checked_sub(shape.len())?)?;
    let same = end.bytes().zip(shape.bytes()).all(|(b, s)| match s {
        b'0' => b.is_ascii_digit(),
        _ => b == s,
    });
    same.then_some(base)
}

/// Whether a rule for `scope` covers `model`: `scope` is that very route, or a start of it that ends in `/`
/// (`openai/`, `direct/`, `direct/groq/`).
#[must_use]
pub fn model_scope_matches(scope: &str, model: &str) -> bool {
    scope == model || (scope.ends_with('/') && model.starts_with(scope))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn served<'a>(served: &'a str, asked: &[&'a str]) -> String {
        let asked: Vec<String> = asked.iter().map(|s| (*s).to_owned()).collect();
        served_model_of(Some(served), &asked).to_owned()
    }

    #[test]
    fn the_route_asked_for_is_found_again() {
        for (answer, asked) in [
            ("openai/gpt-4o-mini", "openai/gpt-4o-mini"),
            ("openai/gpt-4o-mini-2024-07-18", "openai/gpt-4o-mini"),
            (
                "anthropic/claude-3-5-sonnet-20241022",
                "anthropic/claude-3-5-sonnet",
            ),
            (
                "anthropic/claude-3-7-sonnet-20250219",
                "anthropic/claude-3.7-sonnet",
            ),
            ("mistralai/mistral-large-2411", "mistralai/mistral-large"),
            (
                "meta-llama/llama-3.3-70b-instruct",
                "meta-llama/llama-3.3-70b-instruct:free",
            ),
            (
                "claude-sonnet-4-5-20250929",
                "direct/anthropic/claude-sonnet-4-5",
            ),
            ("mistral-large-2411", "direct/mistral/mistral-large-latest"),
            ("GPT-4o-mini", "direct/openai/gpt-4o-mini"),
        ] {
            assert_eq!(served(answer, &[asked]), asked);
        }
    }

    #[test]
    fn another_model_keeps_its_own_name() {
        for (answer, asked) in [
            ("anthropic/claude-haiku-5-5", "openai/gpt-4o-mini"),
            ("openai/gpt-4o-mini-search-preview", "openai/gpt-4o-mini"),
            ("openai/gpt-4o", "openai/gpt-4o-mini"),
            (
                "anthropic/claude-haiku-5-6-20261001",
                "anthropic/claude-haiku-5.5",
            ),
            ("openai/gpt-4", "openai/gpt-4-0613"),
            ("a/b-2024-07", "a/b"),
            ("a/b-2024-07-18-1", "a/b"),
        ] {
            assert_eq!(served(answer, &[asked]), answer);
        }
    }

    #[test]
    fn fallbacks_are_looked_at_and_an_exact_name_wins() {
        let asked = ["deepseek/deepseek-r1", "deepseek/deepseek-r1-0528"];
        assert_eq!(served("deepseek/deepseek-r1-0528", &asked), asked[1]);
        let asked = ["openai/gpt-4o-mini", "anthropic/claude-haiku-5-5"];
        assert_eq!(
            served("anthropic/claude-haiku-5-5-20261001", &asked),
            asked[1]
        );
    }

    #[test]
    fn a_silent_provider_answered_with_the_first() {
        let asked = ["a/b".to_owned(), "c/d".to_owned()];
        assert_eq!(served_model_of(None, &asked), "a/b");
        assert_eq!(served_model_of(Some(""), &asked), "a/b");
        assert_eq!(served_model_of(None, &[]), "");
    }

    #[test]
    fn a_scope_is_a_route_or_a_start_of_it() {
        assert!(model_scope_matches("openai/gpt-4o", "openai/gpt-4o"));
        assert!(model_scope_matches("openai/", "openai/gpt-4o"));
        assert!(model_scope_matches("direct/groq/", "direct/groq/a/b"));
        assert!(!model_scope_matches("openai/gpt-4o", "openai/gpt-4o-mini"));
        assert!(!model_scope_matches("openai", "openai/gpt-4o"));
        assert!(!model_scope_matches("openai/", "direct/openai/gpt-4o"));
        assert!(!model_scope_matches("", "openai/gpt-4o"));
    }
}
