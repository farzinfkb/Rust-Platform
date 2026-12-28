//! The document of an API for programs outside: one key per caller, and errors that each operation names.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use crate::access::Access;
use crate::openapi::ApiInfo;
use crate::route::Api;

/// What the document of [`Api::openapi_external`] says beside its routes.
#[derive(Debug, Clone)]
pub struct ExternalDoc {
    /// Of the document as a whole.
    pub info: ApiInfo,
    /// What the key is called among the security schemes, such as `accessKey`. It is sent as `Authorization: Bearer`.
    pub security_scheme: &'static str,
    /// The tags in their order, each with its description.
    pub tags: Vec<(&'static str, &'static str)>,
    /// The webhooks, as OpenAPI has them. They can refer to components of the routes.
    pub webhooks: Map<String, Value>,
}

impl<S: Clone + Send + Sync + 'static> Api<S> {
    /// The OpenAPI 3.1 document of an API that programs outside call with a key. It says the same as [`Api::openapi`], in the
    /// terms of such a client:
    ///
    /// - The key is the only way in, and nothing speaks of cookies and CSRF.
    /// - Each error answer lists the codes that this operation can give under this status.
    /// - `x-permission` is the one permission of the operation.
    /// - Routes with [`Access::Authenticated`] are not there, for they refuse a key. Neither are types that only they use.
    /// - Objects are open, because later versions add fields.
    ///
    /// Keep the routes of that API in an [`Api`] of their own.
    #[must_use]
    pub fn openapi_external(&self, external: &ExternalDoc) -> Value {
        let mut document = self.openapi(&external.info);
        let mut unseen = BTreeSet::new();
        for route in &self.routes {
            let path = route.path.replace("{*", "{");
            if route.access == Access::Authenticated {
                let gone = leave_out(&mut document["paths"], &path, route.method.lower());
                references(&gone, &mut unseen);
                continue;
            }
            let described = &mut document["paths"][path][route.method.lower()];
            describe(described, route.access, external.security_scheme);
        }
        if let Value::Object(components) = &mut document["components"] {
            let mut scheme = Map::new();
            let bearer = json!({"type": "http", "scheme": "bearer"});
            scheme.insert(external.security_scheme.to_owned(), bearer);
            components.insert("securitySchemes".into(), scheme.into());
            for (part, names) in [
                ("schemas", &["Error", "ErrorCode"][..]),
                ("parameters", &["CsrfToken"]),
            ] {
                if let Some(Value::Object(part)) = components.get_mut(part) {
                    part.retain(|name, _| !names.contains(&name.as_str()));
                }
            }
        }
        let tags = external.tags.iter();
        document["tags"] = tags
            .map(|(name, description)| json!({"name": name, "description": description}))
            .collect();
        if !external.webhooks.is_empty() {
            document["webhooks"] = external.webhooks.clone().into();
        }
        forget(&mut document, unseen);
        open(&mut document["components"]["schemas"]);
        document
    }
}

/// Takes an operation out of the paths.
fn leave_out(paths: &mut Value, path: &str, method: &str) -> Value {
    let Value::Object(paths) = paths else {
        return Value::Null;
    };
    let Some(Value::Object(item)) = paths.get_mut(path) else {
        return Value::Null;
    };
    let gone = item.remove(method).unwrap_or_default();
    if item.is_empty() {
        paths.remove(path);
    }
    gone
}

/// Adds the types that a part of the document refers to.
fn references(part: &Value, names: &mut BTreeSet<String>) {
    match part {
        Value::String(text) => names.extend(
            text.strip_prefix("#/components/schemas/")
                .map(str::to_owned),
        ),
        Value::Array(items) => items.iter().for_each(|item| references(item, names)),
        Value::Object(fields) => fields.values().for_each(|field| references(field, names)),
        _ => {}
    }
}

/// These types and all that they refer to.
fn with_parts(types: &Map<String, Value>, names: BTreeSet<String>) -> BTreeSet<String> {
    let mut all = BTreeSet::new();
    let mut open: Vec<_> = names.into_iter().collect();
    while let Some(name) = open.pop() {
        let mut parts = BTreeSet::new();
        references(types.get(&name).unwrap_or(&Value::Null), &mut parts);
        if all.insert(name) {
            open.extend(parts);
        }
    }
    all
}

/// Drops the types of what was left out, but for those that something else refers to.
fn forget(document: &mut Value, unseen: BTreeSet<String>) {
    let Value::Object(mut types) = document["components"]["schemas"].take() else {
        return;
    };
    let unseen = with_parts(&types, unseen);
    let mut seen = BTreeSet::new();
    references(document, &mut seen);
    seen.extend(types.keys().filter(|name| !unseen.contains(*name)).cloned());
    let seen = with_parts(&types, seen);
    types.retain(|name, _| seen.contains(name));
    document["components"]["schemas"] = types.into();
}

/// One operation, in place.
fn describe(operation: &mut Value, access: Access, scheme: &str) {
    let Value::Object(fields) = operation else {
        return;
    };
    let security = match access {
        Access::Public => json!([]),
        _ => json!([{scheme: []}]),
    };
    fields.insert("security".into(), security);
    fields.remove("x-permissions");
    if let Access::Perm(permission) = access {
        fields.insert("x-permission".into(), permission.into());
    }
    if let Some(Value::Array(parameters)) = fields.get_mut("parameters") {
        parameters.retain(|p| p["$ref"] != "#/components/parameters/CsrfToken");
    }
    let Some(Value::Object(responses)) = fields.get_mut("responses") else {
        return;
    };
    responses.retain(|_, response| {
        let Some(Value::Array(codes)) = response.get("x-error-codes") else {
            return true;
        };
        // A key brings no cookie, and is never asked for a session.
        let codes: BTreeSet<_> = codes
            .iter()
            .filter_map(Value::as_str)
            .filter(|code| !matches!(*code, "csrf_failed" | "session_required"))
            .map(str::to_owned)
            .collect();
        let none = codes.is_empty();
        let schema = json!({"schema": error_schema(&codes)});
        response["content"] = json!({"application/json": schema});
        if let Value::Object(response) = response {
            response.remove("x-error-codes");
        }
        !none
    });
}

fn error_schema(codes: &BTreeSet<String>) -> Value {
    json!({
        "type": "object",
        "required": ["error"],
        "properties": {"error": {
            "type": "object",
            "required": ["code", "message"],
            "properties": {
                "code": {"type": "string", "enum": codes},
                "message": {"type": "string", "description": "In the language of Accept-Language"},
                "fields": {
                    "type": "object",
                    "additionalProperties": {"type": "array", "items": {"type": "string"}},
                    "description": "What is wrong with each field; not there when it is not about fields",
                },
                "details": {"type": "object", "additionalProperties": true},
            },
        }},
    })
}

/// Drops `"additionalProperties": false` everywhere.
fn open(schema: &mut Value) {
    match schema {
        Value::Array(items) => items.iter_mut().for_each(open),
        Value::Object(fields) => {
            if fields.get("additionalProperties") == Some(&Value::Bool(false)) {
                fields.remove("additionalProperties");
            }
            fields.values_mut().for_each(open);
        }
        _ => {}
    }
}
