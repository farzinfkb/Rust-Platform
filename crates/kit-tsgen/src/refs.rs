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

/// The first `$ref` that points inside a component's schema. The generated type of a schema has no
/// `properties` or `items` to follow it into.
pub(crate) fn inner_ref(v: &Value) -> Option<&str> {
    match v {
        Value::Array(a) => a.iter().find_map(inner_ref),
        Value::Object(o) => o.iter().find_map(|(k, v)| match (k.as_str(), v) {
            ("$ref", Value::String(r)) => r
                .strip_prefix("#/components/schemas/")
                .is_some_and(|name| name.contains('/'))
                .then_some(r.as_str()),
            // data, not schemas
            ("example" | "examples" | "default" | "const" | "enum", _) => None,
            _ => inner_ref(v),
        }),
        _ => None,
    }
}

/// `#/components/schemas/User` -> `components["schemas"]["User"]`
pub(crate) fn ref_type(r: &str) -> String {
    let Some(p) = r.strip_prefix("#/") else {
        return "unknown".into();
    };
    let mut parts = p
        .split('/')
        .map(|s| percent_decoded(s).replace("~1", "/").replace("~0", "~"));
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
        let doc =
            |r: &str| json!({"openapi": "3.1.0", "components": {"schemas": {"B": {"$ref": r}}}});
        assert!(generate(&doc("#/components/schemas/A")).is_ok());
        let inner = "#/components/schemas/A/properties/b";
        assert_eq!(generate(&doc(inner)), Err(Error::InnerRef(inner.into())));
        let shown = json!({"openapi": "3.1.0", "example": {"$ref": inner}});
        assert!(generate(&shown).is_ok(), "an example is data");
    }
}
