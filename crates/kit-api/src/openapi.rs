use std::collections::BTreeSet;

use percent_encoding::percent_decode_str;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::access::Access;
use crate::names;
use crate::paths::path_params;
use crate::route::{Api, Route};

/// Document-level information.
#[derive(Debug, Clone)]
pub struct ApiInfo {
    /// `info.title` of the OpenAPI document.
    pub title: &'static str,
    /// `info.version`: the version of the described API, not of the OpenAPI format.
    pub version: &'static str,
    /// `info.description` of the OpenAPI document.
    pub description: &'static str,
}

/// One action for the MCP server / agents, generated from the route table.
#[derive(Debug, Clone, Serialize)]
pub struct CatalogEntry {
    /// Unique id of the route ([`Route::operation_id`]).
    pub operation_id: &'static str,
    /// HTTP method in lower case.
    pub method: &'static str,
    /// Path in axum syntax, with `{param}` segments.
    pub path: &'static str,
    /// OpenAPI tag grouping the route.
    pub tag: &'static str,
    /// The whole doc text of the route, not the shortened OpenAPI `summary`.
    pub summary: &'static str,
    /// The permission the route names; `None` for public and signed-in-only routes, and for a
    /// route that accepts several ([`Access::AnyOf`]).
    pub permission: Option<&'static str>,
    /// The action is destructive and needs explicit confirmation.
    pub dangerous: bool,
    /// The route accepts `Idempotency-Key`.
    pub idempotent: bool,
    /// False for routes that return secrets; the MCP generator must skip them.
    pub mcp: bool,
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        410 => "Gone",
        412 => "Precondition Failed",
        413 => "Content Too Large",
        422 => "Unprocessable Entity",
        428 => "Precondition Required",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Response",
    }
}

impl<S: Clone + Send + Sync + 'static> Api<S> {
    /// All error codes any route declares, plus the ones the kit itself emits.
    pub fn error_codes(&self) -> BTreeSet<&'static str> {
        // The kits' own codes also come from outside the routes (the session layer, fallbacks), so
        // they are taken from the one list of them.
        let mut codes: BTreeSet<&'static str> = kit_http::i18n::KIT_MESSAGES
            .iter()
            .map(|m| m.code)
            .collect();
        for r in &self.routes {
            codes.extend(r.errors.iter().map(|e| e.code));
        }
        #[cfg(feature = "operations")]
        codes.extend(self.key_codes());
        codes
    }

    /// Every route as a [`CatalogEntry`], in registration order, including those hidden from MCP.
    pub fn catalog(&self) -> Vec<CatalogEntry> {
        self.routes
            .iter()
            .map(|r| CatalogEntry {
                operation_id: r.operation_id,
                method: r.method.lower(),
                path: r.path,
                tag: r.tag,
                summary: r.summary,
                permission: match r.access {
                    Access::Perm(p) => Some(p),
                    _ => None,
                },
                dangerous: r.dangerous,
                idempotent: self.is_idempotent(r),
                mcp: r.mcp,
            })
            .collect()
    }

    fn is_idempotent(&self, r: &Route<S>) -> bool {
        #[cfg(feature = "operations")]
        if self.takes_key(r.operation_id) {
            return true;
        }
        r.idempotent || r.idempotency_required
    }

    /// Fails when a [`Api::key_component`] names a component the document does not have, or when a type
    /// of a route is called `Error` or `ErrorCode`: the error envelope takes these names. Of [`Api::schema_names`] it tells
    /// what does not fit.
    pub fn validate_components(&self, info: &ApiInfo) -> Result<(), String> {
        let mut own = Self::generator();
        for r in &self.routes {
            operation(r, &mut own);
        }
        let own = own.take_definitions(true);
        if let Some(name) = ["Error", "ErrorCode"]
            .iter()
            .find(|n| own.contains_key(**n))
        {
            return Err(format!(
                "the component name {name} is taken by the error envelope"
            ));
        }
        // With the names of the Rust types.
        let (doc, taken) = self.document(info);
        if let Some(name) = taken.first() {
            return Err(format!(
                "direction_split: the name {name} is taken by another type"
            ));
        }
        let schemas = &doc["components"]["schemas"];
        self.names.check(schemas)?;
        for (name, _) in &self.overrides {
            if schemas.get(name).is_none() {
                return Err(format!("key_component: no component named {name}"));
            }
        }
        Ok(())
    }

    /// Schemas are made from what a type accepts, where a field with a default is optional. A type that
    /// only occurs in answers is described by what the server sends instead: a field is optional only
    /// when it can really be missing.
    ///
    /// `queries` are the schemas of the query types: the document has their fields as parameters and no
    /// reference to the type.
    fn require_what_is_sent(
        &self,
        paths: &Map<String, Value>,
        queries: &[Value],
        schemas: &mut Map<String, Value>,
    ) -> Sides {
        let mut sent = Self::settings().for_serialize().into_generator();
        for r in &self.routes {
            operation(r, &mut sent);
        }
        let sent = sent.take_definitions(true);
        let mut accepted = BTreeSet::new();
        for query in queries {
            collect_refs(query, schemas, &mut accepted);
        }
        for op in paths
            .values()
            .filter_map(Value::as_object)
            .flat_map(Map::values)
        {
            for input in [&op["requestBody"], &op["parameters"]] {
                collect_refs(input, schemas, &mut accepted);
            }
        }
        for (name, schema) in schemas.iter_mut() {
            if !accepted.contains(name)
                && let Some(as_sent) = sent.get(name)
            {
                copy_required(schema, as_sent);
            }
        }
        Sides { accepted, sent }
    }

    /// The OpenAPI 3.1 document.
    pub fn openapi(&self, info: &ApiInfo) -> Value {
        let (mut document, _) = self.document(info);
        self.names.rename(&mut document);
        document
    }

    /// The document with the names of the Rust types, and those that two types would need.
    fn document(&self, info: &ApiInfo) -> (Value, Vec<String>) {
        let mut generator = Self::generator();
        let mut paths: Map<String, Value> = Map::new();
        let mut perms: BTreeSet<&'static str> = BTreeSet::new();
        let mut queries: Vec<Value> = Vec::new();

        for r in &self.routes {
            perms.extend(r.access.permissions());
            queries.extend(r.query.map(|q| q(&mut generator).to_value()));
            #[cfg_attr(
                not(feature = "operations"),
                allow(unused_mut, reason = "only operations add to it")
            )]
            let mut op = operation(r, &mut generator);
            #[cfg(feature = "operations")]
            self.describe_key(r.operation_id, &mut op);
            // OpenAPI has no catch-all segment: `{*rest}` is documented as the parameter `rest`.
            let item = paths
                .entry(r.path.replace("{*", "{"))
                .or_insert_with(|| json!({}));
            item[r.method.lower()] = op;
        }

        if !self.example_texts.is_empty() {
            for item in paths.values_mut() {
                replace_in_examples(item, &self.example_texts, false);
            }
        }

        let mut schemas: Map<String, Value> =
            generator.take_definitions(true).into_iter().collect();
        let sides = self.require_what_is_sent(&paths, &queries, &mut schemas);
        let mut taken = Vec::new();
        if self.names.split {
            taken = names::split(&mut paths, &mut schemas, &sides);
        }
        // Keep the component's own keys (description, ...); replace only its value set.
        for (name, schema) in &self.overrides {
            if let Some(Value::Object(existing)) = schemas.get_mut(*name) {
                for k in ["oneOf", "anyOf", "const"] {
                    existing.remove(k);
                }
                if let Value::Object(new) = schema {
                    for (k, v) in new {
                        existing.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        let codes: Vec<&str> = self.error_codes().into_iter().collect();
        schemas.insert("ErrorCode".into(), json!({"type": "string", "enum": codes}));
        schemas.insert(
            "Error".into(),
            json!({
                "type": "object",
                "required": ["error"],
                "properties": {"error": {
                    "type": "object",
                    "required": ["code", "message"],
                    "properties": {
                        "code": {"$ref": "#/components/schemas/ErrorCode"},
                        "message": {"type": "string", "description": "Localized by Accept-Language (fa, ar, en)"},
                        "fields": {"type": "object", "additionalProperties": {"type": "array", "items": {"type": "string"}}},
                        "details": {"type": "object", "additionalProperties": true, "description": "Optional machine-readable extra data for some errors (e.g. ids that caused it)"}
                    }
                }}
            }),
        );

        let document = json!({
            "openapi": "3.1.0",
            "info": {"title": info.title, "version": info.version, "description": info.description},
            "paths": paths,
            "components": {
                "schemas": schemas,
                "parameters": {
                    "CsrfToken": {"name": "X-CSRFToken", "in": "header", "required": true, "schema": {"type": "string"},
                                  "description": "Value of the csrftoken cookie (session-cookie callers only)"},
                    "IfMatch": {"name": "If-Match", "in": "header", "required": true, "schema": {"type": "string"}},
                    "IfMatchOptional": {"name": "If-Match", "in": "header", "required": false, "schema": {"type": "string"},
                                        "description": "Current ETag of the item; when sent and stale the change is refused with 412"},
                    "IdempotencyKey": {"name": "Idempotency-Key", "in": "header", "required": false, "schema": {"type": "string", "maxLength": 128}},
                    "IdempotencyKeyRequired": {"name": "Idempotency-Key", "in": "header", "required": true, "schema": {"type": "string", "minLength": 1, "maxLength": 128},
                                               "description": "Required: the same key and body run once; a missing key is 422 validation_failed (field_required on Idempotency-Key)"},
                    "IfNoneMatch": {"name": "If-None-Match", "in": "header", "required": false, "schema": {"type": "string"},
                                    "description": "ETag from an earlier answer; unchanged content is 304 Not Modified with no body"},
                    "AcceptLanguage": {"name": "Accept-Language", "in": "header", "required": false, "schema": {"type": "string", "enum": ["fa", "ar", "en"]}}
                },
                "securitySchemes": {
                    "session": {"type": "apiKey", "in": "cookie", "name": "sessionid"},
                    "bearer": {"type": "http", "scheme": "bearer"}
                }
            },
            "x-permissions": perms,
        });
        (document, taken)
    }
}

/// Which way the types of the document go.
pub(crate) struct Sides {
    /// The components that requests refer to.
    pub(crate) accepted: BTreeSet<String>,
    /// All of them, as the server sends them.
    pub(crate) sent: Map<String, Value>,
}

/// An answer with the error envelope.
pub(crate) fn error_response(status: u16) -> Value {
    json!({
        "description": reason(status),
        "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Error"}}}
    })
}

/// What a `$ref` to a component starts with.
pub(crate) const COMPONENT_PREFIX: &str = "#/components/schemas/";

/// Adds the components `v` refers to, and those they refer to.
pub(crate) fn collect_refs(v: &Value, schemas: &Map<String, Value>, found: &mut BTreeSet<String>) {
    match v {
        Value::Array(a) => a.iter().for_each(|x| collect_refs(x, schemas, found)),
        Value::Object(o) => {
            let name = o
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|r| r.strip_prefix(COMPONENT_PREFIX))
                // It can go on to a part of the component.
                .and_then(|r| r.split('/').next())
                .map(|r| percent_decode_str(r).decode_utf8_lossy());
            if let Some(name) = name
                && found.insert(name.to_string())
                && let Some(schema) = schemas.get(&*name)
            {
                collect_refs(schema, schemas, found);
            }
            o.values().for_each(|x| collect_refs(x, schemas, found));
        }
        _ => {}
    }
}

/// Takes over the `required` lists of `from` wherever both schemas have the same properties.
pub(crate) fn copy_required(to: &mut Value, from: &Value) {
    match (to, from) {
        (Value::Array(to), Value::Array(from)) if to.len() == from.len() => {
            to.iter_mut()
                .zip(from)
                .for_each(|(t, f)| copy_required(t, f));
        }
        (Value::Object(to), Value::Object(from)) => {
            let same = match (properties(to), properties(from)) {
                (Some(a), Some(b)) => a.len() == b.len() && a.keys().all(|k| b.contains_key(k)),
                _ => false,
            };
            if same {
                match from.get("required") {
                    Some(r) => to.insert("required".into(), r.clone()),
                    None => to.remove("required"),
                };
            }
            for (key, t) in to.iter_mut() {
                if let Some(f) = from.get(key) {
                    copy_required(t, f);
                }
            }
        }
        _ => {}
    }
}

fn properties(schema: &Map<String, Value>) -> Option<&Map<String, Value>> {
    schema.get("properties").and_then(Value::as_object)
}

/// Replaces whole string values inside `example` objects.
fn replace_in_examples(v: &mut Value, texts: &[(&str, &str)], inside: bool) {
    match v {
        Value::String(s) if inside => {
            if let Some((_, to)) = texts.iter().find(|(from, _)| *from == s.as_str()) {
                *s = (*to).to_string();
            }
        }
        Value::Array(a) => a
            .iter_mut()
            .for_each(|x| replace_in_examples(x, texts, inside)),
        Value::Object(o) => {
            for (k, x) in o.iter_mut() {
                replace_in_examples(x, texts, inside || k == "example" || k == "examples");
            }
        }
        _ => {}
    }
}

/// The error responses: the declared ones and those the route's settings imply.
fn add_errors<S>(r: &Route<S>, responses: &mut Map<String, Value>) {
    let mut statuses: Vec<u16> = r.errors.iter().map(|e| e.status).collect();
    match r.access {
        Access::Public => {}
        // 403: an API token on a signed-in-only route, or a missing permission.
        Access::Authenticated | Access::Perm(_) | Access::AnyOf(_) => statuses.extend([401, 403]),
    }
    if r.body.is_some() {
        statuses.push(413);
    }
    // A query that cannot be read is refused like a body, a malformed Idempotency-Key even where the
    // header is optional.
    let validates = r.body.is_some() || r.query.is_some() || r.idempotent || r.idempotency_required;
    if validates {
        statuses.push(422);
    }
    if r.needs_csrf() {
        statuses.push(403);
    }
    if r.if_match {
        statuses.extend([412, 428]);
    } else if r.if_match_optional {
        statuses.push(412);
    }
    statuses.sort_unstable();
    statuses.dedup();
    for st in statuses {
        let mut codes: Vec<&str> = r
            .errors
            .iter()
            .filter(|e| e.status == st)
            .map(|e| e.code)
            .collect();
        match st {
            401 if r.access != Access::Public => codes.push("not_authenticated"),
            403 if matches!(r.access, Access::Perm(_) | Access::AnyOf(_)) => {
                codes.push("permission_denied");
            }
            403 if r.access == Access::Authenticated => codes.push("session_required"),
            _ => {}
        }
        if st == 403 && r.needs_csrf() {
            codes.push("csrf_failed");
        }
        if st == 413 && r.body.is_some() {
            codes.push("payload_too_large");
        }
        if st == 422 && validates {
            codes.push("validation_failed");
        }
        if st == 412 && (r.if_match || r.if_match_optional) {
            codes.push("precondition_failed");
        }
        if st == 428 && r.if_match {
            codes.push("precondition_required");
        }
        let mut seen = BTreeSet::new();
        codes.retain(|c| seen.insert(*c));
        // A page has no code; what the layers around the handler refuse is JSON all the same.
        if r.html && r.response.is_none() && r.errors.iter().any(|e| e.status == st) {
            let page = json!({"text/html": {"schema": {"type": "string"}}});
            let resp = json!({"description": reason(st), "content": page});
            responses.insert(st.to_string(), resp);
            continue;
        }
        let mut resp = error_response(st);
        if !codes.is_empty() {
            resp["x-error-codes"] = json!(codes);
        }
        responses.insert(st.to_string(), resp);
    }
}

fn operation<S>(r: &Route<S>, g: &mut schemars::SchemaGenerator) -> Value {
    let mut params: Vec<Value> = path_params(r.path)
        .into_iter()
        .map(|n| json!({"name": n, "in": "path", "required": true, "schema": {"type": "string"}}))
        .collect();
    if let Some(q) = r.query {
        // query structs are inlined into individual parameters
        let s = serde_json::to_value(q(g)).unwrap_or_default();
        let s = resolve(&s, g);
        let required: Vec<String> = s["required"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(props) = s["properties"].as_object() {
            for (name, schema) in props {
                params.push(json!({"name": name, "in": "query", "required": required.contains(name), "schema": schema}));
            }
        }
    }
    params.push(json!({"$ref": "#/components/parameters/AcceptLanguage"}));
    if r.needs_csrf() {
        params.push(json!({"$ref": "#/components/parameters/CsrfToken"}));
    }
    if r.if_match {
        params.push(json!({"$ref": "#/components/parameters/IfMatch"}));
    } else if r.if_match_optional {
        params.push(json!({"$ref": "#/components/parameters/IfMatchOptional"}));
    }
    if r.idempotency_required {
        params.push(json!({"$ref": "#/components/parameters/IdempotencyKeyRequired"}));
    } else if r.idempotent {
        params.push(json!({"$ref": "#/components/parameters/IdempotencyKey"}));
    }
    if r.conditional_get {
        params.push(json!({"$ref": "#/components/parameters/IfNoneMatch"}));
    }

    let mut responses = Map::new();
    let mut ok = json!({"description": reason(r.status)});
    if let Some(resp) = r.response
        && r.stream
    {
        let mut media = json!({"schema": resp(g)});
        if let Some(ex) = r.example {
            media["example"] = ex();
        }
        ok["description"] = json!(
            "Server-sent events (text/event-stream): each event has `event: <type>` and a `data:` line with the JSON schema shown"
        );
        ok["content"] = json!({"text/event-stream": media});
    } else if let Some(resp) = r.response
        && r.csv
    {
        let mut media = json!({"schema": resp(g)});
        if let Some(ex) = r.example {
            media["example"] = ex();
        }
        ok["description"] =
            json!("A CSV file (text/csv; UTF-8 with a byte-order mark, CRLF lines)");
        ok["content"] = json!({"text/csv": media});
    } else if let Some(resp) = r.response {
        let mut media = json!({"schema": resp(g)});
        if let Some(ex) = r.example {
            media["example"] = ex();
        }
        ok["content"] = json!({"application/json": media});
    }
    if r.html {
        ok["content"]["text/html"] = json!({"schema": {"type": "string"}});
    }
    if r.conditional_get {
        ok["headers"] = json!({"ETag": {"description": "Send back as If-None-Match", "schema": {"type": "string"}}});
    }
    responses.insert(r.status.to_string(), ok);
    if r.conditional_get {
        responses.insert("304".into(), json!({"description": reason(304)}));
    }

    add_errors(r, &mut responses);

    let (summary, split) = split_doc(r.summary);
    let description = r.description.map(str::to_owned).or(split);
    let mut op = json!({
        "operationId": r.operation_id,
        "tags": [r.tag],
        "summary": summary,
        "parameters": params,
        "responses": responses,
        "security": match r.access {
            Access::Public => json!([]),
            // The access layer refuses API tokens here (403 `session_required`).
            Access::Authenticated => json!([{"session": []}]),
            Access::Perm(_) | Access::AnyOf(_) => json!([{"session": []}, {"bearer": []}]),
        },
    });
    if let Some(d) = description {
        op["description"] = json!(d);
    }
    if let Some(b) = r.body {
        op["requestBody"] = json!({"required": !r.body_optional, "content": {"application/json": {"schema": b(g)}}});
    }
    match r.access {
        Access::Perm(p) => op["x-permissions"] = json!([p]),
        // Its own key: a reader of `x-permissions` takes every name there as required.
        Access::AnyOf(any) => op["x-permissions-any"] = json!(any),
        Access::Public | Access::Authenticated => {}
    }
    if !r.mcp {
        op["x-mcp"] = json!(false);
    }
    if r.dangerous {
        op["x-dangerous"] = json!(true);
    }
    op
}

/// Longest `summary`, in characters; longer clauses are cut on a word boundary with `…`.
const SUMMARY_MAX: usize = 80;

/// Whether the text before a `. ` ends in an abbreviation, so the dot does not end the sentence.
fn ends_in_abbreviation(before: &str) -> bool {
    let word = before
        .rsplit(|c: char| c.is_whitespace() || c == '(')
        .next()
        .unwrap_or_default();
    ["e.g", "i.e", "etc", "vs", "cf", "approx"]
        .iter()
        .any(|a| word.eq_ignore_ascii_case(a))
}

/// Splits a route's doc text into an OpenAPI `summary` (its first sentence or clause, short) and a
/// `description` (the whole text, only when it says more than the summary).
pub(crate) fn split_doc(text: &str) -> (String, Option<String>) {
    let text = text.trim();
    let cut = [". ", "; ", ": "]
        .iter()
        .filter_map(|sep| {
            text.match_indices(sep)
                .map(|(i, _)| i)
                .find(|&i| *sep != ". " || !ends_in_abbreviation(&text[..i]))
        })
        .min()
        .unwrap_or(text.len());
    let mut summary = text[..cut].trim_end_matches('.').trim_end().to_owned();
    if summary.chars().count() > SUMMARY_MAX {
        let limit = summary
            .char_indices()
            .nth(SUMMARY_MAX - 1)
            .map_or(summary.len(), |(i, _)| i);
        let end = summary[..limit]
            .rfind(' ')
            .filter(|&i| i > 0)
            .unwrap_or(limit);
        summary = format!("{}…", summary[..end].trim_end_matches([',', ' ']));
    }
    let more = text.trim_end_matches('.') != summary;
    (summary, more.then(|| text.to_owned()))
}

/// Follows a top-level `$ref` into the generator's definitions (for inlining query params).
fn resolve(s: &Value, g: &schemars::SchemaGenerator) -> Value {
    if let Some(r) = s.get("$ref").and_then(Value::as_str)
        && let Some(name) = r.rsplit('/').next()
        && let Some(def) = g.definitions().get(name)
    {
        return def.clone();
    }
    s.clone()
}

#[cfg(test)]
mod split_tests {
    use super::split_doc;

    #[test]
    fn short_text_is_only_a_summary() {
        assert_eq!(split_doc("List users."), ("List users".into(), None));
        assert_eq!(split_doc("List users"), ("List users".into(), None));
    }

    #[test]
    fn first_clause_becomes_the_summary() {
        let t = "Send a notice to chosen users. Unknown ids are skipped";
        assert_eq!(
            split_doc(t),
            ("Send a notice to chosen users".into(), Some(t.into()))
        );
        let t = "Rotate the key; old links stop working";
        assert_eq!(split_doc(t).0, "Rotate the key");
        let t = "Export: a CSV of every order";
        assert_eq!(split_doc(t).0, "Export");
    }

    #[test]
    fn an_abbreviation_does_not_end_the_summary() {
        let t = "Filter by state, e.g. paid orders (i.e. settled). Newest first";
        assert_eq!(
            split_doc(t),
            (
                "Filter by state, e.g. paid orders (i.e. settled)".into(),
                Some(t.into())
            )
        );
        assert_eq!(
            split_doc("Rotate every key. Old ones stop").0,
            "Rotate every key"
        );
    }

    #[test]
    fn long_clause_is_cut_on_a_word() {
        let t = "word ".repeat(30);
        let (s, d) = split_doc(&t);
        assert!(s.chars().count() <= 80, "{s}");
        assert!(s.ends_with("word…"));
        assert!(d.is_some());
    }
}
