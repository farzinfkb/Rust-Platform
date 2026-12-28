//! The HTTP side: from a request to the answer of a tool.

use std::borrow::Cow;
use std::fmt;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Extension, State};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, post};
use chrono::{DateTime, SecondsFormat};
use futures_util::FutureExt as _;
use kit_crypto::Key;
use kit_http::{ApiError, ErrorBody, ErrorCode, i18n};
use kit_kv::KeyValue;
use serde_json::{Map, Value, json};
use tracing::Instrument;
use uuid::Uuid;

use crate::call::{CallCx, CallRecord, Caller, Outcome};
use crate::content::{PromptHost, ResourceHost};
use crate::core::{
    Classified, ConfirmCaller, ConfirmRefusal, ConfirmTokens, INTERNAL, INVALID_PARAMS,
    INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR, PROTOCOL_VERSIONS, RESOURCE_NOT_FOUND,
    RpcError, RpcId, RpcRequest, ServerInfo, classify, cut, negotiate, rpc_error, rpc_result,
};
use crate::tool::{Given, ToolHost, ToolSpec, has_nul};

/// How long a tool that changes nothing may run, if the application does not say.
pub const TOOL_TIMEOUT: Duration = Duration::from_secs(25);
const VERSION_HEADER: &str = "mcp-protocol-version";
const LOCAL_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];
/// Methods that only name what is called: the name alone is all a record needs.
const METHODS: [&str; 7] = [
    "initialize",
    "ping",
    "tools/list",
    "resources/list",
    "resources/templates/list",
    "resources/read",
    "prompts/list",
];
/// So many characters of an address or a name are kept in a record.
const MAX_KEPT: usize = 500;
const CLIENT_INFO: [&str; 3] = ["name", "title", "version"];
const NOTIFICATIONS: [&str; 4] = [
    "notifications/initialized",
    "notifications/cancelled",
    "notifications/progress",
    "notifications/roots/list_changed",
];

/// How a server is set up.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct McpConfig {
    /// How it introduces itself.
    pub info: ServerInfo,
    /// What an agent reads before anything else.
    pub instructions: String,
    /// The names that the server answers for, beside those of the machine itself: another one can be a page in a browser
    /// that has turned its own name to this server.
    pub hosts: Vec<String>,
    /// How long a tool that changes nothing may run.
    pub tool_timeout: Duration,
}

impl McpConfig {
    /// `host` is the public name of the server, without a port.
    pub fn new(info: ServerInfo, instructions: impl Into<String>, host: impl Into<String>) -> Self {
        Self {
            info,
            instructions: instructions.into(),
            hosts: vec![host.into()],
            tool_timeout: TOOL_TIMEOUT,
        }
    }
}

/// An MCP server over HTTP that keeps nothing between two requests.
#[derive(Clone)]
pub struct McpServer(Inner);

#[derive(Clone)]
struct Inner {
    config: McpConfig,
    tokens: ConfirmTokens,
    kv: Arc<dyn KeyValue>,
    tools: Arc<dyn ToolHost>,
    resources: Option<Arc<dyn ResourceHost>>,
    prompts: Option<Arc<dyn PromptHost>>,
}

impl fmt::Debug for McpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpServer")
            .field("config", &self.0.config)
            .finish_non_exhaustive()
    }
}

impl McpServer {
    /// A server with tools. `kv` counts calls and remembers tokens that were used, so all processes share it; `key` is a
    /// secret of the application, from which the key of the tokens is derived.
    pub fn new(
        config: McpConfig,
        key: &Key,
        kv: Arc<dyn KeyValue>,
        tools: Arc<dyn ToolHost>,
    ) -> Self {
        Self(Inner {
            config,
            tokens: ConfirmTokens::new(key),
            kv,
            tools,
            resources: None,
            prompts: None,
        })
    }

    /// Adds resources.
    #[must_use]
    pub fn resources(mut self, resources: Arc<dyn ResourceHost>) -> Self {
        self.0.resources = Some(resources);
        self
    }

    /// Adds prompts.
    #[must_use]
    pub fn prompts(mut self, prompts: Arc<dyn PromptHost>) -> Self {
        self.0.prompts = Some(prompts);
        self
    }

    /// The handler for the one path of the server, behind a layer that puts the [`Caller`] into the request.
    pub fn routes<S>(self) -> MethodRouter<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        // There is no stream to read and no session to end.
        post(handle)
            .fallback(async || ApiError::method_not_allowed())
            .with_state(Arc::new(self.0))
    }
}

async fn handle(
    State(server): State<Arc<Inner>>,
    uri: Uri,
    headers: HeaderMap,
    caller: Option<Extension<Caller>>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, ApiError> {
    server.check_host(&uri, &headers)?;
    check_version(&headers)?;
    let Some(Extension(caller)) = caller else {
        return Err(ApiError::logged(
            "mcp server error",
            "no layer has put a Caller into the request",
        ));
    };
    let Ok(message) = serde_json::from_slice(&body?) else {
        caller.tell(&CallRecord::new("(invalid)").failed("rpc_parse_error"));
        let error = RpcError::new(PARSE_ERROR, "Parse error: the body is not JSON.");
        return Ok(bad_request(&RpcId::Null, &error));
    };
    Ok(match classify(message) {
        Classified::Request(request) => Json(server.answer(caller, request).await?).into_response(),
        Classified::Notification(method) => {
            let known = NOTIFICATIONS.into_iter().find(|n| *n == method);
            told(&caller, known.unwrap_or("(unknown notification)"))
        }
        Classified::Response => told(&caller, "(response)"),
        Classified::Invalid { id, reason } => {
            caller.tell(&CallRecord::new("(invalid)").failed("rpc_invalid_request"));
            bad_request(&id, &RpcError::new(INVALID_REQUEST, reason))
        }
    })
}

fn bad_request(id: &RpcId, error: &RpcError) -> Response {
    (StatusCode::BAD_REQUEST, Json(rpc_error(id, error))).into_response()
}

/// Nobody waits for an answer to these.
fn told(caller: &Caller, action: &'static str) -> Response {
    let mut record = CallRecord::new(action);
    record.outcome = Some(Outcome::Ok);
    caller.tell(&record);
    StatusCode::ACCEPTED.into_response()
}

fn check_version(headers: &HeaderMap) -> Result<(), ApiError> {
    match headers.get(VERSION_HEADER) {
        Some(asked) if !PROTOCOL_VERSIONS.iter().any(|known| asked == known) => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "unsupported_protocol_version",
            "This MCP protocol version is not supported.",
        )),
        _ => Ok(()),
    }
}

/// The result of a call and what its record says.
struct Ended {
    result: Value,
    outcome: Outcome,
    code: Option<&'static str>,
}

impl Ended {
    fn ok(result: Value) -> Self {
        Self {
            result,
            outcome: Outcome::Ok,
            code: None,
        }
    }

    fn tool(output: Value, outcome: Outcome) -> Self {
        let output = if output.is_object() {
            output
        } else {
            json!({"result": output})
        };
        Self {
            result: tool_result(&output, false),
            outcome,
            code: None,
        }
    }

    fn refused(error: ApiError) -> Self {
        Self {
            outcome: if error.status == StatusCode::FORBIDDEN {
                Outcome::Denied
            } else {
                Outcome::Error
            },
            code: Some(error.code),
            result: tool_result(&json!({"error": error_body(error)}), true),
        }
    }
}

fn tool_result(output: &Value, is_error: bool) -> Value {
    let mut result = json!({
        "content": [{"type": "text", "text": output.to_string()}],
        "structuredContent": output,
    });
    if is_error {
        result["isError"] = true.into();
    }
    result
}

/// The error as an answer over HTTP has it, in the language of the request.
fn error_body(error: ApiError) -> Value {
    let wait = error.retry_after;
    let response = error.into_response();
    let body = response.extensions().get::<ErrorBody>();
    let mut body = json!(body);
    if let Some(seconds) = wait {
        body["retry_after"] = seconds.into();
    }
    body
}

/// An error of a method that has no other place for it.
fn as_rpc(error: ApiError) -> RpcError {
    let code = if error.status.is_server_error() {
        INTERNAL
    } else {
        INVALID_PARAMS
    };
    let body = error_body(error);
    let message = body["message"].as_str().unwrap_or_default();
    RpcError::new(code, message).data(body)
}

impl Inner {
    fn check_host(&self, uri: &Uri, headers: &HeaderMap) -> Result<(), ApiError> {
        let named = match headers.get(header::HOST) {
            Some(host) => host
                .to_str()
                .ok()
                .filter(|host| !host.contains('@'))
                .and_then(|host| host.parse::<Authority>().ok())
                .is_some_and(|host| self.answers_for(host.host())),
            // HTTP/2 has it in the address.
            None => uri.host().is_some_and(|host| self.answers_for(host)),
        };
        let from_own_page = headers.get(header::ORIGIN).is_none_or(|origin| {
            let origin = origin.to_str().ok().and_then(|o| o.parse::<Uri>().ok());
            origin.is_some_and(|o| o.host().is_some_and(|host| self.answers_for(host)))
        });
        if named && from_own_page {
            return Ok(());
        }
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden_host",
            "This server does not answer for that host name.",
        ))
    }

    fn answers_for(&self, host: &str) -> bool {
        let own = self.config.hosts.iter().map(String::as_str);
        own.chain(LOCAL_HOSTS)
            .any(|known| known.eq_ignore_ascii_case(host))
    }

    /// Answers a call. One that changes something has a task of its own from its first step to its record, so it does not
    /// end with the request: half of it could be a token that is spent for nothing, or a change that no record tells of.
    async fn answer(
        self: &Arc<Self>,
        caller: Caller,
        request: RpcRequest,
    ) -> Result<Value, ApiError> {
        let tool = (request.method == "tools/call").then(|| self.tool(&request.params));
        let writes = tool.flatten().is_some_and(|tool| tool.write.is_some());
        let server = Arc::clone(self);
        let work = async move { server.answered(caller, &request).await };
        if !writes {
            return Ok(work.await);
        }
        let work = i18n::with_locale(i18n::current(), work).in_current_span();
        tokio::spawn(work)
            .await
            .map_err(|e| match e.try_into_panic() {
                Ok(panic) => std::panic::resume_unwind(panic),
                Err(e) => ApiError::logged("mcp server error", e),
            })
    }

    async fn answered(&self, caller: Caller, request: &RpcRequest) -> Value {
        let mut record = self.record(request);
        caller.tell(&record);
        let mut cx = CallCx::new(caller);
        let ended = self.dispatch(&mut cx, request).await;
        cx.put_into(&mut record);
        let answer = match ended {
            Ok(ended) => {
                record.outcome = Some(ended.outcome);
                record.error_code = ended.code.map(Cow::Borrowed);
                rpc_result(&request.id, &ended.result)
            }
            Err(error) => {
                record = record.failed(format!("rpc_{}", error.code));
                rpc_error(&request.id, &error)
            }
        };
        cx.caller.tell(&record);
        answer
    }

    fn tool(&self, params: &Map<String, Value>) -> Option<&ToolSpec> {
        let name = params.get("name")?.as_str()?;
        self.tools.tools().iter().find(|tool| tool.name == name)
    }

    /// What the record says before the call runs. A name comes from the client, so one that this server does not know can be
    /// anything, even a secret that was pasted into the wrong place.
    fn record(&self, request: &RpcRequest) -> CallRecord {
        let params = &request.params;
        match request.method.as_str() {
            "tools/call" => {
                let Some(tool) = self.tool(params) else {
                    return CallRecord::new("tools/call (unknown tool)");
                };
                let mut record = CallRecord::new(format!("tools/call {}", tool.name));
                // Without the token, and only if they can be read.
                if let Ok(given) = Given::read(tool, params.get("arguments")) {
                    let id = given.args.get("id").and_then(Value::as_str);
                    record.target_id = id
                        .and_then(|id| id.parse::<Uuid>().ok())
                        .map(|id| id.to_string());
                    record.args = Some(
                        tool.kept_args
                            .map_or_else(|| given.args.clone(), |kept| kept(&given.args)),
                    );
                }
                record
            }
            "prompts/get" => {
                let mut record = CallRecord::new("prompts/get");
                let name = params.get("name").and_then(Value::as_str);
                record.args = name.map(|name| json!({"name": cut(name, MAX_KEPT).text}));
                record
            }
            method => {
                let known = METHODS.into_iter().find(|known| *known == method);
                let mut record = CallRecord::new(known.unwrap_or("(unknown method)"));
                record.args = match method {
                    "initialize" => {
                        let info = params.get("clientInfo").and_then(Value::as_object);
                        Some(json!({
                            "protocolVersion": params.get("protocolVersion").and_then(short),
                            "clientInfo": info.map(|info| {
                                let told = info.iter().filter(|(name, _)| CLIENT_INFO.contains(&name.as_str()));
                                told.filter_map(|(name, v)| Some((name.clone(), short(v)?))).collect::<Map<_, _>>()
                            }),
                        }))
                    }
                    "resources/read" => Some(json!({"uri": params.get("uri").and_then(short)})),
                    _ => None,
                };
                record
            }
        }
    }

    async fn dispatch(&self, cx: &mut CallCx, request: &RpcRequest) -> Result<Ended, RpcError> {
        let params = &request.params;
        // A tool says itself which argument it is.
        if request.method != "tools/call"
            && params.iter().any(|(k, v)| k.contains('\0') || has_nul(v))
        {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "params must not contain NUL.",
            ));
        }
        match (request.method.as_str(), &self.resources, &self.prompts) {
            ("initialize", ..) => Ok(Ended::ok(self.introduce(params))),
            ("ping", ..) => Ok(Ended::ok(json!({}))),
            ("tools/list", ..) => {
                let tools = self.tools.tools().iter();
                let tools: Vec<_> = tools
                    .filter(|tool| tool.access.allows(&cx.caller))
                    .map(ToolSpec::described)
                    .collect();
                Ok(Ended::ok(json!({"tools": tools})))
            }
            ("tools/call", ..) => {
                let Some(tool) = self.tool(params) else {
                    return Err(RpcError::new(INVALID_PARAMS, "Unknown tool."));
                };
                let called = self.call(cx, tool, params.get("arguments")).await;
                Ok(called.unwrap_or_else(Ended::refused))
            }
            ("resources/list", Some(host), _) => Ok(Ended::ok(json!({"resources": host.list(cx)}))),
            ("resources/templates/list", Some(host), _) => {
                Ok(Ended::ok(json!({"resourceTemplates": host.templates(cx)})))
            }
            ("resources/read", Some(host), _) => {
                let uri = params.get("uri").and_then(Value::as_str);
                let uri = uri.ok_or_else(|| RpcError::new(INVALID_PARAMS, "uri is required."))?;
                match self.in_time(host.read(cx, uri)).await {
                    Ok(Some(contents)) => Ok(Ended::ok(json!({"contents": contents}))),
                    Ok(None) => {
                        let error = RpcError::new(RESOURCE_NOT_FOUND, "Resource not found.");
                        Err(error.data(json!({"uri": uri})))
                    }
                    Err(e) => Err(as_rpc(e)),
                }
            }
            ("prompts/list", _, Some(host)) => Ok(Ended::ok(json!({"prompts": host.list(cx)}))),
            ("prompts/get", _, Some(host)) => {
                let none = Map::new();
                let args = params.get("arguments").and_then(Value::as_object);
                let name = params.get("name").and_then(Value::as_str);
                let name =
                    name.ok_or_else(|| RpcError::new(INVALID_PARAMS, "name is required."))?;
                let unknown = || RpcError::new(INVALID_PARAMS, "Unknown prompt.");
                if !host.list(cx).iter().any(|prompt| prompt.name == name) {
                    return Err(unknown());
                }
                match self
                    .in_time(host.get(cx, name, args.unwrap_or(&none)))
                    .await
                {
                    Ok(Some(prompt)) => Ok(Ended::ok(json!(prompt))),
                    Ok(None) => Err(unknown()),
                    Err(e) => Err(as_rpc(e)),
                }
            }
            _ => Err(RpcError::new(METHOD_NOT_FOUND, "Method not found.")),
        }
    }

    fn introduce(&self, params: &Map<String, Value>) -> Value {
        let mut capabilities = json!({"tools": {"listChanged": false}});
        if self.resources.is_some() {
            capabilities["resources"] = json!({"subscribe": false, "listChanged": false});
        }
        if self.prompts.is_some() {
            capabilities["prompts"] = json!({"listChanged": false});
        }
        json!({
            "protocolVersion": negotiate(params.get("protocolVersion").and_then(Value::as_str)),
            "capabilities": capabilities,
            "serverInfo": self.config.info,
            "instructions": self.config.instructions,
        })
    }

    async fn call(
        &self,
        cx: &mut CallCx,
        tool: &ToolSpec,
        args: Option<&Value>,
    ) -> Result<Ended, ApiError> {
        if !tool.access.allows(&cx.caller) {
            let error = ApiError::new(
                StatusCode::FORBIDDEN,
                "insufficient_scope",
                "This API key does not allow this.",
            );
            return Err(error.details(json!({"scope": tool.access.as_str()})));
        }
        let Given {
            args,
            confirm,
            token,
        } = Given::read(tool, args)?;
        self.tools.check(tool, &args)?;
        let mut again = false;
        let mut spent = None;
        if tool.confirm.needed(&args) {
            if !confirm {
                return self.preview(cx, tool, args).await;
            }
            let left = self
                .tokens
                .check(token.as_deref(), confirms(cx), tool.name, &args, unix_now())
                .map_err(not_confirmed)?;
            // First the limit: a call that it refuses must not cost the token, and one with a spent token may run too.
            self.count(cx.caller.key, tool).await?;
            again = !self
                .spend(token.as_deref().unwrap_or_default(), left)
                .await?;
            cx.confirm_token.clone_from(&token);
            spent = token.filter(|_| !again);
        } else {
            self.count(cx.caller.key, tool).await?;
        }
        let output = if again {
            // The answer of the first call may have been lost on its way.
            let done = self.work(tool, self.tools.replay(cx, tool, args)).await?;
            done.ok_or_else(|| not_confirmed(ConfirmRefusal::Used))?
        } else {
            let done = self.work(tool, self.tools.run(cx, tool, args)).await;
            if let (Err(e), Some(token)) = (&done, spent)
                && e.status == StatusCode::TOO_MANY_REQUESTS
            {
                // Nothing was done, and the same call is good later.
                self.give_back(&token).await;
            }
            done?
        };
        Ok(Ended::tool(output, Outcome::Ok))
    }

    async fn preview(&self, cx: &CallCx, tool: &ToolSpec, args: Value) -> Result<Ended, ApiError> {
        let preview = self
            .in_time(self.tools.preview(cx, tool, args.clone()))
            .await?;
        let given = self
            .tokens
            .issue(confirms(cx), tool.name, &args, unix_now());
        let expires_at = i64::try_from(given.expires_at)
            .ok()
            .and_then(|at| DateTime::from_timestamp(at, 0))
            .map(|at| at.to_rfc3339_opts(SecondsFormat::Secs, true));
        let output = json!({
            "confirmRequired": true,
            "preview": preview,
            "confirmToken": given.token,
            "expiresAt": expires_at,
            "note": format!(
                "Nothing changed yet. Show this preview to the person and wait for their explicit yes in the chat. Only \
                 then call {} again with the same arguments, confirm: true and this confirmToken (good for 10 minutes, \
                 once).",
                tool.name
            ),
        });
        Ok(Ended::tool(output, Outcome::Preview))
    }

    /// Whether the token was not used before. `left`: for how many seconds it is good.
    async fn spend(&self, token: &str, left: u64) -> Result<bool, ApiError> {
        // A little longer than the token is good, for clocks that differ.
        let kept = Duration::from_secs(left + 60);
        let first = self.kv.set_if_absent(&used_key(token), b"1", kept).await;
        first.map_err(|e| ApiError::logged("mcp key store error", e))
    }

    /// Makes a token good again. Where that fails, the person is asked once more.
    async fn give_back(&self, token: &str) {
        if let Err(error) = self.kv.delete(&used_key(token)).await {
            tracing::warn!(%error, "mcp confirm token stays used");
        }
    }

    async fn count(&self, key: Uuid, tool: &ToolSpec) -> Result<(), ApiError> {
        let Some(rate) = &tool.rate else {
            return Ok(());
        };
        let failed = |e| ApiError::logged("mcp key store error", e);
        let counter = format!("mcp-rate:{}:{}", rate.counter, key.hyphenated());
        let calls = self.kv.incr(&counter, 1, rate.per).await.map_err(failed)?;
        if calls <= i64::from(rate.limit) {
            return Ok(());
        }
        let left = self.kv.ttl(&counter).await.map_err(failed)?;
        Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            rate.code,
            "Too many calls of this kind. Try again later.",
        )
        .retry_after(left.unwrap_or_default().as_secs().max(1)))
    }

    async fn in_time<T>(
        &self,
        work: impl Future<Output = Result<T, ApiError>>,
    ) -> Result<T, ApiError> {
        let ended = tokio::time::timeout(self.config.tool_timeout, work).await;
        ended.unwrap_or_else(|_| {
            Err(ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "tool_timeout",
                "The tool took too long. Ask for less and try again.",
            ))
        })
    }

    /// Runs a tool. No clock stops one that changes something: an answer that it took too long would come while the change
    /// is still made, and the next try would make it twice.
    async fn work<T>(
        &self,
        tool: &ToolSpec,
        work: impl Future<Output = Result<T, ApiError>>,
    ) -> Result<T, ApiError> {
        if tool.write.is_none() {
            return self.in_time(work).await;
        }
        let code = match AssertUnwindSafe(work).catch_unwind().await {
            Ok(Err(e)) if e.status.is_server_error() && !ErrorCode(e.code).is_feature_off() => {
                e.code
            }
            Ok(ended) => return ended,
            Err(_) => "panicked",
        };
        tracing::error!(tool = tool.name, code, "mcp write failed");
        Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "tool_result_unknown",
            "The change may have been made. Read it back before trying again.",
        ))
    }
}

/// Where it is kept that a token was used.
fn used_key(token: &str) -> String {
    format!("mcp-confirm-used:{token}")
}

/// For whom a token is good.
fn confirms(cx: &CallCx) -> ConfirmCaller {
    ConfirmCaller {
        key: cx.caller.key,
        workspace: cx.caller.workspace.as_uuid(),
    }
}

fn not_confirmed(refusal: ConfirmRefusal) -> ApiError {
    let status = StatusCode::from_u16(refusal.status()).unwrap_or(StatusCode::CONFLICT);
    ApiError::new(status, refusal.code(), refusal.to_string())
}

/// The beginning of a text from the client, for a record.
fn short(value: &Value) -> Option<Value> {
    Some(cut(value.as_str()?, MAX_KEPT).text.into())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}
