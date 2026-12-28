//! An application with items, for the tests of its operations.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use http_body_util::BodyExt as _;
use kit_api::{
    Access, Api, ApiInfo, Args, Idem, McpBinding, Method, OnOperation, Operation, OperationBuilder,
    OperationCx, OperationRecord, OperationRules, Principal, RateLimiter, RouteTools,
};
use kit_crypto::Key;
use kit_db::sqlx::{self, PgPool};
use kit_db::testing::TestDb;
use kit_db::{Uuid, new_id};
use kit_http::{ApiError, etag, i18n};
use kit_idempotency::{Idempotency, IdempotencyError, MIGRATIONS, Owner};
use kit_kv::MemoryKeyValue;
use kit_mcp::core::ServerInfo;
use kit_mcp::{CallRecord, Caller, Confirm, McpConfig, McpServer, WriteHints};
use kit_tenant::ScopeId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt as _;

const HOST: &str = "shop.example.com";
const LIMIT: u32 = 5;
const KEY: Uuid = Uuid::from_u128(1);
const WORKSPACE: Uuid = Uuid::from_u128(2);

#[derive(Clone)]
pub(crate) struct App {
    pool: PgPool,
    pub(crate) runs: Arc<AtomicU32>,
    /// What counted for the limit.
    pub(crate) counted: Arc<AtomicU32>,
}

#[derive(Deserialize)]
struct ItemPath {
    id: Uuid,
}

#[derive(Deserialize, JsonSchema)]
struct Naming {
    name: String,
}

#[derive(Deserialize, JsonSchema)]
struct Search {
    search: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct Item {
    id: String,
    name: String,
    version: i32,
}

#[derive(Serialize, JsonSchema)]
struct Items {
    items: Vec<String>,
}

fn item(id: Uuid, (name, version): (String, i32)) -> Item {
    let id = id.to_string();
    Item { id, name, version }
}

fn example() -> Value {
    json!({"id": KEY, "name": "Lamp", "version": 1})
}

async fn create(app: App, cx: OperationCx, args: Args<(), (), Naming>) -> Result<Item, ApiError> {
    let id = new_id();
    let made: Result<_, IdempotencyError> = async {
        let mut tx = app.pool.begin().await?;
        let sql = "INSERT INTO public.items VALUES ($1, $2, 1)";
        let insert = sqlx::query(sql).bind(id).bind(&args.body.name);
        insert.execute(&mut *tx).await?;
        cx.mark_in(&mut tx).await?;
        Ok(tx.commit().await?)
    }
    .await;
    made?;
    app.runs.fetch_add(1, Ordering::Relaxed);
    Ok(item(id, (args.body.name, 1)))
}

async fn rename(
    app: App,
    cx: OperationCx,
    args: Args<ItemPath, (), Naming>,
) -> Result<Item, ApiError> {
    let id = args.path.id;
    let mut tx = app.pool.begin().await.map_err(IdempotencyError::from)?;
    let sql = "SELECT version FROM public.items WHERE id = $1 FOR UPDATE";
    let version = sqlx::query_scalar(sql).bind(id).fetch_optional(&mut *tx);
    let version = version.await.map_err(IdempotencyError::from)?;
    let version: i32 = version.ok_or_else(ApiError::not_found)?;
    etag::check(cx.if_match, version)?;
    let sql = "UPDATE public.items SET name = $2, version = version + 1 WHERE id = $1 RETURNING name, version";
    let update = sqlx::query_as(sql).bind(id).bind(args.body.name);
    let row: (String, i32) = update
        .fetch_one(&mut *tx)
        .await
        .map_err(IdempotencyError::from)?;
    cx.mark_in(&mut tx).await?;
    tx.commit().await.map_err(IdempotencyError::from)?;
    cx.version(row.1);
    Ok(item(id, row))
}

async fn remove(app: App, cx: OperationCx, args: Args<ItemPath>) -> Result<Item, ApiError> {
    let id = args.path.id;
    let gone: Result<Option<(String, i32)>, IdempotencyError> = async {
        let mut tx = app.pool.begin().await?;
        let sql = "DELETE FROM public.items WHERE id = $1 RETURNING name, version";
        let row = sqlx::query_as(sql)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        cx.mark_in(&mut tx).await?;
        tx.commit().await?;
        Ok(row)
    }
    .await;
    let row = gone?.ok_or_else(ApiError::not_found)?;
    app.runs.fetch_add(1, Ordering::Relaxed);
    cx.before(json!({"name": row.0}));
    cx.target(id.to_string());
    Ok(item(id, row))
}

async fn show_removal(app: App, _: OperationCx, args: Args<ItemPath>) -> Result<Value, ApiError> {
    let sql = "SELECT name FROM public.items WHERE id = $1";
    let name = sqlx::query_scalar(sql)
        .bind(args.path.id)
        .fetch_optional(&app.pool);
    let name: Option<String> = name.await.map_err(IdempotencyError::from)?;
    Ok(json!({"removes": name.ok_or_else(ApiError::not_found)?}))
}

async fn find(app: App, _: OperationCx, args: Args<(), Search>) -> Result<Items, ApiError> {
    let sql =
        "SELECT name FROM public.items WHERE $1::text IS NULL OR name = $1 ORDER BY name LIMIT 50";
    let names = sqlx::query_scalar(sql)
        .bind(args.query.search)
        .fetch_all(&app.pool);
    let items = names.await.map_err(IdempotencyError::from)?;
    Ok(Items { items })
}

async fn count(app: App, _: OperationCx, _: Args) -> Result<Value, ApiError> {
    let sql = "SELECT count(*) FROM public.items";
    let count: i64 = sqlx::query_scalar(sql)
        .fetch_one(&app.pool)
        .await
        .map_err(IdempotencyError::from)?;
    Ok(json!({"items": count}))
}

pub(crate) fn list(tool: McpBinding) -> Operation<App> {
    OperationBuilder::new("listItems", Access::Perm("items.view"))
        .rest(Method::Get, "/items")
        .doc("items", "List items")
        .returns(200, || json!({"items": ["Lamp"]}))
        .tool(tool)
        .run(find)
}

/// Every kind of operation.
pub(crate) fn api(rules: &OperationRules) -> Api<App> {
    let write = |id| OperationBuilder::new(id, Access::Perm("items.write"));
    let writes = |name| McpBinding::new(name, name, "Changes.").writes(WriteHints::default());
    Api::new().operations(
        vec![
            list(McpBinding::new("list_items", "List items", "Lists.")),
            OperationBuilder::new("countItems", Access::Perm("items.view"))
                .doc("items", "Count items")
                .returns(200, || json!({"items": 1}))
                .tool(McpBinding::new("count_items", "Count items", "Counts."))
                .run(count),
            write("createItem")
                .rest(Method::Post, "/items")
                .doc("items", "Create an item")
                .returns(201, example)
                .idempotency(Idem::Required)
                .rate_class("write")
                .keep_args(|_| json!({"body": "kept out"}))
                .tool(writes("create_item"))
                .run(create),
            write("renameItem")
                .rest(Method::Patch, "/items/{id}")
                .doc("items", "Rename an item")
                .returns(200, example)
                .idempotency(Idem::Optional)
                .if_match()
                .tool(writes("rename_item"))
                .run(rename),
            write("removeItem")
                .rest(Method::Delete, "/items/{id}")
                .doc("items", "Remove an item")
                .returns(200, example)
                .idempotency(Idem::Optional)
                .rate_class("write")
                .tool(writes("remove_item").confirm(Confirm::Always))
                .run(remove)
                .preview(show_removal),
        ],
        rules,
    )
}

pub(crate) fn info() -> ApiInfo {
    ApiInfo {
        title: "Shop",
        version: "1",
        description: "",
    }
}

struct Limit(Arc<AtomicU32>);

#[async_trait]
impl RateLimiter for Limit {
    async fn count(&self, class: &'static str, cx: &OperationCx) -> Result<(), ApiError> {
        assert_eq!(class, "write");
        assert_eq!(cx.owner()?.scope.as_uuid(), WORKSPACE);
        if self.0.fetch_add(1, Ordering::Relaxed) < LIMIT {
            return Ok(());
        }
        let status = StatusCode::TOO_MANY_REQUESTS;
        Err(ApiError::new(status, "too_many_requests", "Wait.").retry_after(30))
    }
}

pub(crate) fn limiter(app: &App) -> Arc<dyn RateLimiter> {
    Arc::new(Limit(Arc::clone(&app.counted)))
}

fn principal(permissions: &[&str]) -> Principal {
    Principal {
        user_id: Some(KEY.to_string()),
        permissions: permissions.iter().map(|p| (*p).to_owned()).collect(),
        via_token: false,
    }
}

pub(crate) struct World {
    test: TestDb,
    pub(crate) app: App,
    pub(crate) api: Api<App>,
    heard: Arc<Mutex<Vec<OperationRecord>>>,
    calls: Arc<Mutex<Vec<CallRecord>>>,
    kv: Arc<MemoryKeyValue>,
}

impl World {
    pub(crate) async fn new() -> Self {
        i18n::register(kit_mcp::MESSAGES);
        let test = TestDb::new(&[&MIGRATIONS]).await;
        let pool = test.db().pool().clone();
        let table = "CREATE TABLE public.items (id uuid PRIMARY KEY, name text NOT NULL, version int NOT NULL)";
        sqlx::query(table).execute(&pool).await.unwrap();
        let app = App {
            pool: pool.clone(),
            runs: Arc::default(),
            counted: Arc::default(),
        };
        let rules = OperationRules::new()
            .idempotency(Idempotency::new(pool))
            .limiter(limiter(&app));
        Self {
            test,
            api: api(&rules),
            app,
            heard: Arc::default(),
            calls: Arc::default(),
            kv: Arc::new(MemoryKeyValue::new()),
        }
    }

    pub(crate) fn keys(&self) -> Idempotency {
        Idempotency::new(self.app.pool.clone())
    }

    /// The router, for a caller with these permissions.
    pub(crate) fn http(&self, permissions: &[&str]) -> Router {
        let heard = Arc::clone(&self.heard);
        let hear = OnOperation::new(move |r| heard.lock().unwrap().push(r.clone()));
        let owner = Owner {
            scope: ScopeId::from_uuid(WORKSPACE),
            id: KEY,
        };
        let router = self.api.router().with_state(self.app.clone());
        // A request without a word on who asks is one without a session.
        let principal = principal(permissions);
        router
            .layer(axum::middleware::from_fn(
                move |mut request: axum::extract::Request, next: axum::middleware::Next| {
                    let principal = principal.clone();
                    async move {
                        if request.headers().contains_key("host") {
                            request.extensions_mut().insert(principal);
                        }
                        next.run(request).await
                    }
                },
            ))
            .layer(Extension(owner))
            .layer(Extension(hear))
            .layer(axum::middleware::from_fn(i18n::localize))
    }

    pub(crate) async fn rpc(&self, permissions: &[&str], method: &str, params: Value) -> Value {
        let tools = Arc::new(self.api.operation_tools(&self.app));
        let calls = Arc::clone(&self.calls);
        let kv = Arc::clone(&self.kv);
        rpc(tools, kv, calls, permissions, method, params).await
    }

    pub(crate) async fn call(&self, name: &str, args: Value) -> Value {
        let params = json!({"name": name, "arguments": args});
        let permissions = &["items.view", "items.write"];
        let mut answer = self.rpc(permissions, "tools/call", params).await;
        answer["result"]["structuredContent"].take()
    }

    pub(crate) async fn add(&self, name: &str) -> Uuid {
        let id = new_id();
        let insert = sqlx::query("INSERT INTO public.items VALUES ($1, $2, 1)");
        let insert = insert.bind(id).bind(name).execute(&self.app.pool);
        insert.await.unwrap();
        id
    }

    pub(crate) async fn items(&self) -> i64 {
        let count = sqlx::query_scalar("SELECT count(*) FROM public.items");
        count.fetch_one(&self.app.pool).await.unwrap()
    }

    pub(crate) fn runs(&self) -> u32 {
        self.app.runs.load(Ordering::Relaxed)
    }

    pub(crate) fn heard(&self) -> Vec<OperationRecord> {
        self.heard.lock().unwrap().clone()
    }

    pub(crate) fn calls(&self) -> Vec<CallRecord> {
        self.calls.lock().unwrap().clone()
    }

    pub(crate) async fn close(self) {
        self.test.cleanup().await;
    }
}

async fn rpc(
    tools: Arc<RouteTools>,
    kv: Arc<MemoryKeyValue>,
    calls: Arc<Mutex<Vec<CallRecord>>>,
    permissions: &[&str],
    method: &str,
    params: Value,
) -> Value {
    let info = ServerInfo {
        name: "shop".into(),
        title: "Shop".into(),
        version: "1".into(),
    };
    let config = McpConfig::new(info, "", HOST);
    let server = McpServer::new(config, &Key::from_bytes([7; 32]), kv, tools);
    let workspace = ScopeId::from_uuid(WORKSPACE);
    let caller = Caller::new(KEY, workspace, KEY, permissions.iter().copied())
        .on_call(move |record| calls.lock().unwrap().push(record.clone()));
    let router = Router::new()
        .route("/mcp", server.routes())
        .layer(Extension(caller))
        .layer(axum::middleware::from_fn(i18n::localize));
    let message = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let english = [("accept-language", "en")];
    send(&router, ("POST", "/mcp"), &english, &message).await.1
}

/// Calls a tool of `tools`, with the used confirms of this thread.
pub(crate) async fn call(
    tools: &Arc<RouteTools>,
    permissions: &[&str],
    name: &str,
    args: Value,
) -> Value {
    thread_local!(static KV: Arc<MemoryKeyValue> = Arc::new(MemoryKeyValue::new()));
    let kv = KV.with(Arc::clone);
    let params = json!({"name": name, "arguments": args});
    let tools = Arc::clone(tools);
    let mut answer = rpc(tools, kv, Arc::default(), permissions, "tools/call", params).await;
    answer["result"]["structuredContent"].take()
}

pub(crate) async fn send(
    router: &Router,
    (method, path): (&str, &str),
    headers: &[(&str, &str)],
    body: &Value,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", HOST)
        .header("content-type", "application/json");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(Body::from(body.to_string())).unwrap();
    let answer = router.clone().oneshot(request).await.unwrap();
    let status = answer.status();
    let tag = answer.headers().get("etag").cloned();
    let bytes = answer.into_body().collect().await.unwrap().to_bytes();
    let mut body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    if let Some(tag) = tag {
        body["header etag"] = tag.to_str().unwrap().into();
    }
    (status, body)
}
