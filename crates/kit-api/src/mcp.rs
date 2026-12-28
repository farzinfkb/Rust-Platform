//! The MCP tool catalog, generated from the route table. The MCP server itself
//! (JSON-RPC, auth, dispatch) lives in `app-server`; this module only decides **which routes are
//! tools** and what their input looks like, so the rule is next to the route flags it reads.

use schemars::generate::SchemaSettings;
use serde_json::{Map, Value, json};

use crate::access::Access;
use crate::paths::path_params;
use crate::route::{Api, Method, Route};

/// Words that keep a route out of the agent surface whatever its flags say: a route whose name or
/// path mentions one of them reveals, lists or handles secrets. Defense in depth next to
/// `.no_mcp()`: [`Api::mcp_tools`] leaves such a route out even when the flag was forgotten.
pub const DENIED_WORDS: &[&str] = &["reveal", "secret", "credential"];

/// True when the operation id or path contains a [`DENIED_WORDS`] entry (case-insensitive).
pub fn mcp_name_denied(operation_id: &str, path: &str) -> bool {
    let hay = format!("{operation_id} {path}").to_ascii_lowercase();
    DENIED_WORDS.iter().any(|w| hay.contains(w))
}

/// One route offered to agents as a tool.
#[derive(Debug, Clone)]
pub struct McpTool {
    /// The operation id (camelCase, unique).
    pub name: &'static str,
    /// What the tool does: the route's summary text, then method, path and required permission in
    /// brackets, plus a warning when it is dangerous.
    pub description: String,
    /// HTTP method of the route.
    pub method: Method,
    /// axum path syntax with `{param}` segments.
    pub path: &'static str,
    /// The one permission that gates the route; a token lists and calls the tool only with it.
    pub permission: &'static str,
    /// Needs `confirm: true` in the arguments.
    pub dangerous: bool,
    /// The route accepts `Idempotency-Key`, passed as `idempotency_key`.
    pub idempotent: bool,
    /// `idempotency_key` must be passed.
    pub idempotency_required: bool,
    /// The route requires the current ETag, passed as `if_match`.
    pub if_match: bool,
    /// `if_match` may be passed but is not required.
    pub if_match_optional: bool,
    /// The input has a `query` object.
    pub has_query: bool,
    /// The input has a `body` property.
    pub has_body: bool,
    /// `body` must be passed (the route has a body and it is not optional).
    pub body_required: bool,
    /// Names of the `{param}` segments in path order, without the `*` of a `{*rest}` segment;
    /// passed as strings in the `path` object.
    pub path_params: Vec<&'static str>,
    /// JSON Schema (2020-12, self-contained: definitions are under `$defs`).
    pub input_schema: Value,
}

impl<S: Clone + Send + Sync + 'static> Api<S> {
    /// The routes agents may call: MCP-enabled, gated by a named permission (a token is refused
    /// on signed-in-only routes and looks anonymous on public ones), not a stream, a CSV download,
    /// an HTML page or a redirect, and not named like a secret route. Routes that are `dangerous` are included
    /// and need `confirm: true`.
    pub fn mcp_tools(&self) -> Vec<McpTool> {
        let routes = self.routes.iter();
        #[cfg(feature = "operations")]
        let routes = routes.filter(|r| !self.is_operation(r.operation_id));
        routes.filter_map(tool).collect()
    }
}

/// How the description of a dangerous one ends.
pub(crate) const DANGEROUS: &str = " DANGEROUS: pass confirm=true to run it.";

fn tool<S>(r: &Route<S>) -> Option<McpTool> {
    let Access::Perm(permission) = r.access else {
        return None;
    };
    let page = r.html && r.response.is_none();
    if !r.mcp
        || r.stream
        || r.csv
        || page
        || r.status == 302
        || mcp_name_denied(r.operation_id, r.path)
    {
        return None;
    }
    let mut input = Input::of(r);
    if r.dangerous {
        input.properties.insert(
            "confirm".into(),
            json!({"const": true,
                   "description": "Must be true: this action deletes or changes data that cannot be restored"}),
        );
        input.required.push("confirm");
    }
    let mut description = format!(
        "{} [{} {}; needs {}]",
        r.summary,
        r.method.upper(),
        r.path,
        permission
    );
    if r.dangerous {
        description.push_str(DANGEROUS);
    }
    Some(McpTool {
        name: r.operation_id,
        description,
        method: r.method,
        path: r.path,
        permission,
        dangerous: r.dangerous,
        idempotent: r.idempotent || r.idempotency_required,
        idempotency_required: r.idempotency_required,
        if_match: r.if_match,
        if_match_optional: r.if_match_optional,
        has_query: r.query.is_some(),
        has_body: r.body.is_some(),
        body_required: r.body.is_some() && !r.body_optional,
        path_params: path_params(r.path),
        input_schema: input.schema(),
    })
}

/// The arguments of a tool that stands for a route: `{path, query, body, …}`.
pub(crate) struct Input {
    pub(crate) properties: Map<String, Value>,
    pub(crate) required: Vec<&'static str>,
    definitions: Map<String, Value>,
}

impl Input {
    pub(crate) fn schema(self) -> Value {
        let mut schema = json!({
            "type": "object",
            "properties": self.properties,
            "required": self.required,
            "additionalProperties": false,
        });
        if !self.definitions.is_empty() {
            schema["$defs"] = Value::Object(self.definitions);
        }
        schema
    }

    pub(crate) fn of<S>(r: &Route<S>) -> Self {
        let mut g = SchemaSettings::draft2020_12().into_generator();
        let params = path_params(r.path);
        let mut props = Map::new();
        let mut required = Vec::new();
        if !params.is_empty() {
            let p: Map<String, Value> = params
                .iter()
                .map(|n| ((*n).to_owned(), json!({"type": "string", "minLength": 1})))
                .collect();
            props.insert(
                "path".into(),
                json!({"type": "object", "properties": p, "required": params,
                   "additionalProperties": false}),
            );
            required.push("path");
        }
        if let Some(q) = r.query {
            let query = serde_json::to_value(q(&mut g)).unwrap_or_default();
            // The type itself is behind a reference.
            let named = query["$ref"]
                .as_str()
                .and_then(|r| g.definitions().get(r.rsplit('/').next()?));
            let needed = &named.unwrap_or(&query)["required"];
            if needed.as_array().is_some_and(|n| !n.is_empty()) {
                required.push("query");
            }
            props.insert("query".into(), query);
        }
        if let Some(b) = r.body {
            props.insert(
                "body".into(),
                serde_json::to_value(b(&mut g)).unwrap_or_default(),
            );
            if !r.body_optional {
                required.push("body");
            }
        }
        if r.if_match || r.if_match_optional {
            props.insert(
                "if_match".into(),
                json!({"type": "string", "description": "Current ETag of the item (If-Match)"}),
            );
            if r.if_match {
                required.push("if_match");
            }
        }
        if r.idempotent || r.idempotency_required {
            props.insert(
                "idempotency_key".into(),
                json!({"type": "string", "minLength": 1, "maxLength": 128,
                   "description": "Same key and arguments run once (Idempotency-Key)"}),
            );
            if r.idempotency_required {
                required.push("idempotency_key");
            }
        }
        Self {
            properties: props,
            required,
            definitions: g.take_definitions(true).into_iter().collect(),
        }
    }
}
