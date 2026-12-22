//! Response examples against their schemas: mocks and contract tests are built from the examples.

use serde_json::{Map, Value};

use crate::route::Api;
use crate::{ApiInfo, openapi};

impl<S: Clone + Send + Sync + 'static> Api<S> {
    /// Fails when the example of a response does not fit its schema: a required field is missing, or a
    /// value has another type or is not one of the listed ones. Meant for a test of the route table.
    ///
    /// # Errors
    /// The operation and the place inside its example.
    pub fn validate_examples(&self, info: &ApiInfo) -> Result<(), String> {
        let doc = self.openapi(info);
        let components = doc["components"]["schemas"].as_object();
        let empty = Map::new();
        let schemas = components.unwrap_or(&empty);
        let paths = doc["paths"].as_object().into_iter().flat_map(Map::values);
        for op in paths.filter_map(Value::as_object).flat_map(Map::values) {
            let responses = op["responses"]
                .as_object()
                .into_iter()
                .flat_map(Map::values);
            let media = responses
                .filter_map(|r| r["content"].as_object())
                .flat_map(Map::values);
            for m in media {
                let Some(example) = m.get("example") else {
                    continue;
                };
                fits(&m["schema"], example, schemas, "example")
                    .map_err(|e| format!("{}: {e}", op["operationId"].as_str().unwrap_or("?")))?;
            }
        }
        Ok(())
    }
}

/// Checks `v` against the keywords schemars writes for Rust types; others are not looked at.
fn fits(schema: &Value, v: &Value, all: &Map<String, Value>, at: &str) -> Result<(), String> {
    let Some(s) = schema.as_object() else {
        return Ok(());
    };
    if let Some(target) = s.get("$ref").and_then(Value::as_str)
        && let Some(target) = target
            .strip_prefix(openapi::COMPONENT_PREFIX)
            .and_then(|name| all.get(name))
    {
        fits(target, v, all, at)?;
    }
    if let Some(types) = s.get("type") {
        let fits_one = match types {
            Value::Array(a) => a.iter().any(|t| is_type(t, v)),
            t => is_type(t, v),
        };
        if !fits_one {
            return Err(format!("{at} is not of type {types}"));
        }
    }
    if s.get("const").is_some_and(|c| c != v) {
        return Err(format!("{at} is not {}", s["const"]));
    }
    if let Some(listed) = s.get("enum").and_then(Value::as_array)
        && !listed.contains(v)
    {
        return Err(format!("{at} is not a listed value"));
    }
    for part in s
        .get("allOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        fits(part, v, all, at)?;
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(options) = s.get(key).and_then(Value::as_array) {
            let mut last = Ok(());
            for o in options {
                last = fits(o, v, all, at);
                if last.is_ok() {
                    break;
                }
            }
            last?;
        }
    }
    if let (Some(items), Some(values)) = (s.get("items"), v.as_array()) {
        for (i, value) in values.iter().enumerate() {
            fits(items, value, all, &format!("{at}[{i}]"))?;
        }
    }
    let Some(object) = v.as_object() else {
        return Ok(());
    };
    let required = s.get("required").and_then(Value::as_array);
    for name in required.into_iter().flatten().filter_map(Value::as_str) {
        if !object.contains_key(name) {
            return Err(format!("{at} has no {name}"));
        }
    }
    let properties = s.get("properties").and_then(Value::as_object);
    for (name, value) in object {
        if let Some(p) = properties.and_then(|p| p.get(name)) {
            fits(p, value, all, &format!("{at}.{name}"))?;
        }
    }
    Ok(())
}

fn is_type(t: &Value, v: &Value) -> bool {
    match t.as_str() {
        Some("null") => v.is_null(),
        Some("boolean") => v.is_boolean(),
        Some("integer") => v.is_i64() || v.is_u64(),
        Some("number") => v.is_number(),
        Some("string") => v.is_string(),
        Some("array") => v.is_array(),
        Some("object") => v.is_object(),
        _ => true,
    }
}
