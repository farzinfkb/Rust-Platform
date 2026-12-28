//! Tools for agents out of the same table as the routes.
//!
//! A tool is a request to the handler of its operation, made inside the process. So it has the permission, the limits, the
//! idempotency and the errors of the route, and no logic of its own.

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderName, Request, header};
use axum::response::Response;
use axum::routing::MethodRouter;
use kit_http::{ApiError, ErrorBody};
use kit_idempotency::Owner;
use kit_mcp::{CallCx, Confirm, Mirror, RouteAccess, ToolHost, ToolRate, ToolSpec, WriteHints};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tower::ServiceExt as _;

use crate::access::{Access, Principal};
use crate::mcp::{DANGEROUS, Input, McpTool, mcp_name_denied};
use crate::operation::{Idem, OnOperation, RefusedBeforeWork, Spec};
use crate::paths::{literal, parameter, path_params};
use crate::route::{Api, Method, Route, guarded};

/// Everything but the unreserved characters of a URI.
const ESCAPED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// The request that a tool with arguments of its own makes. See [`McpBinding::flat`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolRequest {
    /// The path parameters.
    pub path: Map<String, Value>,
    /// The query: texts, numbers and booleans. Those that are null are left out.
    pub query: Map<String, Value>,
    /// The body. Without one the request is sent empty.
    pub body: Option<Value>,
    /// The `Idempotency-Key`. Without it, a call that needed a confirm has its token as the key.
    pub idempotency_key: Option<String>,
    /// The `If-Match`.
    pub if_match: Option<String>,
}

type ToRequest = Arc<dyn Fn(&Value) -> Result<ToolRequest, ApiError> + Send + Sync>;

/// Arguments that are not those of the route.
#[derive(Clone)]
struct Flat {
    schema: fn() -> Value,
    to_request: ToRequest,
}

/// The tool of an operation.
#[derive(Clone)]
#[must_use]
pub struct McpBinding {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    write: Option<WriteHints>,
    confirm: Confirm,
    at_once: bool,
    mirrors: Vec<Mirror>,
    rate: Option<ToolRate>,
    flat: Option<Flat>,
    pinned: Option<fn() -> Value>,
    kept: Option<fn(&Value) -> Value>,
}

impl fmt::Debug for McpBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("McpBinding").field(&self.name).finish()
    }
}

impl McpBinding {
    /// A tool that changes nothing. Its arguments are `{path, query, body, if_match, idempotency_key}`, as far as the operation has
    /// them.
    pub const fn new(name: &'static str, title: &'static str, description: &'static str) -> Self {
        Self {
            name,
            title,
            description,
            write: None,
            confirm: Confirm::Never,
            at_once: false,
            mirrors: Vec::new(),
            rate: None,
            flat: None,
            pinned: None,
            kept: None,
        }
    }

    /// It changes something. See [`ToolSpec::writes`].
    pub const fn writes(mut self, hints: WriteHints) -> Self {
        self.write = Some(hints);
        self
    }

    /// When it shows a preview first, which is that of [`Operation::preview`](crate::Operation::preview).
    pub const fn confirm(mut self, confirm: Confirm) -> Self {
        self.confirm = confirm;
        self
    }

    /// It takes something away and still asks for no confirm, because little is lost: a mark, or what can be put back.
    /// Without this word [`Api::validate`] refuses such a tool.
    pub const fn at_once(mut self) -> Self {
        self.at_once = true;
        self
    }

    pub(crate) const fn name(&self) -> &'static str {
        self.name
    }

    /// Whether what it does deserves a warning.
    pub(crate) const fn is_dangerous(&self) -> bool {
        !matches!(self.confirm, Confirm::Never)
            || matches!(self.write, Some(hints) if hints.destructive)
    }

    /// Another route that gives the same. The one of the operation itself needs no word.
    pub fn mirrors(mut self, mirror: Mirror) -> Self {
        self.mirrors.push(mirror);
        self
    }

    /// Limits how often a key may call it, next to the rate class of the operation.
    pub const fn rate(mut self, rate: ToolRate) -> Self {
        self.rate = Some(rate);
        self
    }

    /// Gives it arguments of its own. An operation that keeps only a part of its arguments needs
    /// [`keep_args`](Self::keep_args) here too.
    pub fn flat<T: DeserializeOwned + JsonSchema>(
        mut self,
        to_request: impl Fn(T) -> Result<ToolRequest, ApiError> + Send + Sync + 'static,
    ) -> Self {
        self.flat = Some(Flat {
            schema: input_schema::<T>,
            to_request: Arc::new(move |args| to_request(kit_mcp::arguments(args)?)),
        });
        self
    }

    /// Describes the arguments with this schema instead of the one of their types, for clients that rely on its wording.
    /// Compare the two in a test.
    pub const fn pinned(mut self, schema: fn() -> Value) -> Self {
        self.pinned = Some(schema);
        self
    }

    /// As [`ToolSpec::keep_args`]. Without it, what the operation keeps.
    pub const fn keep_args(mut self, kept: fn(&Value) -> Value) -> Self {
        self.kept = Some(kept);
        self
    }

    /// What does not fit between the tool and its operation.
    pub(crate) fn problem(&self, spec: &Spec, has_preview: bool) -> Option<&'static str> {
        let reads = self.write.is_none();
        let asks = !matches!(self.confirm, Confirm::Never);
        if !matches!(spec.access, Access::Perm(_)) {
            Some("a tool needs an operation with one permission")
        } else if mcp_name_denied(spec.id, spec.rest.unwrap_or_default())
            || mcp_name_denied(self.name, "")
        {
            Some("by its name it handles secrets, which no tool does")
        } else if asks && !has_preview {
            Some("its tool asks for a confirm and has no preview")
        } else if !asks && has_preview {
            Some("it has a preview and its tool asks for no confirm")
        } else if reads && asks {
            Some("its tool asks for a confirm and changes nothing")
        } else if reads
            && (spec.idem != Idem::None
                || matches!(spec.method, Method::Put | Method::Patch | Method::Delete))
        {
            Some("it changes something and its tool does not say so")
        } else if !reads && spec.method == Method::Get {
            Some("its tool changes something and its route is a GET")
        } else if !asks && !self.at_once && (self.is_dangerous() || spec.method == Method::Delete) {
            Some("its tool takes something away and asks for no confirm")
        } else if self.flat.is_some() && spec.kept.is_some() && self.kept.is_none() {
            Some("its tool has arguments of its own and does not say which are kept")
        } else {
            None
        }
    }
}

fn input_schema<T: JsonSchema>() -> Value {
    let generator = SchemaSettings::draft2020_12().into_generator();
    let mut schema = generator.into_root_schema_for::<T>().to_value();
    if let Value::Object(fields) = &mut schema {
        fields.remove("$schema");
        fields.remove("title");
    }
    schema
}

/// How to reach the handler behind a tool.
struct Target {
    router: Router,
    method: Method,
    path: &'static str,
    preview: Preview,
    params: Vec<&'static str>,
    has_query: bool,
    has_body: bool,
    has_version: bool,
    has_key: bool,
    idem: Idem,
    to_request: Option<ToRequest>,
}

enum Preview {
    None,
    /// Its handler is there.
    At(Router),
    /// Says what would be asked for.
    Generic,
}

/// Runs tools: a [`ToolHost`] for [`kit_mcp::McpServer`].
#[derive(Default)]
pub struct RouteTools {
    tools: Vec<ToolSpec>,
    targets: HashMap<&'static str, Target>,
}

impl fmt::Debug for RouteTools {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RouteTools")
            .field("tools", &self.tools.len())
            .finish_non_exhaustive()
    }
}

impl<S: Clone + Send + Sync + 'static> Api<S> {
    /// The tools of the operations. Check them at startup:
    /// [`check_tool_routes`](kit_mcp::check_tool_routes) with [`ToolHost::tools`] and the routes of [`Api::inventory`].
    ///
    /// They reach the handlers behind their access checks and none of the layers that the application puts around
    /// [`Api::router`]. Give them those that belong to the work with [`RouteTools::layered`].
    ///
    /// An answer with an `ETag` has it as the field `etag` too. That of a version, as from
    /// [`OperationCx::version`](crate::OperationCx::version) and [`with_etag`](kit_http::etag::with_etag), is what
    /// `if_match` of another tool asks for.
    ///
    /// A call that the [`RateLimiter`](crate::RateLimiter) of the rules refuses keeps its confirm token. Any other error, a
    /// 429 of the work or of a layer too, may come after a change, and the call needs a new preview. With an
    /// [`Idem`] the same call can go on instead, for its token is its key and the change is made once.
    ///
    /// A layer or a handler that passes on the refusal of another operation, after a change of its own, has to make a new
    /// answer of it.
    ///
    /// # Panics
    ///
    /// When axum refuses a path. [`Api::validate`] reports that as an error.
    pub fn operation_tools(&self, state: &S) -> RouteTools {
        let mut all = RouteTools::default();
        for operation in &self.operations {
            let route = &operation.route;
            let (Some(tool), Access::Perm(permission)) = (&operation.tool, route.access) else {
                continue;
            };
            let preview = operation.preview.as_ref();
            let preview = preview.map_or(Preview::None, |handler| {
                Preview::At(alone(route, handler, state))
            });
            let schema = match (tool.pinned, &tool.flat) {
                (Some(pinned), _) => pinned(),
                (None, Some(flat)) => (flat.schema)(),
                (None, None) => nested(operation.idem, tool.confirm, Input::of(route)),
            };
            let access = kit_mcp::Access::Permission(permission);
            let mut spec = ToolSpec::new(tool.name, tool.title, tool.description, access, schema)
                .confirm(tool.confirm);
            spec.write = tool.write;
            spec.rate = tool.rate;
            spec.kept_args = tool.kept.or(operation.kept);
            spec.mirrors.clone_from(&tool.mirrors);
            if operation.rest {
                spec = spec.mirrors(route.method.upper(), route.path);
            }
            all.add(
                spec,
                Target {
                    router: alone(route, &route.handler, state),
                    method: route.method,
                    path: route.path,
                    preview,
                    params: path_params(route.path),
                    has_query: route.query.is_some(),
                    has_body: route.body.is_some(),
                    has_version: route.if_match || route.if_match_optional,
                    has_key: operation.idem != Idem::None,
                    idem: operation.idem,
                    to_request: tool.flat.as_ref().map(|flat| Arc::clone(&flat.to_request)),
                },
            );
        }
        all
    }

    /// The tools of [`Api::mcp_tools`]. A dangerous one shows what it was asked for before it runs. As for those of
    /// [`Api::operation_tools`], layers are given with [`RouteTools::layered`].
    ///
    /// # Panics
    ///
    /// When axum refuses a path. [`Api::validate`] reports that as an error.
    pub fn catalog_tools(&self, state: &S) -> RouteTools {
        let mut all = RouteTools::default();
        for tool in self.mcp_tools() {
            let mut routes = self.routes.iter();
            if let Some(route) = routes.find(|r| r.operation_id == tool.name) {
                all.add_route(tool, alone(route, &route.handler, state));
            }
        }
        all
    }
}

/// A router with this one route. In that of the application a value of a parameter could be the name of another route:
/// `/items/{id}` with the id `export`.
fn alone<S: Clone + Send + Sync + 'static>(
    route: &Route<S>,
    handler: &MethodRouter<S>,
    state: &S,
) -> Router {
    let router = Router::new().route(route.path, guarded(route.access, handler));
    router.with_state(state.clone())
}

/// The arguments of the route, with the key as the operation takes it.
fn nested(idem: Idem, confirm: Confirm, mut input: Input) -> Value {
    if idem != Idem::None {
        let key = json!({
            "type": "string",
            "minLength": 1,
            "maxLength": kit_idempotency::core::MAX_KEY,
            "description": "The same key and arguments run once (Idempotency-Key)",
        });
        input.properties.insert("idempotency_key".into(), key);
        // Where every call has a confirm, its token can be the key.
        if idem == Idem::Required && !matches!(confirm, Confirm::Always) {
            input.required.push("idempotency_key");
        }
    }
    input.schema()
}

impl RouteTools {
    /// Puts layers around the handler of each tool, as the application does around its router: `layers` gets a router with
    /// the one route of the tool, at its path. Leave out what asks who calls, for the server of the tools did that and put
    /// the [`Principal`] and the [`Owner`] into the request.
    #[must_use]
    pub fn layered(mut self, layers: impl Fn(Router) -> Router) -> Self {
        for target in self.targets.values_mut() {
            target.router = layers(std::mem::take(&mut target.router));
            if let Preview::At(router) = &mut target.preview {
                *router = layers(std::mem::take(router));
            }
        }
        self
    }

    fn add_route(&mut self, tool: McpTool, router: Router) {
        let mut schema = tool.input_schema;
        if let Value::Object(properties) = &mut schema["properties"] {
            properties.remove("confirm");
        }
        if let Value::Array(required) = &mut schema["required"] {
            required.retain(|name| name != "confirm");
        }
        let access = kit_mcp::Access::Permission(tool.permission);
        // The server says itself how its confirm goes.
        let description = tool.description.strip_suffix(DANGEROUS);
        let description = description.unwrap_or(&tool.description).to_owned();
        let mut spec = ToolSpec::new(tool.name, tool.name, description, access, schema)
            .mirrors(tool.method.upper(), tool.path);
        if tool.method != Method::Get || tool.dangerous {
            spec = spec.writes(WriteHints {
                destructive: tool.dangerous,
                idempotent: tool.method == Method::Put,
                open_world: false,
            });
        }
        if tool.dangerous {
            spec = spec.confirm(Confirm::Always);
        }
        let target = Target {
            router,
            method: tool.method,
            path: tool.path,
            preview: if tool.dangerous {
                Preview::Generic
            } else {
                Preview::None
            },
            params: tool.path_params,
            has_query: tool.has_query,
            has_body: tool.has_body,
            has_version: tool.if_match || tool.if_match_optional,
            has_key: tool.idempotent,
            // Such a route keeps its keys itself, or does not: a lost answer cannot be asked for again.
            idem: Idem::None,
            to_request: None,
        };
        self.add(spec, target);
    }

    /// These and the others. [`check_tool_routes`](kit_mcp::check_tool_routes) finds a name that both have.
    #[must_use]
    pub fn join(mut self, others: Self) -> Self {
        self.tools.extend(others.tools);
        self.targets.extend(others.targets);
        self
    }

    fn add(&mut self, spec: ToolSpec, target: Target) {
        self.targets.insert(spec.name, target);
        self.tools.push(spec);
    }

    fn target(&self, tool: &ToolSpec) -> Result<&Target, ApiError> {
        self.targets.get(tool.name).ok_or_else(ApiError::not_found)
    }
}

/// The access of a route in the words of [`check_tool_routes`](kit_mcp::check_tool_routes).
impl<'a> From<&'a crate::RouteEntry> for RouteAccess<'a> {
    fn from(route: &'a crate::RouteEntry) -> Self {
        Self {
            method: route.method,
            path: route.path,
            access: &route.access,
        }
    }
}

fn invalid(field: impl Into<String>) -> ApiError {
    ApiError::validation().field(field, "field_invalid")
}

impl Target {
    /// Reads the arguments of a call.
    fn request(&self, args: &Value) -> Result<ToolRequest, ApiError> {
        if let Some(to_request) = &self.to_request {
            return to_request(args);
        }
        let Value::Object(args) = args else {
            return Err(invalid("arguments"));
        };
        let mut request = ToolRequest::default();
        for (name, value) in args {
            match name.as_str() {
                "path" => request.path = object(name, value)?,
                "query" if self.has_query => request.query = object(name, value)?,
                "body" if self.has_body => request.body = Some(value.clone()),
                "idempotency_key" if self.has_key => request.idempotency_key = text(name, value)?,
                "if_match" if self.has_version => request.if_match = text(name, value)?,
                _ => return Err(invalid(name)),
            }
        }
        Ok(request)
    }

    /// The path with the parameters in it, and the query.
    fn uri(&self, request: &ToolRequest) -> Result<String, ApiError> {
        if let Some(name) = request
            .path
            .keys()
            .find(|n| !self.params.contains(&n.as_str()))
        {
            return Err(invalid(format!("path.{name}")));
        }
        let mut uri = String::new();
        for segment in self.path.split('/').skip(1) {
            uri.push('/');
            let Some((before, name)) = parameter(segment) else {
                uri.push_str(&literal(segment));
                continue;
            };
            uri.push_str(&literal(before));
            let (name, parts) = match name.strip_prefix('*') {
                Some(name) => (name, true),
                None => (name, false),
            };
            let field = || format!("path.{name}");
            let value = request.path.get(name).and_then(scalar);
            let value = value
                .filter(|v| !v.is_empty())
                .ok_or_else(|| invalid(field()))?;
            // Clients and proxies take these for steps in the path.
            if value.split('/').any(|part| part == "." || part == "..") {
                return Err(invalid(field()));
            }
            if parts {
                let encoded: Vec<_> = value.split('/').map(escape).collect();
                uri.push_str(&encoded.join("/"));
            } else {
                uri.push_str(&escape(&value));
            }
        }
        let mut before = '?';
        for (name, value) in request.query.iter().filter(|(_, v)| !v.is_null()) {
            let value = scalar(value).ok_or_else(|| invalid(format!("query.{name}")))?;
            let _ = write!(uri, "{before}{}={}", escape(name), escape(&value));
            before = '&';
        }
        Ok(uri)
    }

    async fn send(&self, cx: &CallCx, router: &Router, args: &Value) -> Result<Value, ApiError> {
        let request = self.request(args)?;
        let uri = self.uri(&request)?;
        let given = request.idempotency_key.as_deref();
        let key = given.or(cx
            .confirm_token
            .as_deref()
            .filter(|_| self.idem != Idem::None));
        let mut http = Request::builder().method(self.method.upper()).uri(uri);
        if let Some(key) = key {
            let name = HeaderName::from_static("idempotency-key");
            http = http.header(name, key);
        }
        if let Some(tag) = &request.if_match {
            http = http.header(header::IF_MATCH, tag);
        }
        let mut body = Body::empty();
        if self.has_body {
            http = http.header(header::CONTENT_TYPE, "application/json");
        }
        if let Some(sent) = request.body.filter(|_| self.has_body) {
            body = Body::from(sent.to_string());
        }
        // A key or a tag that no header can have.
        let mut http = http.body(body).map_err(|_| invalid("arguments"))?;
        http.extensions_mut().insert(Principal {
            user_id: Some(cx.caller.actor.to_string()),
            permissions: cx.caller.permissions.as_ref().clone(),
            via_token: true,
        });
        http.extensions_mut().insert(Owner {
            scope: cx.caller.workspace,
            id: cx.caller.key,
        });
        let record = cx.clone();
        http.extensions_mut().insert(OnOperation::new(move |done| {
            if let Some(before) = &done.before {
                record.before(before.clone());
            }
            if let Some(id) = &done.target_id {
                record.target(id);
            }
        }));
        let answer = router.clone().oneshot(http).await;
        let answer = answer.unwrap_or_else(|never| match never {});
        if answer.extensions().get::<RefusedBeforeWork>().is_some() {
            cx.refused_before_work();
        } else {
            cx.work_began();
        }
        read(answer).await
    }
}

/// The answer of a handler, or its error as it was.
async fn read(response: Response) -> Result<Value, ApiError> {
    let status = response.status();
    if let Some(error) = response.extensions().get::<ErrorBody>() {
        let wait = response.headers().get(header::RETRY_AFTER);
        let mut told = ApiError::new(status, error.code, error.message.clone());
        told.fields.clone_from(&error.fields);
        told.details.clone_from(&error.details);
        told.retry_after = wait.and_then(|v| v.to_str().ok()?.parse().ok());
        return Err(told);
    }
    if !status.is_success() {
        return Err(ApiError::logged(
            "tool",
            format!("the route answered {status}"),
        ));
    }
    let failed = |e: &dyn fmt::Display| ApiError::logged("tool", e);
    let tag = response.headers().get(header::ETAG);
    let tag = tag.and_then(|v| v.to_str().ok()).map(str::to_owned);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|e| failed(&e))?;
    let body = if body.is_empty() {
        json!({"ok": true})
    } else {
        serde_json::from_slice(&body).map_err(|e| failed(&e))?
    };
    Ok(match tag {
        Some(tag) => tagged(body, tag),
        None => body,
    })
}

/// An agent sees no headers, and needs this one for `if_match`. A field of the answer with this name stays.
fn tagged(body: Value, tag: String) -> Value {
    match body {
        Value::Object(mut fields) => {
            fields.entry("etag").or_insert(tag.into());
            fields.into()
        }
        other => json!({"result": other, "etag": tag}),
    }
}

fn object(name: &str, value: &Value) -> Result<Map<String, Value>, ApiError> {
    match value {
        Value::Object(fields) => Ok(fields.clone()),
        Value::Null => Ok(Map::new()),
        _ => Err(invalid(name)),
    }
}

fn text(name: &str, value: &Value) -> Result<Option<String>, ApiError> {
    match value {
        Value::String(text) => Ok(Some(text.clone())),
        Value::Null => Ok(None),
        _ => Err(invalid(name)),
    }
}

/// A value as a URI has it.
fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(_) | Value::Bool(_) => Some(value.to_string()),
        _ => None,
    }
}

fn escape(text: &str) -> String {
    utf8_percent_encode(text, ESCAPED).to_string()
}

#[async_trait]
impl ToolHost for RouteTools {
    fn tools(&self) -> &[ToolSpec] {
        &self.tools
    }

    fn check(&self, tool: &ToolSpec, args: &Value) -> Result<(), ApiError> {
        let target = self.target(tool)?;
        let request = target.request(args)?;
        target.uri(&request)?;
        if target.to_request.is_none() {
            let required = tool.input_schema["required"].as_array();
            let mut names = required.into_iter().flatten().filter_map(Value::as_str);
            // Only a body can be null.
            let there = |name: &str| {
                args.get(name)
                    .is_some_and(|v| name == "body" || !v.is_null())
            };
            if let Some(name) = names.find(|name| !there(name)) {
                return Err(ApiError::validation().field(name, "field_required"));
            }
        }
        Ok(())
    }

    async fn preview(&self, cx: &CallCx, tool: &ToolSpec, args: Value) -> Result<Value, ApiError> {
        let target = self.target(tool)?;
        match &target.preview {
            Preview::At(router) => target.send(cx, router, &args).await,
            Preview::Generic => {
                let request = target.request(&args)?;
                Ok(json!({
                    "action": tool.name,
                    "request": format!("{} {}", target.method.upper(), target.uri(&request)?),
                    "body": request.body,
                    "warning": "This deletes or changes data that cannot be restored.",
                }))
            }
            Preview::None => Err(ApiError::not_found()),
        }
    }

    async fn run(&self, cx: &CallCx, tool: &ToolSpec, args: Value) -> Result<Value, ApiError> {
        let target = self.target(tool)?;
        target.send(cx, &target.router, &args).await
    }

    /// The same request with the same key: it gets the answer of the first one, or runs if that never did.
    async fn replay(
        &self,
        cx: &CallCx,
        tool: &ToolSpec,
        args: Value,
    ) -> Result<Option<Value>, ApiError> {
        let target = self.target(tool)?;
        if target.idem == Idem::None {
            return Ok(None);
        }
        target.send(cx, &target.router, &args).await.map(Some)
    }
}
