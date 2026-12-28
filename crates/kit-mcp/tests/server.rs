//! A client talks to the server as it would over HTTP.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use http_body_util::BodyExt as _;
use kit_crypto::Key;
use kit_http::{ApiError, i18n};
use kit_kv::{KeyValue as _, MemoryKeyValue};
use kit_mcp::core::{Prompt, PromptMessage, PromptResult, Resource, ResourceContents, ServerInfo};
use kit_mcp::{
    Access, CallCx, CallRecord, Caller, Confirm, MESSAGES, McpConfig, McpServer, Outcome,
    PromptHost, ResourceHost, ToolHost, ToolRate, ToolSpec, WriteHints, arguments,
};
use kit_tenant::ScopeId;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tower::ServiceExt as _;
use uuid::Uuid;

const KEY: Uuid = Uuid::from_u128(1);
const HOST: &str = "shop.example.com";

#[derive(Default)]
struct Shop {
    tools: Vec<ToolSpec>,
    removed: AtomicU32,
    /// The answer of a removal, for the next one with the same token.
    done: Mutex<Option<(String, Value)>>,
    forgets: AtomicBool,
    breaks: AtomicBool,
    busy: AtomicBool,
    begun: Notify,
    go: Notify,
    ended: Notify,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Remove {
    id: String,
    #[serde(default)]
    all: bool,
}

fn schema(properties: &Value) -> Value {
    json!({"type": "object", "properties": properties, "additionalProperties": false})
}

fn tools() -> Vec<ToolSpec> {
    let id = schema(&json!({"id": {"type": "string"}, "all": {"type": "boolean"}}));
    let read = |name| ToolSpec::new(name, name, "Reads.", Access::Member, schema(&json!({})));
    let write = |name| {
        let access = Access::Permission("items.write");
        ToolSpec::new(name, name, "Changes.", access, id.clone()).writes(WriteHints::default())
    };
    vec![
        read("count"),
        read("sleep"),
        read("language"),
        read("fail"),
        write("remove").confirm(Confirm::Always),
        write("clear").confirm(Confirm::Always).rate(ToolRate {
            counter: "clears",
            limit: 2,
            per: Duration::from_secs(3600),
            code: "clear_rate_limited",
        }),
        write("tidy").confirm(Confirm::When(|args| args["all"] != false)),
        write("slow"),
        write("broken"),
        write("panics"),
        write("off"),
        write("send")
            .rate(ToolRate {
                counter: "sends",
                limit: 2,
                per: Duration::from_secs(3600),
                code: "send_rate_limited",
            })
            .keep_args(|args| json!({"id": args["id"]})),
    ]
}

#[async_trait]
impl ToolHost for Shop {
    fn tools(&self) -> &[ToolSpec] {
        &self.tools
    }

    fn check(&self, tool: &ToolSpec, args: &Value) -> Result<(), ApiError> {
        if ["remove", "tidy"].contains(&tool.name) {
            arguments::<Remove>(args)?;
        }
        Ok(())
    }

    async fn preview(&self, _: &CallCx, _: &ToolSpec, args: Value) -> Result<Value, ApiError> {
        let args: Remove = arguments(&args)?;
        Ok(json!({"removes": args.id, "all": args.all}))
    }

    async fn run(&self, cx: &CallCx, tool: &ToolSpec, args: Value) -> Result<Value, ApiError> {
        match tool.name {
            "count" => Ok(json!(7)),
            "sleep" => std::future::pending().await,
            "language" => Ok(json!({"code": i18n::current().code()})),
            "fail" => Err(ApiError::internal()),
            "remove" if self.busy.load(Ordering::Relaxed) => {
                if args["id"] == "c" {
                    cx.work_began();
                }
                if args["id"] != "b" {
                    cx.refused_before_work();
                }
                let status = StatusCode::TOO_MANY_REQUESTS;
                Err(ApiError::new(status, "busy", "Later.").retry_after(9))
            }
            "remove" | "tidy" | "clear" => {
                let left = self.removed.fetch_add(1, Ordering::Relaxed) + 1;
                cx.before(json!({"name": "old"}));
                let answer = json!({"removed": left});
                if let Some(token) = &cx.confirm_token {
                    *self.done.lock().unwrap() = Some((token.clone(), answer.clone()));
                }
                Ok(answer)
            }
            "slow" => {
                self.begun.notify_one();
                self.go.notified().await;
                self.ended.notify_one();
                Ok(json!({"language": i18n::current().code()}))
            }
            "broken" => Err(ApiError::internal()),
            "panics" => panic!("on purpose"),
            "off" => Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "llm_not_configured",
                "Not set up.",
            )),
            "send" => {
                cx.target("message-1");
                Ok(json!({"sent": args["id"]}))
            }
            _ => Err(ApiError::not_found()),
        }
    }

    async fn replay(&self, cx: &CallCx, _: &ToolSpec, _: Value) -> Result<Option<Value>, ApiError> {
        if self.breaks.load(Ordering::Relaxed) {
            return Err(ApiError::internal());
        }
        if self.forgets.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let done = self.done.lock().unwrap().clone();
        Ok(done
            .filter(|(token, _)| Some(token) == cx.confirm_token.as_ref())
            .map(|(_, answer)| answer))
    }
}

struct Texts;

#[async_trait]
impl ResourceHost for Texts {
    fn list(&self, _: &CallCx) -> Vec<Resource> {
        vec![Resource {
            uri: "shop://guide".into(),
            name: "guide".into(),
            title: "Guide".into(),
            description: "How to.".into(),
            mime_type: "text/markdown".into(),
        }]
    }

    async fn read(&self, _: &CallCx, uri: &str) -> Result<Option<Vec<ResourceContents>>, ApiError> {
        match uri {
            "shop://guide" => Ok(Some(vec![ResourceContents {
                uri: uri.into(),
                mime_type: "text/markdown".into(),
                text: "# Guide".into(),
            }])),
            "shop://broken" => Err(ApiError::internal()),
            _ => Ok(None),
        }
    }
}

#[async_trait]
impl PromptHost for Texts {
    fn list(&self, cx: &CallCx) -> Vec<Prompt> {
        let prompt = Prompt {
            name: "tidy".into(),
            title: "Tidy up".into(),
            description: "Tidies.".into(),
            arguments: Vec::new(),
        };
        let may = cx.caller.has("items.write");
        may.then_some(prompt).into_iter().collect()
    }

    async fn get(
        &self,
        _: &CallCx,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<Option<PromptResult>, ApiError> {
        if name != "tidy" {
            return Ok(None);
        }
        let what = args.get("what").and_then(Value::as_str);
        let what = what.ok_or_else(|| ApiError::validation().field("what", "field_invalid"))?;
        Ok(Some(PromptResult {
            description: "Tidies.".into(),
            messages: vec![PromptMessage::user(format!("Tidy {what}."))],
        }))
    }
}

struct World {
    shop: Arc<Shop>,
    app: Router,
    keys: Arc<MemoryKeyValue>,
    records: Arc<Mutex<Vec<CallRecord>>>,
}

impl World {
    fn new(permissions: &[&str]) -> Self {
        i18n::register(MESSAGES);
        let shop = Arc::new(Shop {
            tools: tools(),
            ..Shop::default()
        });
        let info = ServerInfo {
            name: "shop".into(),
            title: "Shop".into(),
            version: "1.0.0".into(),
        };
        let mut config = McpConfig::new(info, "Be kind.", HOST);
        config.tool_timeout = Duration::from_millis(200);
        let keys = Arc::new(MemoryKeyValue::new());
        let server = McpServer::new(
            config,
            &Key::from_bytes([7; 32]),
            Arc::clone(&keys) as _,
            Arc::clone(&shop) as Arc<dyn ToolHost>,
        )
        .resources(Arc::new(Texts))
        .prompts(Arc::new(Texts));
        let records = Arc::<Mutex<Vec<CallRecord>>>::default();
        let kept = Arc::clone(&records);
        let caller = Caller::new(
            KEY,
            ScopeId::from_uuid(Uuid::from_u128(2)),
            Uuid::from_u128(3),
            permissions.iter().copied(),
        )
        .on_call(move |record| kept.lock().unwrap().push(record.clone()));
        let app = Router::new()
            .route("/mcp", server.routes())
            .layer(Extension(caller))
            .layer(axum::middleware::from_fn(i18n::localize));
        Self {
            shop,
            app,
            keys,
            records,
        }
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, Value) {
        let answer = self.app.clone().oneshot(request).await.unwrap();
        let status = answer.status();
        let body = answer.into_body().collect().await.unwrap().to_bytes();
        let body = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };
        (status, body)
    }

    async fn post(&self, body: impl Into<Body>) -> (StatusCode, Value) {
        self.send(request().body(body.into()).unwrap()).await
    }

    async fn rpc(&self, method: &str, params: Value) -> Value {
        let message = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let (status, body) = self.post(message.to_string()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!((&body["jsonrpc"], &body["id"]), (&json!("2.0"), &json!(1)));
        body
    }

    async fn call(&self, tool: &str, args: Value) -> Value {
        let mut answer = self
            .rpc("tools/call", json!({"name": tool, "arguments": args}))
            .await;
        let result = answer["result"].take();
        let text = result["content"][0]["text"].as_str().unwrap();
        let text: Value = serde_json::from_str(text).unwrap();
        assert_eq!(text, result["structuredContent"]);
        let failed = result["isError"] == true;
        assert_eq!(failed, text.get("error").is_some());
        text
    }

    fn last(&self) -> CallRecord {
        self.records.lock().unwrap().last().unwrap().clone()
    }

    fn removed(&self) -> u32 {
        self.shop.removed.load(Ordering::Relaxed)
    }
}

fn request() -> axum::http::request::Builder {
    Request::post("/mcp")
        .header("host", HOST)
        .header("accept-language", "en")
}

fn writer() -> World {
    World::new(&["items.write"])
}

#[tokio::test]
async fn a_client_is_introduced() {
    let world = writer();
    let asked = json!({"protocolVersion": "2025-06-18", "clientInfo": {"name": "agent"}});
    let answer = world.rpc("initialize", asked.clone()).await;
    let result = &answer["result"];
    assert_eq!(result["protocolVersion"], "2025-06-18");
    assert_eq!(result["serverInfo"]["name"], "shop");
    assert_eq!(result["instructions"], "Be kind.");
    assert_eq!(result["capabilities"]["tools"]["listChanged"], false);
    assert_eq!(result["capabilities"]["resources"]["subscribe"], false);
    assert_eq!(world.last().args, Some(asked));
    assert_eq!(world.rpc("ping", json!({})).await["result"], json!({}));
    let answer = world.rpc("sk-secret", json!({})).await;
    assert_eq!(answer["error"]["code"], -32601);
    let record = world.last();
    assert_eq!(record.action, "(unknown method)");
    assert_eq!(record.error_code.as_deref(), Some("rpc_-32601"));
}

#[tokio::test]
async fn what_is_no_call_is_told_apart() {
    let world = writer();
    let (status, body) = world.post("{").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        (&body["error"]["code"], &body["id"]),
        (&json!(-32700), &Value::Null)
    );
    let (status, body) = world.post("[]").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], -32600);
    assert_eq!(world.last().outcome, Some(Outcome::Error));
    for (method, action) in [
        ("notifications/initialized", "notifications/initialized"),
        ("notifications/sk-secret", "(unknown notification)"),
    ] {
        let message = json!({"jsonrpc": "2.0", "method": method});
        let (status, body) = world.post(message.to_string()).await;
        assert_eq!((status, body), (StatusCode::ACCEPTED, Value::Null));
        assert_eq!(world.last().action, action);
    }
}

#[tokio::test]
async fn there_is_no_stream_and_no_session() {
    let world = writer();
    for method in ["GET", "DELETE", "PUT"] {
        let request = request().method(method).body(Body::empty()).unwrap();
        let answer = world.app.clone().oneshot(request).await.unwrap();
        assert_eq!(answer.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(answer.headers()["allow"], "POST");
    }
}

#[tokio::test]
async fn only_its_own_names_reach_the_server() {
    let world = writer();
    let ping = || Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
    for (host, origin, allowed) in [
        (HOST, None, true),
        ("SHOP.example.com:8443", None, true),
        ("localhost:3000", None, true),
        ("127.0.0.1", None, true),
        ("[::1]:3000", None, true),
        (HOST, Some("https://shop.example.com"), true),
        (HOST, Some("http://localhost:6274"), true),
        ("evil.example", None, false),
        ("shop.example.com.evil.example", None, false),
        ("shop.example.com@evil.example", None, false),
        ("evil.example@shop.example.com", None, false),
        ("", None, false),
        (HOST, Some("https://evil.example"), false),
        (HOST, Some("null"), false),
    ] {
        let mut request = Request::post("/mcp").header("host", host);
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        let (status, body) = world.send(request.body(ping()).unwrap()).await;
        assert_eq!(status == StatusCode::OK, allowed, "{host} {origin:?}");
        if !allowed {
            assert_eq!(body["error"]["code"], "forbidden_host");
        }
    }
    let nameless = Request::post("/mcp").body(ping()).unwrap();
    assert_eq!(world.send(nameless).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn versions_with_batches_are_refused() {
    let world = writer();
    for (version, status) in [
        ("2025-11-25", StatusCode::OK),
        ("2025-06-18", StatusCode::OK),
        ("2025-03-26", StatusCode::BAD_REQUEST),
    ] {
        let request = request()
            .header("mcp-protocol-version", version)
            .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#));
        assert_eq!(world.send(request.unwrap()).await.0, status, "{version}");
    }
}

#[tokio::test]
async fn a_request_without_a_caller_does_not_run() {
    let world = writer();
    let server = McpServer::new(
        McpConfig::new(
            ServerInfo {
                name: "shop".into(),
                title: "Shop".into(),
                version: "1".into(),
            },
            "",
            HOST,
        ),
        &Key::from_bytes([7; 32]),
        Arc::new(MemoryKeyValue::new()),
        Arc::clone(&world.shop) as Arc<dyn ToolHost>,
    );
    let app: Router = Router::new().route("/mcp", server.routes());
    let answer = app
        .oneshot(request().body(Body::from("{}")).unwrap())
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn a_key_sees_and_calls_what_it_may() {
    let names = async |world: &World| -> BTreeSet<String> {
        let answer = world.rpc("tools/list", json!({})).await;
        let tools = answer["result"]["tools"].as_array().unwrap();
        tools
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    };
    let reader = World::new(&["items.read"]);
    let seen = names(&reader).await;
    assert!(seen.contains("count") && !seen.contains("remove"));
    assert!(names(&writer()).await.contains("remove"));
    let refused = reader.call("remove", json!({"id": "a"})).await;
    assert_eq!(refused["error"]["code"], "insufficient_scope");
    assert_eq!(refused["error"]["details"]["scope"], "items.write");
    assert_eq!(reader.last().outcome, Some(Outcome::Denied));
    let answer = reader.rpc("tools/call", json!({"name": "sk-secret"})).await;
    assert_eq!(answer["error"]["code"], -32602);
    assert_eq!(reader.last().action, "tools/call (unknown tool)");
    assert_eq!(reader.last().args, None);
}

#[tokio::test]
async fn a_tool_answers_with_an_object() {
    let world = writer();
    assert_eq!(world.call("count", json!({})).await, json!({"result": 7}));
    let record = world.last();
    assert_eq!(record.action, "tools/call count");
    assert_eq!(record.outcome, Some(Outcome::Ok));
    let started = world.records.lock().unwrap()[0].clone();
    assert_eq!((started.action, started.outcome), (record.action, None));
    assert_eq!(world.call("language", json!({})).await["code"], "en");
    let failed = world.call("fail", json!({})).await;
    assert_eq!(failed["error"]["code"], "internal_error");
}

#[tokio::test]
async fn a_tool_that_reads_is_stopped() {
    let world = writer();
    let late = world.call("sleep", json!({})).await;
    assert_eq!(late["error"]["code"], "tool_timeout");
}

#[tokio::test]
async fn nothing_changes_before_the_confirm() {
    let world = writer();
    let id = "0192F3E7-A107-7C3B-9D55-0123456789AB";
    let shown = world.call("remove", json!({"id": id})).await;
    assert_eq!(shown["confirmRequired"], true);
    assert_eq!(shown["preview"]["removes"], id);
    assert!(shown["expiresAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(world.removed(), 0);
    assert_eq!(world.last().outcome, Some(Outcome::Preview));
    let token = &shown["confirmToken"];

    // Another call, or no token.
    let code = async |tool: &str, args: Value| world.call(tool, args).await["error"]["code"].take();
    let other = json!({"id": "b", "confirm": true, "confirmToken": token});
    assert_eq!(code("remove", other).await, "confirm_mismatch");
    let same = json!({"id": id, "confirm": true, "confirmToken": token});
    assert_eq!(code("tidy", same.clone()).await, "confirm_mismatch");
    let without = json!({"id": id, "confirm": true});
    assert_eq!(code("remove", without).await, "confirm_token_missing");
    assert_eq!(world.removed(), 0);

    assert_eq!(world.call("remove", same.clone()).await["removed"], 1);
    let record = world.last();
    assert_eq!(record.args, Some(json!({"id": id})));
    assert_eq!(record.before, Some(json!({"name": "old"})));
    assert_eq!(record.target_id, Some(id.to_lowercase()));
    // The answer was lost, and the client asks again.
    assert_eq!(world.call("remove", same.clone()).await["removed"], 1);
    world.shop.forgets.store(true, Ordering::Relaxed);
    assert_eq!(code("remove", same).await, "confirm_used");
    assert_eq!(world.removed(), 1);
}

#[tokio::test]
async fn a_repeated_change_is_counted_and_can_be_unknown() {
    let world = writer();
    let confirmed = async |id: &str| {
        let shown = world.call("clear", json!({"id": id})).await;
        json!({"id": id, "confirm": true, "confirmToken": shown["confirmToken"]})
    };
    let first = confirmed("a").await;
    assert_eq!(world.call("clear", first.clone()).await["removed"], 1);
    world.shop.breaks.store(true, Ordering::Relaxed);
    let again = world.call("clear", first).await;
    assert_eq!(again["error"]["code"], "tool_result_unknown");

    // That was the second of two. A call that is refused does not use up its token.
    let third = confirmed("b").await;
    let refused = world.call("clear", third.clone()).await;
    assert_eq!(refused["error"]["code"], "clear_rate_limited");
    let token = third["confirmToken"].as_str().unwrap();
    let used = world.keys.get(&format!("mcp-confirm-used:{token}")).await;
    assert_eq!(used.unwrap(), None);
    assert_eq!(world.removed(), 1);
}

#[tokio::test]
async fn a_limit_of_the_tool_itself_costs_no_token() {
    let world = writer();
    let shown = world.call("remove", json!({"id": "a"})).await;
    let sure = json!({"id": "a", "confirm": true, "confirmToken": shown["confirmToken"]});
    world.shop.busy.store(true, Ordering::Relaxed);
    let refused = world.call("remove", sure.clone()).await;
    assert_eq!(refused["error"]["code"], "busy");
    assert_eq!(world.removed(), 0);
    world.shop.busy.store(false, Ordering::Relaxed);
    assert_eq!(world.call("remove", sure).await["removed"], 1);

    // The same answer without a word on it, and after another step of the call.
    for id in ["b", "c"] {
        let shown = world.call("remove", json!({"id": id})).await;
        let sure = json!({"id": id, "confirm": true, "confirmToken": shown["confirmToken"]});
        world.shop.busy.store(true, Ordering::Relaxed);
        let refused = world.call("remove", sure.clone()).await;
        assert_eq!(refused["error"]["code"], "busy");
        world.shop.busy.store(false, Ordering::Relaxed);
        assert!(world.call("remove", sure).await["error"].is_object());
    }
    assert_eq!(world.removed(), 1);
}

#[tokio::test]
async fn some_arguments_need_a_confirm() {
    let world = writer();
    let plain = world.call("tidy", json!({"id": "a", "all": false})).await;
    assert_eq!(plain["removed"], 1);
    let shown = world.call("tidy", json!({"id": "a", "all": true})).await;
    assert_eq!(shown["confirmRequired"], true);
    let shown = world.call("tidy", json!({"id": "a"})).await;
    assert_eq!(shown["confirmRequired"], true);
    assert_eq!(world.removed(), 1);
}

#[tokio::test]
async fn wrong_arguments_get_no_preview() {
    let world = writer();
    for (args, field) in [
        (json!({"id": 7}), "arguments"),
        (json!({"id": "a", "idd": "b"}), "arguments"),
        (json!({"id": "a\0"}), "id"),
        (json!({"id": "a", "confirm": "yes"}), "confirm"),
        (json!(["a"]), "arguments"),
    ] {
        let refused = world.call("remove", args).await;
        assert_eq!(refused["error"]["code"], "validation_failed");
        assert!(
            refused["error"]["fields"][field][0].is_string(),
            "{refused}"
        );
    }
}

#[tokio::test]
async fn a_change_is_never_cut_short() {
    let world = writer();
    // Longer than a tool that reads may take.
    let slow = world.call("slow", json!({}));
    let later = async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        world.shop.go.notify_one();
    };
    let (answer, ()) = tokio::join!(slow, later);
    assert_eq!(answer["language"], "en");
    world.shop.ended.notified().await;
    // The client goes away.
    tokio::select! {
        _ = world.call("slow", json!({})) => panic!("it waits"),
        () = async {
            world.shop.begun.notified().await;
            world.shop.begun.notified().await;
        } => {}
    }
    world.shop.go.notify_one();
    let ended = tokio::time::timeout(Duration::from_secs(30), world.shop.ended.notified());
    ended.await.unwrap();
    // Its record is written all the same.
    let told = async {
        while world.last().outcome != Some(Outcome::Ok) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let told = tokio::time::timeout(Duration::from_secs(30), told);
    told.await.unwrap();
    assert_eq!(world.last().action, "tools/call slow");
}

#[tokio::test]
async fn a_change_that_breaks_may_have_been_made() {
    let world = writer();
    for tool in ["broken", "panics"] {
        let failed = world.call(tool, json!({})).await;
        assert_eq!(failed["error"]["code"], "tool_result_unknown", "{tool}");
        let message = failed["error"]["message"].as_str().unwrap();
        assert!(message.contains("may have been made"));
    }
    let off = world.call("off", json!({})).await;
    assert_eq!(off["error"]["code"], "llm_not_configured");
}

#[tokio::test]
async fn a_key_sends_only_so_much() {
    let world = writer();
    let args = json!({"id": "a", "text": "private"});
    for _ in 0..2 {
        assert_eq!(world.call("send", args.clone()).await["sent"], "a");
    }
    let record = world.last();
    assert_eq!(record.args, Some(json!({"id": "a"})));
    assert_eq!(record.target_id.as_deref(), Some("message-1"));
    assert!(!format!("{record:?}").contains("message-1"));
    let refused = world.call("send", args).await;
    assert_eq!(refused["error"]["code"], "send_rate_limited");
    assert!(refused["error"]["retry_after"].as_u64().unwrap() > 3000);
}

#[tokio::test]
async fn resources_are_read() {
    let world = writer();
    let listed = world.rpc("resources/list", json!({})).await;
    assert_eq!(
        listed["result"]["resources"][0]["mimeType"],
        "text/markdown"
    );
    let listed = world.rpc("resources/templates/list", json!({})).await;
    assert_eq!(listed["result"], json!({"resourceTemplates": []}));
    let read = async |params: Value| world.rpc("resources/read", params).await;
    let guide = read(json!({"uri": "shop://guide"})).await;
    assert_eq!(guide["result"]["contents"][0]["text"], "# Guide");
    assert_eq!(world.last().args, Some(json!({"uri": "shop://guide"})));
    let gone = read(json!({"uri": "shop://other"})).await;
    assert_eq!(gone["error"]["code"], -32002);
    assert_eq!(gone["error"]["data"]["uri"], "shop://other");
    let broken = read(json!({"uri": "shop://broken"})).await;
    assert_eq!(broken["error"]["code"], -32603);
    assert_eq!(broken["error"]["data"]["code"], "internal_error");
    for wrong in [json!({}), json!({"uri": "shop://guide\0"})] {
        assert_eq!(read(wrong).await["error"]["code"], -32602);
    }
}

#[tokio::test]
async fn prompts_are_filled_in() {
    let world = writer();
    let listed = world.rpc("prompts/list", json!({})).await;
    assert_eq!(listed["result"]["prompts"][0]["name"], "tidy");
    let get = async |params: Value| world.rpc("prompts/get", params).await;
    let filled = get(json!({"name": "tidy", "arguments": {"what": "the shelf"}})).await;
    let message = &filled["result"]["messages"][0];
    assert_eq!(message["role"], "user");
    assert_eq!(message["content"]["text"], "Tidy the shelf.");
    // What a person wrote is not kept.
    assert_eq!(world.last().args, Some(json!({"name": "tidy"})));
    let refused = get(json!({"name": "tidy"})).await;
    assert_eq!(refused["error"]["code"], -32602);
    assert_eq!(refused["error"]["data"]["code"], "validation_failed");
    for unknown in [
        json!({"name": "other"}),
        json!({}),
        json!({"name": "tidy", "arguments": {"what": "the\0shelf"}}),
        json!({"name": "tidy", "arguments": {"what": "a", "\0": "b"}}),
    ] {
        assert_eq!(get(unknown).await["error"]["code"], -32602);
    }
    let reader = World::new(&[]);
    let listed = reader.rpc("prompts/list", json!({})).await;
    assert_eq!(listed["result"]["prompts"], json!([]));
    // One that is not in its list cannot be had by its name.
    let tidy = json!({"name": "tidy", "arguments": {"what": "the shelf"}});
    let refused = reader.rpc("prompts/get", tidy).await;
    assert_eq!(refused["error"]["message"], "Unknown prompt.");
}
