//! `$ref`: decoding it, refusing what has no type, and its TypeScript form.

use serde_json::Value;

use crate::{is_ident, lit_str};

/// A `$ref` is a URI fragment: `%7B` stands for `{`. What is no valid escape stays as it is.
pub(crate) fn percent_decoded(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%')
            .then(|| s.get(i + 1..i + 3))
            .flatten()
            .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(escaped.unwrap_or(bytes[i]));
        i += if escaped.is_some() { 3 } else { 1 };
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

/// Why a `$ref` has no type.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BadRef<'a> {
    /// It points inside a component's schema: the generated type has no `properties` or `items` to
    /// follow it into.
    Inner(&'a str),
    /// It is no component of this document.
    Unknown(&'a str),
}

/// Keywords whose object maps names (of properties, schemas, statuses) to values. A name is no keyword,
/// even if it reads like one: a property may be called `default`.
const NAME_MAPS: [&str; 16] = [
    "$defs",
    "callbacks",
    "content",
    "definitions",
    "dependentSchemas",
    "headers",
    "links",
    "parameters",
    "pathItems",
    "paths",
    "patternProperties",
    "properties",
    "requestBodies",
    "responses",
    "schemas",
    "webhooks",
];

/// The first `$ref` of the document that has no type.
pub(crate) fn bad_ref(doc: &Value) -> Option<BadRef<'_>> {
    find(doc, doc, false)
}

fn find<'a>(doc: &Value, v: &'a Value, names: bool) -> Option<BadRef<'a>> {
    match v {
        Value::Array(a) => a.iter().find_map(|v| find(doc, v, false)),
        Value::Object(o) => o.iter().find_map(|(k, v)| match (k.as_str(), v) {
            _ if names => find(doc, v, false),
            ("$ref", Value::String(r)) => check(doc, r),
            // data, not schemas
            ("example" | "examples" | "default" | "const" | "enum", _) => None,
            (k, _) => find(doc, v, NAME_MAPS.contains(&k)),
        }),
        _ => None,
    }
}

/// Makes the references of a JSON Schema document to its `$defs` lead to the components of an OpenAPI document.
pub(crate) fn defs_to_components(v: &mut Value) {
    rewrite(v, false);
}

fn rewrite(v: &mut Value, names: bool) {
    match v {
        Value::Array(a) => a.iter_mut().for_each(|v| rewrite(v, false)),
        Value::Object(o) => {
            for (k, v) in o {
                match (k.as_str(), v) {
                    (_, v) if names => rewrite(v, false),
                    ("$ref", Value::String(r)) => {
                        if let Some(name) = r.strip_prefix("#/$defs/") {
                            *r = format!("#/components/schemas/{name}");
                        }
                    }
                    // data, not schemas
                    ("example" | "examples" | "default" | "const" | "enum", _) => {}
                    (k, v) => rewrite(v, NAME_MAPS.contains(&k)),
                }
            }
        }
        _ => {}
    }
}

fn check<'a>(doc: &Value, r: &'a str) -> Option<BadRef<'a>> {
    // Decoded before it is split, as RFC 6901 says: `%2F` separates, only `~1` is a slash in a name.
    let pointer = percent_decoded(r);
    let Some((section, name)) = pointer
        .strip_prefix("#/components/")
        .and_then(|p| p.split_once('/'))
    else {
        return Some(BadRef::Unknown(r));
    };
    if name.contains('/') {
        return Some(BadRef::Inner(r));
    }
    // No type is made for a shared path item: the path that names it would have no operations.
    if section == "pathItems" {
        return Some(BadRef::Unknown(r));
    }
    let known = doc
        .get("components")
        .and_then(|c| c.get(section))
        .and_then(|s| s.get(pointer_decoded(name)));
    known.is_none().then_some(BadRef::Unknown(r))
}

/// One segment of a JSON pointer.
fn pointer_decoded(segment: &str) -> String {
    segment.replace("~1", "/").replace("~0", "~")
}

/// `#/components/schemas/User` -> `components["schemas"]["User"]`
pub(crate) fn ref_type(r: &str) -> String {
    let pointer = percent_decoded(r);
    let Some(p) = pointer.strip_prefix("#/") else {
        return "unknown".into();
    };
    let mut parts = p.split('/').map(pointer_decoded);
    let mut out = parts.next().unwrap_or_default();
    // the first segment is written bare: anything but a plain name would be code
    if !is_ident(&out) {
        return "unknown".into();
    }
    for s in parts {
        out.push('[');
        out.push_str(&lit_str(&s));
        out.push(']');
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{Error, generate};

    #[test]
    fn references_are_decoded_and_never_lead_into_a_schema() {
        assert_eq!(
            ref_type("#/components/schemas/A%7Bb%7D"),
            "components[\"schemas\"][\"A{b}\"]"
        );
        for odd in ["100%", "%zz", "%", "%\u{e9}1"] {
            assert_eq!(percent_decoded(odd), odd);
        }
        let doc = |r: &str| {
            json!({"openapi": "3.1.0", "components": {"schemas": {
                "A": {"type": "string"}, "x/{y}": {"type": "string"}, "B": {"$ref": r}
            }}})
        };
        assert!(generate(&doc("#/components/schemas/A")).is_ok());
        assert!(generate(&doc("#/components/schemas/x~1%7By%7D")).is_ok());
        let inner = "#/components/schemas/A/properties/b";
        // An escaped separator is still one: this names a part of `x`, not the schema `x/{y}`.
        for r in [inner, "#/components/schemas/x%2F%7By%7D"] {
            assert_eq!(generate(&doc(r)), Err(Error::InnerRef(r.into())));
        }
        let shown = json!({"openapi": "3.1.0", "example": {"$ref": inner}});
        assert!(generate(&shown).is_ok(), "an example is data");
    }

    #[test]
    fn a_reference_to_nothing_is_an_error() {
        for r in [
            "#/components/schemas/Missing",
            "#/components/responses/A",
            "#/components/schemas",
            "#/paths/x",
            "other.json#/components/schemas/A",
        ] {
            let doc = json!({"openapi": "3.1.0", "components": {"schemas": {
                "A": {"type": "string"}, "B": {"$ref": r}
            }}});
            assert_eq!(generate(&doc), Err(Error::UnknownRef(r.into())));
        }
    }

    #[test]
    fn a_property_named_like_a_keyword_is_looked_into() {
        let missing = "#/components/schemas/Missing";
        for name in ["default", "example", "enum", "const", "properties", "$ref"] {
            let doc = json!({"openapi": "3.1.0", "components": {"schemas": {
                "A": {"type": "object", "properties": {name: {"$ref": missing}}}
            }}});
            assert_eq!(
                generate(&doc),
                Err(Error::UnknownRef(missing.into())),
                "{name}"
            );
        }
        let doc = json!({"openapi": "3.1.0", "components": {"schemas": {
            "A": {"type": "object", "default": {"$ref": missing}}
        }}});
        assert!(generate(&doc).is_ok(), "a default value is data");
    }
}
