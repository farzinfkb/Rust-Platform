//! Which route paths the router takes together, told as an error where axum would panic.

use std::collections::BTreeMap;

const SYNTAX: &str = "a parameter is written {name} at the end of a segment, a catch-all {*name} at \
                      the end of the path";

/// Parameter names of a route path. The `*` of a catch-all `{*rest}` is not part of its name, and
/// `{{` is a literal brace.
pub(crate) fn path_params(path: &str) -> Vec<&str> {
    let parameters = path.split('/').filter_map(parameter);
    parameters
        .map(|(_, name)| name.strip_prefix('*').unwrap_or(name))
        .collect()
}

/// What is before the parameter of a segment, and its name with the `*` of a catch-all.
pub(crate) fn parameter(segment: &str) -> Option<(&str, &str)> {
    let mut from = 0;
    loop {
        let open = from + segment[from..].find('{')?;
        if !segment[open + 1..].starts_with('{') {
            let name = segment[open + 1..].strip_suffix('}')?;
            return Some((&segment[..open], name));
        }
        from = open + 2;
    }
}

/// Text of a route path as a URI has it: two braces stand for one. It stays as it is and is not percent-encoded,
/// because the router compares it with the path before that is decoded.
#[cfg(any(feature = "mcp", feature = "testing"))]
pub(crate) fn literal(text: &str) -> String {
    text.replace("{{", "{").replace("}}", "}")
}

/// `path` as the router compares it: parameters without their names, a catch-all with its name.
fn pattern(path: &str) -> Result<String, &'static str> {
    if !path.starts_with('/') {
        return Err("path must start with /");
    }
    let mut segments = Vec::new();
    let mut rest = path.split('/').peekable();
    while let Some(segment) = rest.next() {
        if segment.starts_with([':', '*']) {
            return Err(SYNTAX);
        }
        // `{{` and `}}` are literal braces, not a parameter.
        let segment = segment.replace("{{", "\u{1}").replace("}}", "\u{2}");
        let (literal, parameter) = match segment.split_once('{') {
            None => (segment.as_str(), None),
            Some((before, name)) => (before, Some(name.strip_suffix('}').ok_or(SYNTAX)?)),
        };
        let name = parameter.map(|p| p.strip_prefix('*').unwrap_or(p));
        if literal.contains('}')
            || name.is_some_and(|n| n.is_empty() || n.contains(['{', '}', '*']))
        {
            return Err(SYNTAX);
        }
        segments.push(match parameter {
            None => literal.to_owned(),
            Some(p) if p.starts_with('*') => {
                if rest.peek().is_some() {
                    return Err(SYNTAX);
                }
                format!("{literal}{{{p}}}")
            }
            Some(_) => format!("{literal}{{}}"),
        });
    }
    Ok(segments.join("/"))
}

/// Fails on the first path the router refuses, alone or next to an earlier one. The same path may
/// come again (with another method).
pub(crate) fn check<'a>(paths: impl Iterator<Item = &'a str>) -> Result<(), String> {
    let mut known: BTreeMap<String, &str> = BTreeMap::new();
    for path in paths {
        let pattern = pattern(path).map_err(|e| format!("{path}: {e}"))?;
        if let Some(other) = known.insert(pattern, path)
            && other != path
        {
            return Err(format!(
                "{path} conflicts with {other}: only the parameter names differ"
            ));
        }
    }
    // A catch-all cannot share its place with a parameter, whatever follows that.
    for (catch_all, path) in &known {
        let Some(at) = catch_all.find("{*") else {
            continue;
        };
        let clash = known.iter().find(|(p, other)| {
            *other != path && p.starts_with(&catch_all[..at]) && p[at..].starts_with('{')
        });
        if let Some((_, other)) = clash {
            return Err(format!(
                "{path} conflicts with {other}: a catch-all next to a parameter"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{check, path_params};
    use axum::{Router, routing::get};

    /// Whether axum itself takes the paths, in this order.
    fn axum_takes(paths: &[&'static str]) -> bool {
        std::panic::catch_unwind(|| {
            let mut seen = Vec::new();
            paths.iter().fold(Router::<()>::new(), |r, p| {
                if seen.contains(p) {
                    return r;
                }
                seen.push(*p);
                r.route(p, get(|| async {}))
            })
        })
        .is_ok()
    }

    #[test]
    fn parameters_after_a_literal_count_and_escaped_braces_do_not() {
        for (path, names) in [
            ("/a", &[][..]),
            ("/a/{id}/b/{*rest}", &["id", "rest"]),
            ("/a/v{id}", &["id"]),
            ("/a/{{id}}", &[]),
            ("/a/{{x}}{id}", &["id"]),
        ] {
            assert_eq!(path_params(path), names, "{path}");
        }
    }

    #[test]
    fn check_agrees_with_the_router() {
        let paths = [
            "/a",
            "/a/",
            "/a/b",
            "/a/{id}",
            "/a/{slug}",
            "/a/{id}/x",
            "/a/{slug}/y",
            "/a/{slug}/x",
            "/a/{*rest}",
            "/a/{*all}",
            "/a/b/{*rest}",
            "/a/v{id}",
            "/a/v{n}",
            "/a/v{*rest}",
            "/{x}",
            "/{*x}",
            "/a/{{id}}",
            "/a/{id}/{*rest}",
            "/a/{x:y}",
        ];
        for one in paths {
            for two in paths {
                let ok = check([one, two].into_iter()).is_ok();
                assert_eq!(ok, axum_takes(&[one, two]), "{one} and {two}");
            }
        }
        for bad in [
            "a",
            "",
            "/:id",
            "/*rest",
            "/{}",
            "/{id",
            "/id}",
            "/{id}x",
            "/{*rest}/x",
            "/{a*b}",
            "/{*}",
        ] {
            assert!(check([bad].into_iter()).is_err(), "{bad}");
            assert!(!axum_takes(&[bad]), "{bad}");
        }
    }
}
