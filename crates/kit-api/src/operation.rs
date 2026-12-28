//! Operations: what an application can do, said once with everything that belongs to it.
//!
//! An [`Operation`] has one implementation behind up to two doors, a route and a tool for agents (feature `mcp`). Both ask
//! for the same permission and go through the same steps in the same order: access, rate, idempotency, the work, the record.

mod serve;

#[cfg(feature = "mcp")]
pub(crate) use serve::RefusedBeforeWork;

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::routing::MethodRouter;
use kit_db::sqlx::PgConnection;
use kit_http::ApiError;
use kit_idempotency::{Claim, Idempotency, IdempotencyError, Owner};
use schemars::JsonSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::access::{Access, Caller, Principal};
use crate::paths::path_params;
use crate::route::{Api, ErrorSpec, Method, Route, SchemaRef, schema};
use serve::{Purpose, handler, is_unit};

/// Whether a client may, or must, name a request with an `Idempotency-Key` so that it is safe to repeat. See
/// [`kit_idempotency`]: the key is 1 to 255 visible characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Idem {
    /// The header means nothing.
    #[default]
    None,
    /// A request with a key makes its change once.
    Optional,
    /// A request without a key is refused.
    Required,
}

/// What a request brings: the path parameters, the query and the JSON body. A part that is `()` is not read.
#[derive(Debug, Clone, Copy, Default)]
pub struct Args<P = (), Q = (), B = ()> {
    /// The path parameters, as in [`kit_http::Path`].
    pub path: P,
    /// The query string, as in [`kit_http::Query`].
    pub query: Q,
    /// The body, as in [`kit_http::JsonBody`].
    pub body: B,
}

#[derive(Default)]
struct Change {
    before: Option<Value>,
    target_id: Option<String>,
    version: Option<i32>,
}

/// What an operation runs with.
#[derive(Clone)]
#[non_exhaustive]
pub struct OperationCx {
    /// Who asks.
    pub caller: Caller,
    /// The workspace and the key or person: the [`Owner`] in the extensions of the request.
    pub owner: Option<Owner>,
    /// The `Idempotency-Key` that the request holds while it runs.
    pub claim: Option<Claim>,
    /// The version in `If-Match`, for [`kit_http::etag::check`]. Only an operation with [`OperationBuilder::if_match`] or
    /// [`OperationBuilder::if_match_optional`] has one.
    pub if_match: Option<i32>,
    change: Arc<Mutex<Change>>,
}

impl fmt::Debug for OperationCx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OperationCx")
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

impl OperationCx {
    fn new(parts: &Parts) -> Self {
        let caller = parts.extensions.get::<Principal>().map(Caller::from);
        Self {
            caller: caller.unwrap_or_default(),
            owner: parts.extensions.get::<Owner>().copied(),
            claim: None,
            if_match: None,
            change: Arc::default(),
        }
    }

    /// The workspace and who works there.
    ///
    /// # Errors
    ///
    /// 500 `internal_error`: the layer that checks who asks did not put an [`Owner`] into the request.
    pub fn owner(&self) -> Result<Owner, ApiError> {
        self.owner
            .ok_or_else(|| ApiError::logged("operation", "the request has no owner"))
    }

    /// [`Claim::mark_in`], if the request has a key: says in the transaction of the change that it is made. Every operation
    /// that changes the database and takes a key calls it before it commits.
    ///
    /// # Errors
    ///
    /// As [`Claim::mark_in`]. Roll back then.
    pub async fn mark_in(&self, conn: &mut PgConnection) -> Result<(), IdempotencyError> {
        match &self.claim {
            Some(claim) => claim.mark_in(conn).await,
            None => Ok(()),
        }
    }

    /// Keeps for the record what was there before the change.
    pub fn before(&self, before: Value) {
        self.change().before = Some(before);
    }

    /// Keeps for the record what the change was made to.
    pub fn target(&self, id: impl Into<String>) {
        self.change().target_id = Some(id.into());
    }

    /// Says which version the answer shows. The client gets it as `ETag` and sends it back as `If-Match`. An answer that is
    /// repeated for a key has none: read the item again.
    pub fn version(&self, version: i32) {
        self.change().version = Some(version);
    }

    fn change(&self) -> std::sync::MutexGuard<'_, Change> {
        self.change.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Limits how often an operation is asked for.
#[async_trait]
pub trait RateLimiter: Send + Sync {
    /// Counts one more. `class` is the word of [`OperationBuilder::rate_class`].
    ///
    /// # Errors
    ///
    /// The refusal, usually a 429 with [`ApiError::retry_after`]. List its code in the errors of the operations.
    async fn count(&self, class: &'static str, cx: &OperationCx) -> Result<(), ApiError>;
}

/// What the operations of an application share.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct OperationRules {
    /// Where keys are kept. Needed when an operation has an [`Idem`].
    pub idempotency: Option<Idempotency>,
    /// Needed when an operation has a rate class.
    pub limiter: Option<Arc<dyn RateLimiter>>,
}

impl fmt::Debug for OperationRules {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OperationRules")
            .field("idempotency", &self.idempotency.is_some())
            .field("limiter", &self.limiter.is_some())
            .finish()
    }
}

impl OperationRules {
    /// Neither keys nor limits.
    pub fn new() -> Self {
        Self::default()
    }

    /// With keys.
    #[must_use]
    pub fn idempotency(mut self, idempotency: Idempotency) -> Self {
        self.idempotency = Some(idempotency);
        self
    }

    /// With limits.
    #[must_use]
    pub fn limiter(mut self, limiter: Arc<dyn RateLimiter>) -> Self {
        self.limiter = Some(limiter);
        self
    }
}

/// What is worth keeping of an operation, for an audit log.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct OperationRecord {
    /// Its id.
    pub operation: &'static str,
    /// `{"path": …, "query": …, "body": …}` as sent, or what [`OperationBuilder::keep_args`] left of it. It can hold
    /// personal data.
    pub args: Value,
    /// What was there before the change. It can hold personal data.
    pub before: Option<Value>,
    /// What the change was made to.
    pub target_id: Option<String>,
    /// The status of the answer. `None`: it has not ended.
    pub status: Option<StatusCode>,
    /// The code of an error.
    pub error_code: Option<&'static str>,
    /// Whether the answer is that of an earlier request with the same key.
    pub replayed: bool,
}

/// Without what can be personal data.
impl fmt::Debug for OperationRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OperationRecord")
            .field("operation", &self.operation)
            .field("status", &self.status)
            .field("error_code", &self.error_code)
            .finish_non_exhaustive()
    }
}

/// Hears of operations. The layer that checks who asks puts it into the extensions of the request.
///
/// It hears of each one twice: before the work begins, and when it has ended. Of one whose client leaves it hears only once,
/// and of one that is refused before the work, by the access check, a limit or its input, not at all.
#[derive(Clone)]
pub struct OnOperation(Arc<dyn Fn(&OperationRecord) + Send + Sync>);

impl fmt::Debug for OnOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OnOperation")
    }
}

impl OnOperation {
    /// `hear` runs in the request: it must not block.
    pub fn new(hear: impl Fn(&OperationRecord) + Send + Sync + 'static) -> Self {
        Self(Arc::new(hear))
    }
}

/// The handlers wait for the rules of the application.
type Make<S> = Box<dyn FnOnce(&OperationRules) -> MethodRouter<S> + Send>;

/// Everything about an operation but its work.
#[derive(Clone)]
pub(crate) struct Spec {
    pub(crate) id: &'static str,
    pub(crate) access: Access,
    pub(crate) method: Method,
    path: String,
    pub(crate) rest: Option<&'static str>,
    tag: &'static str,
    summary: &'static str,
    description: Option<&'static str>,
    status: u16,
    example: Option<fn() -> Value>,
    errors: &'static [ErrorSpec],
    pub(crate) idem: Idem,
    /// Whether it must be there; `None` where it is not read.
    if_match: Option<bool>,
    rate: Option<&'static str>,
    /// Whether the work reads path parameters.
    takes_path: bool,
    pub(crate) kept: Option<fn(&Value) -> Value>,
    #[cfg(feature = "mcp")]
    tool: Option<crate::tools::McpBinding>,
}

/// An operation without its work yet: [`run`](Self::run) completes it.
#[must_use]
pub struct OperationBuilder {
    spec: Spec,
}

/// One thing that an application can do.
///
/// ```
/// use kit_api::{Access, Api, Args, Method, Operation, OperationBuilder, OperationCx, OperationRules};
/// use kit_http::ApiError;
/// use serde_json::json;
///
/// #[derive(serde::Deserialize)]
/// struct Item {
///     id: u32,
/// }
///
/// let show: Operation<()> = OperationBuilder::new("showItem", Access::Perm("items.view"))
///     .rest(Method::Get, "/api/v1/items/{id}")
///     .doc("items", "Show an item")
///     .returns(200, || json!("item 7"))
///     .run(async |_: (), _: OperationCx, args: Args<Item>| {
///         Ok::<_, ApiError>(format!("item {}", args.path.id))
///     });
/// let api = Api::new().operations(vec![show], &OperationRules::new());
/// assert_eq!(api.validate(), Ok(()));
/// ```
pub struct Operation<S> {
    spec: Spec,
    query: Option<SchemaRef>,
    body: Option<SchemaRef>,
    response: SchemaRef,
    run: Make<S>,
    preview: Option<Make<S>>,
}

impl<S> fmt::Debug for Operation<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Operation").field(&self.spec.id).finish()
    }
}

impl fmt::Debug for OperationBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("OperationBuilder")
            .field(&self.spec.id)
            .finish()
    }
}

impl OperationBuilder {
    /// Begins an operation. `id` is unique and stable, in camelCase.
    pub fn new(id: &'static str, access: Access) -> Self {
        Self {
            spec: Spec {
                id,
                access,
                method: Method::Post,
                path: format!("/{id}"),
                rest: None,
                tag: "",
                summary: "",
                description: None,
                status: 200,
                example: None,
                errors: &[],
                idem: Idem::None,
                if_match: None,
                rate: None,
                takes_path: false,
                kept: None,
                #[cfg(feature = "mcp")]
                tool: None,
            },
        }
    }

    /// Gives it a route.
    pub fn rest(mut self, method: Method, path: &'static str) -> Self {
        self.spec.method = method;
        path.clone_into(&mut self.spec.path);
        self.spec.rest = Some(path);
        self
    }

    /// As [`Route::doc`].
    pub const fn doc(mut self, tag: &'static str, summary: &'static str) -> Self {
        self.spec.tag = tag;
        self.spec.summary = summary;
        self
    }

    /// As [`Route::describe`].
    pub const fn describe(mut self, description: &'static str) -> Self {
        self.spec.description = Some(description);
        self
    }

    /// The status of a success and an example of its body. With 204 there is no body.
    pub const fn returns(mut self, status: u16, example: fn() -> Value) -> Self {
        self.spec.status = status;
        self.spec.example = Some(example);
        self
    }

    /// Its own errors, as [`Route::errors`]. Those of its access, its input and its [`Idem`] are added.
    pub const fn errors(mut self, errors: &'static [ErrorSpec]) -> Self {
        self.spec.errors = errors;
        self
    }

    /// Whether a request can be repeated. The work calls [`OperationCx::mark_in`] then.
    pub const fn idempotency(mut self, idem: Idem) -> Self {
        self.spec.idem = idem;
        self
    }

    /// A request says in `If-Match` which version it changes: [`OperationCx::if_match`]. Without it the answer is 428. The work
    /// compares the versions in the transaction of the change with [`kit_http::etag::check`].
    pub const fn if_match(mut self) -> Self {
        self.spec.if_match = Some(true);
        self
    }

    /// As [`if_match`](Self::if_match), and a request without one changes whatever is there.
    pub const fn if_match_optional(mut self) -> Self {
        self.spec.if_match = Some(false);
        self
    }

    /// Which limit it counts for: a word that the application's [`RateLimiter`] knows, such as `send`.
    pub const fn rate_class(mut self, class: &'static str) -> Self {
        self.spec.rate = Some(class);
        self
    }

    /// Leaves out of the record what is not to be kept, such as the text of a message. Of a call through a tool the arguments
    /// are kept as well: there a part that was not sent is missing.
    pub const fn keep_args(mut self, kept: fn(&Value) -> Value) -> Self {
        self.spec.kept = Some(kept);
        self
    }

    /// Gives it a tool for agents.
    #[cfg(feature = "mcp")]
    pub fn tool(mut self, tool: crate::tools::McpBinding) -> Self {
        self.spec.tool = Some(tool);
        self
    }

    /// The work: `f(state, cx, args)`. The types of its arguments and its answer are the contract of the operation.
    pub fn run<S, P, Q, B, O, F, Fut>(mut self, f: F) -> Operation<S>
    where
        S: Clone + Send + Sync + 'static,
        P: DeserializeOwned + Send + 'static,
        Q: DeserializeOwned + JsonSchema + Send + 'static,
        B: DeserializeOwned + JsonSchema + Send + 'static,
        O: Serialize + JsonSchema + Send + 'static,
        F: Fn(S, OperationCx, Args<P, Q, B>) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Result<O, ApiError>> + Send + 'static,
    {
        self.spec.takes_path = !is_unit::<P>();
        Operation {
            query: (!is_unit::<Q>()).then_some(schema::<Q>),
            body: (!is_unit::<B>()).then_some(schema::<B>),
            response: schema::<O>,
            run: handler(self.spec.clone(), Purpose::Run, f),
            preview: None,
            spec: self.spec,
        }
    }
}

impl<S: Clone + Send + Sync + 'static> Operation<S> {
    /// What the work would do, for a tool that shows it before it does it. It gets the arguments of
    /// [`run`](OperationBuilder::run) and changes nothing.
    #[must_use]
    pub fn preview<P, Q, B, F, Fut>(mut self, f: F) -> Self
    where
        P: DeserializeOwned + Send + 'static,
        Q: DeserializeOwned + Send + 'static,
        B: DeserializeOwned + Send + 'static,
        F: Fn(S, OperationCx, Args<P, Q, B>) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, ApiError>> + Send + 'static,
    {
        self.preview = Some(handler(self.spec.clone(), Purpose::Preview, f));
        self
    }
}

/// An operation in the table of an [`Api`].
#[cfg_attr(
    not(feature = "mcp"),
    allow(dead_code, reason = "tools read the rest of it")
)]
pub(crate) struct Registered<S> {
    /// Also of one without a route of its own: then its path is not that of the application.
    pub(crate) route: Route<S>,
    pub(crate) rest: bool,
    pub(crate) idem: Idem,
    pub(crate) kept: Option<fn(&Value) -> Value>,
    pub(crate) preview: Option<MethodRouter<S>>,
    #[cfg(feature = "mcp")]
    pub(crate) tool: Option<crate::tools::McpBinding>,
}

/// The errors of a request with a key.
fn key_errors(idem: Idem) -> impl Iterator<Item = (u16, &'static str)> {
    use kit_idempotency::core::Refusal;
    Refusal::ALL
        .into_iter()
        .filter(move |refusal| match idem {
            Idem::None => false,
            Idem::Optional => *refusal != Refusal::KeyRequired,
            Idem::Required => true,
        })
        .map(|refusal| (refusal.status(), refusal.code()))
}

impl<S: Clone + Send + Sync + 'static> Api<S> {
    /// Adds operations: those with a route to the routes, those with a tool to the tools. [`Api::validate`] tells what does
    /// not fit together.
    #[must_use]
    pub fn operations(mut self, operations: Vec<Operation<S>>, rules: &OperationRules) -> Self {
        for Operation {
            spec,
            query,
            body,
            response,
            run,
            preview,
        } in operations
        {
            if let Some(problem) = problem(&spec, preview.is_some(), rules) {
                self.problems.push(format!("{}: {problem}", spec.id));
            }
            // One without a route is only looked up by its tool, whose router has this one path.
            let path = spec.rest.unwrap_or("/");
            let mut route = Route::new(spec.method, path, spec.id, spec.access, run(rules))
                .doc(spec.tag, spec.summary)
                .errors(spec.errors);
            route.description = spec.description;
            route.status = spec.status;
            route.query = query;
            route.body = body;
            route.response = (spec.status != 204).then_some(response);
            route.example = spec.example;
            route.if_match = spec.if_match == Some(true);
            route.if_match_optional = spec.if_match == Some(false);
            #[cfg(feature = "mcp")]
            {
                route.mcp = spec.tool.is_some();
                route.dangerous = spec.tool.as_ref().is_some_and(|tool| tool.is_dangerous());
            }
            #[cfg(not(feature = "mcp"))]
            {
                route.mcp = false;
            }
            if spec.rest.is_some() {
                self.routes.push(route.clone());
            }
            self.operations.push(Registered {
                route,
                rest: spec.rest.is_some(),
                idem: spec.idem,
                kept: spec.kept,
                preview: preview.map(|make| make(rules)),
                #[cfg(feature = "mcp")]
                tool: spec.tool,
            });
        }
        self
    }

    pub(crate) fn is_operation(&self, id: &str) -> bool {
        self.operations.iter().any(|o| o.route.operation_id == id)
    }

    /// Whether it is an operation that takes a key.
    pub(crate) fn takes_key(&self, id: &str) -> bool {
        let mut all = self.operations.iter();
        all.any(|o| o.route.operation_id == id && o.idem != Idem::None)
    }

    /// A name that two operations have, of those that are not in the table of routes, or two tools.
    pub(crate) fn repeated_operation<'a>(&'a self, ids: &mut BTreeSet<&'a str>) -> Option<String> {
        let mut inside = self.operations.iter().filter(|o| !o.rest);
        if let Some(twice) = inside.find(|o| !ids.insert(o.route.operation_id)) {
            return Some(format!(
                "duplicate operationId {}",
                twice.route.operation_id
            ));
        }
        #[cfg(feature = "mcp")]
        {
            let mut names = BTreeSet::new();
            let mut tools = self.operations.iter().filter_map(|o| o.tool.as_ref());
            if let Some(twice) = tools.find(|tool| !names.insert(tool.name())) {
                return Some(format!("duplicate tool {}", twice.name()));
            }
        }
        None
    }

    /// The codes that only operations have.
    pub(crate) fn key_codes(&self) -> impl Iterator<Item = &'static str> + '_ {
        let mounted = self.operations.iter().filter(|o| o.rest);
        mounted
            .flat_map(|o| key_errors(o.idem))
            .map(|(_, code)| code)
    }

    /// Adds to a described route what its operation says of keys.
    pub(crate) fn describe_key(&self, id: &str, described: &mut Value) {
        let registered = self.operations.iter().find(|o| o.route.operation_id == id);
        let Some(idem) = registered.map(|o| o.idem).filter(|i| *i != Idem::None) else {
            return;
        };
        if let Some(parameters) = described["parameters"].as_array_mut() {
            parameters.push(json!({
                "name": kit_idempotency::core::HEADER,
                "in": "header",
                "required": idem == Idem::Required,
                "description": "The same key and request run once; a repeated one gets the same answer",
                "schema": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": kit_idempotency::core::MAX_KEY,
                    "pattern": "^[!-~]+$",
                },
            }));
        }
        for (status, code) in key_errors(idem) {
            let response = &mut described["responses"][status.to_string()];
            if response.is_null() {
                *response = crate::openapi::error_response(status);
            }
            match response["x-error-codes"].as_array_mut() {
                Some(codes) => codes.push(code.into()),
                None => response["x-error-codes"] = json!([code]),
            }
        }
    }
}

/// What does not fit together.
fn problem(spec: &Spec, has_preview: bool, rules: &OperationRules) -> Option<&'static str> {
    if spec.idem != Idem::None && rules.idempotency.is_none() {
        return Some("it takes a key, and the rules have no place for keys");
    }
    if spec.idem != Idem::None && spec.method == Method::Get {
        return Some("a GET changes nothing and needs no key");
    }
    if spec.idem != Idem::None && spec.access == Access::Public {
        return Some("anybody may ask for it, so nobody owns its keys");
    }
    if spec.takes_path && path_params(spec.rest.unwrap_or_default()).is_empty() {
        return Some("it reads path parameters, and no route has them");
    }
    if spec.rate.is_some() && rules.limiter.is_none() {
        return Some("it has a rate class, and the rules have no limiter");
    }
    #[cfg(feature = "mcp")]
    if let Some(tool) = &spec.tool {
        return tool.problem(spec, has_preview);
    }
    if has_preview {
        return Some("it has a preview and no tool that shows it");
    }
    spec.rest
        .is_none()
        .then_some("it has neither a route nor a tool")
}
