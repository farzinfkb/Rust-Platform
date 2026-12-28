use axum::{Router, middleware, routing::MethodRouter};
use schemars::{JsonSchema, Schema, SchemaGenerator, generate::SchemaSettings};
use serde_json::Value;

use crate::{
    access::{self, Access},
    paths,
};

/// HTTP method of a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Method {
    /// `GET`: the only method treated as read-only.
    Get,
    /// `POST`: a new [`Route`] with it answers 201 by default.
    Post,
    /// `PUT`.
    Put,
    /// `PATCH`.
    Patch,
    /// `DELETE`: a new [`Route`] with it is marked dangerous by default.
    Delete,
}

impl Method {
    /// The lower-case name, as used for OpenAPI path item keys.
    pub fn lower(self) -> &'static str {
        match self {
            Method::Get => "get",
            Method::Post => "post",
            Method::Put => "put",
            Method::Patch => "patch",
            Method::Delete => "delete",
        }
    }

    /// The name as it is sent.
    pub fn upper(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
        }
    }

    /// Whether the method changes state (anything but `GET`); such routes document the CSRF header
    /// and a 403 `csrf_failed`, unless [`Route::no_csrf`] says otherwise.
    pub fn changes(self) -> bool {
        self != Method::Get
    }
}

/// A function producing a JSON Schema for a Rust type, registering its definitions.
pub type SchemaRef = fn(&mut SchemaGenerator) -> Schema;

/// Shorthand to reference a type's schema: `schema::<T>`.
pub(crate) fn schema<T: JsonSchema>(g: &mut SchemaGenerator) -> Schema {
    g.subschema_for::<T>()
}

/// An error a route may return.
#[derive(Debug, Clone, Copy)]
pub struct ErrorSpec {
    /// HTTP status of the error response.
    pub status: u16,
    /// Stable machine-readable code, listed under that status and in the `ErrorCode` enum.
    pub code: &'static str,
}

/// One endpoint, declared once.
///
/// ```
/// use axum::routing::get;
/// use kit_api::{Access, Api, Method, Route};
///
/// let ping: Route<()> = Route::new(
///     Method::Get,
///     "/api/v1/ping",
///     "ping",
///     Access::Public,
///     get(|| async { "pong" }),
/// )
/// .doc("health", "Check that the server answers")
/// .returns::<String>(200, || serde_json::json!("pong"));
///
/// assert!(Api::new().module(vec![ping]).validate().is_ok());
/// ```
#[derive(Clone)]
pub struct Route<S> {
    /// HTTP method; together with `path` it must be unique.
    pub method: Method,
    /// axum path syntax, e.g. `/api/v1/products/{id}`. OpenAPI shows a catch-all `{*rest}` as
    /// `{rest}`.
    pub path: &'static str,
    /// Stable, unique, camelCase.
    pub operation_id: &'static str,
    /// OpenAPI tag grouping the route; [`Api::validate`] rejects an empty one.
    pub tag: &'static str,
    /// The `.doc` text. OpenAPI shows its first clause as `summary` and the whole text as
    /// `description`; MCP tools show the whole text.
    pub summary: &'static str,
    /// Long description set with [`Route::describe`]; wins over the `.doc` text in OpenAPI.
    pub description: Option<&'static str>,
    /// Who may call the route; enforced by [`Api::router`].
    pub access: Access,
    /// Query string type; OpenAPI lists each of its properties as a separate parameter.
    pub query: Option<SchemaRef>,
    /// JSON request body type; `None` when the route reads no body.
    pub body: Option<SchemaRef>,
    /// The body may be omitted (the handler treats no body as the defaults).
    pub body_optional: bool,
    /// Success status (200, 201, 202, 204 or 302) and its body schema (none for 204 and 302).
    pub status: u16,
    /// Success body type; `None` when there is no body.
    pub response: Option<SchemaRef>,
    /// Example of the success body; required for every route with a body (FrontEnd builds mocks).
    pub example: Option<fn() -> Value>,
    /// The route's own error responses, see [`Route::errors`].
    pub errors: &'static [ErrorSpec],
    /// Accepts `Idempotency-Key`.
    pub idempotent: bool,
    /// Refuses a request without `Idempotency-Key` (422); implies `idempotent`.
    pub idempotency_required: bool,
    /// Answers `If-None-Match` with 304 and sends `ETag` on success.
    pub conditional_get: bool,
    /// Requires `If-Match` (optimistic concurrency).
    pub if_match: bool,
    /// Accepts `If-Match` but works without it (documented as an optional header).
    pub if_match_optional: bool,
    /// Destructive for MCP: tools need `confirm=true`.
    pub dangerous: bool,
    /// False when the response carries secrets: never exposed as an MCP tool.
    pub mcp: bool,
    /// The success body is a `text/event-stream`; `response` then describes one event's JSON.
    pub stream: bool,
    /// The success body is a `text/csv` file download; `example` is a short sample of its text.
    pub csv: bool,
    /// The success body is, or with `response` can also be, an HTML page. See [`Route::html_page`].
    pub html: bool,
    /// False when the host's CSRF check lets the route through, see [`Route::no_csrf`].
    pub csrf: bool,
    /// The axum handler for `method`; [`Api::router`] wraps it in the access check.
    pub handler: MethodRouter<S>,
}

impl<S> Route<S> {
    /// A route with the common defaults; set the rest with struct update syntax or the setters.
    pub fn new(
        method: Method,
        path: &'static str,
        operation_id: &'static str,
        access: Access,
        handler: MethodRouter<S>,
    ) -> Self {
        Self {
            method,
            path,
            operation_id,
            tag: "",
            summary: "",
            description: None,
            access,
            query: None,
            body: None,
            body_optional: false,
            status: if method == Method::Post { 201 } else { 200 },
            response: None,
            example: None,
            errors: &[],
            idempotent: false,
            idempotency_required: false,
            conditional_get: false,
            if_match: false,
            if_match_optional: false,
            dangerous: method == Method::Delete,
            mcp: true,
            stream: false,
            csv: false,
            html: false,
            csrf: true,
            handler,
        }
    }

    /// Sets the OpenAPI tag and the doc text (`summary`); [`Api::validate`] requires both.
    #[must_use]
    pub fn doc(mut self, tag: &'static str, summary: &'static str) -> Self {
        self.tag = tag;
        self.summary = summary;
        self
    }

    /// An explicit long OpenAPI `description` (the `.doc` text then only gives the summary).
    #[must_use]
    pub fn describe(mut self, description: &'static str) -> Self {
        self.description = Some(description);
        self
    }

    /// Declares the query string type `T`.
    #[must_use]
    pub fn query<T: JsonSchema>(mut self) -> Self {
        self.query = Some(schema::<T>);
        self
    }

    /// Declares a required JSON request body of type `T`; 413 `payload_too_large` and 422
    /// `validation_failed` are documented with it.
    #[must_use]
    pub fn body<T: JsonSchema>(mut self) -> Self {
        self.body = Some(schema::<T>);
        self
    }

    /// Like [`Route::body`], but the request may send no body at all.
    #[must_use]
    pub fn optional_body<T: JsonSchema>(mut self) -> Self {
        self.body = Some(schema::<T>);
        self.body_optional = true;
        self
    }

    /// Declares the success status, the JSON body type `T` and an example of that body.
    #[must_use]
    pub fn returns<T: JsonSchema>(mut self, status: u16, example: fn() -> Value) -> Self {
        self.status = status;
        self.response = Some(schema::<T>);
        self.example = Some(example);
        self
    }

    /// The success response is `text/event-stream` (SSE). `T` is the JSON each event's `data:`
    /// line carries; OpenAPI cannot model a stream, so it lists the media type with that schema.
    #[must_use]
    pub fn event_stream<T: JsonSchema>(mut self, example: fn() -> Value) -> Self {
        self.status = 200;
        self.response = Some(schema::<T>);
        self.example = Some(example);
        self.stream = true;
        self
    }

    /// The success response is a streamed `text/csv` download (`example` returns a JSON string
    /// holding a few lines of it).
    #[must_use]
    pub fn csv_download(mut self, example: fn() -> Value) -> Self {
        self.status = 200;
        self.response = Some(schema::<String>);
        self.example = Some(example);
        self.csv = true;
        self
    }

    /// The success answer is an HTML page for a browser. Beside [`Route::returns`] both types are
    /// documented; alone, the route's own errors are pages too.
    #[must_use]
    pub fn html_page(mut self) -> Self {
        self.status = 200;
        self.html = true;
        self
    }

    /// The success answer is `204 No Content`.
    #[must_use]
    pub fn no_content(mut self) -> Self {
        self.status = 204;
        self.response = None;
        self
    }

    /// The success answer is a `302 Found` redirect with no body (browser flows such as OAuth
    /// start and callback routes).
    #[must_use]
    pub fn redirect(mut self) -> Self {
        self.status = 302;
        self.response = None;
        self
    }

    /// Sets the route's own error responses, replacing earlier ones. Those implied by access, body
    /// and precondition flags are documented without being listed here.
    #[must_use]
    pub fn errors(mut self, errors: &'static [ErrorSpec]) -> Self {
        self.errors = errors;
        self
    }

    /// Documents an optional `Idempotency-Key` header, with 422 `validation_failed` for a malformed
    /// key. The handler implements the behaviour (see
    /// [`crate::idempotency`]).
    #[must_use]
    pub fn idempotent(mut self) -> Self {
        self.idempotent = true;
        self
    }

    /// `Idempotency-Key` must be sent: documented as a required header, a missing key is 422
    /// `validation_failed` (`field_required` on `Idempotency-Key`). The handler enforces it.
    #[must_use]
    pub fn idempotent_required(mut self) -> Self {
        self.idempotent = true;
        self.idempotency_required = true;
        self
    }

    /// The route reads `If-None-Match`: documented as an optional header, with 304 Not Modified
    /// and an `ETag` header on the success response. The handler does the comparison.
    #[must_use]
    pub fn conditional_get(mut self) -> Self {
        self.conditional_get = true;
        self
    }

    /// Documents a required `If-Match` header with 412 and 428 answers. The handler does the
    /// comparison.
    #[must_use]
    pub fn if_match(mut self) -> Self {
        self.if_match = true;
        self
    }

    /// `If-Match` is honoured when sent but not required: documented as an optional header and
    /// never answered with 428 (412 `precondition_failed` is documented for it).
    #[must_use]
    pub fn if_match_optional(mut self) -> Self {
        self.if_match_optional = true;
        self
    }

    /// Overrides whether the action is destructive (by default only `DELETE` routes are).
    #[must_use]
    pub fn dangerous(mut self, yes: bool) -> Self {
        self.dangerous = yes;
        self
    }

    /// The response carries secrets (decrypted credentials and the like): the route stays out of
    /// the MCP tool catalog and agents can never call it.
    #[must_use]
    pub fn no_mcp(mut self) -> Self {
        self.mcp = false;
        self
    }

    /// The request proves itself with something no browser adds on its own (a signed token in the
    /// path, a webhook signature), so it carries no CSRF header. This is documentation: the host's
    /// CSRF middleware has to let the path through as well.
    #[must_use]
    pub fn no_csrf(mut self) -> Self {
        self.csrf = false;
        self
    }

    pub(crate) fn needs_csrf(&self) -> bool {
        self.csrf && self.method.changes()
    }
}

/// The handler behind its access check.
pub(crate) fn guarded<S: Clone + Send + Sync + 'static>(
    access: Access,
    handler: &MethodRouter<S>,
) -> MethodRouter<S> {
    let check = middleware::from_fn(move |req, next| access::check(access, req, next));
    handler.clone().route_layer(check)
}

/// The whole API: all modules' routes.
///
/// ```
/// use kit_api::{Api, ApiInfo};
///
/// let api: Api<()> = Api::new().module(Vec::new());
/// api.validate()?;
/// let document = api.openapi(&ApiInfo {
///     title: "Example",
///     version: "1.0.0",
///     description: "",
/// });
/// let router = api.router();
/// assert_eq!(document["openapi"], "3.1.0");
/// # Ok::<(), String>(())
/// ```
pub struct Api<S> {
    pub(crate) routes: Vec<Route<S>>,
    /// Components replaced when the document is built (see [`Api::key_component`]).
    pub(crate) overrides: Vec<(&'static str, serde_json::Value)>,
    /// String values replaced inside every example (see [`Api::example_text`]).
    pub(crate) example_texts: Vec<(&'static str, &'static str)>,
    pub(crate) names: crate::names::Names,
    #[cfg(feature = "operations")]
    pub(crate) operations: Vec<crate::operation::Registered<S>>,
    /// What [`Api::validate`] says of the operations.
    #[cfg(feature = "operations")]
    pub(crate) problems: Vec<String>,
}

impl<S: Clone + Send + Sync + 'static> Default for Api<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: Clone + Send + Sync + 'static> Api<S> {
    /// An API without routes.
    pub fn new() -> Self {
        Self {
            routes: Vec::new(),
            overrides: Vec::new(),
            example_texts: Vec::new(),
            names: crate::names::Names::default(),
            #[cfg(feature = "operations")]
            operations: Vec::new(),
            #[cfg(feature = "operations")]
            problems: Vec::new(),
        }
    }

    /// Adds a module's routes.
    #[must_use]
    pub fn module(mut self, routes: Vec<Route<S>>) -> Self {
        self.routes.extend(routes);
        self
    }

    /// Replaces every string value equal to `from` inside response examples with `to`, so an app
    /// can show its own name where shared modules use a neutral placeholder.
    #[must_use]
    pub fn example_text(mut self, from: &'static str, to: &'static str) -> Self {
        self.example_texts.push((from, to));
        self
    }

    /// Opt-in: replaces the existing component `reg.name()` with the registry's closed enum when
    /// the OpenAPI document is built. [`Api::validate_components`] fails if no such component
    /// exists, so a registry never adds a new type to the generated client.
    #[must_use]
    pub fn key_component<M>(mut self, reg: &crate::KeyRegistry<M>) -> Self {
        self.overrides.push((reg.name(), reg.schema()));
        self
    }

    /// Checks invariants the contract depends on; call in a test and at startup, before
    /// [`Api::router`].
    ///
    /// # Errors
    ///
    /// A text naming the first route at fault: a repeated `operationId` or method and path, a path
    /// the router does not take, two paths it cannot tell apart (`/a/{id}` and `/a/{slug}`), a
    /// response without an example, a missing tag or summary, or a misplaced
    /// [`conditional_get`](Route::conditional_get). Of an operation also what does not fit together in it.
    pub fn validate(&self) -> Result<(), String> {
        #[cfg(feature = "operations")]
        if let Some(problem) = self.problems.first() {
            return Err(problem.clone());
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut keys = std::collections::BTreeSet::new();
        for r in &self.routes {
            if !ids.insert(r.operation_id) {
                return Err(format!("duplicate operationId {}", r.operation_id));
            }
            if !keys.insert((r.path, r.method)) {
                return Err(format!("duplicate route {:?} {}", r.method, r.path));
            }
            if !r.path.starts_with('/') {
                return Err(format!("{}: path must start with /", r.operation_id));
            }
            if r.response.is_some() && r.example.is_none() {
                return Err(format!("{}: response without example", r.operation_id));
            }
            if r.summary.is_empty() || r.tag.is_empty() {
                return Err(format!("{}: missing tag/summary", r.operation_id));
            }
            if r.conditional_get && r.method != Method::Get {
                return Err(format!(
                    "{}: conditional_get on a non-GET route",
                    r.operation_id
                ));
            }
        }
        #[cfg(feature = "operations")]
        if let Some(repeated) = self.repeated_operation(&mut ids) {
            return Err(repeated);
        }
        paths::check(self.routes.iter().map(|r| r.path))
    }

    /// The axum router with per-route access checks. The auth layer that inserts
    /// [`crate::Principal`] must wrap this router.
    ///
    /// # Panics
    ///
    /// When axum refuses a path, two paths conflict or a method and path repeat;
    /// [`Api::validate`] reports these as errors.
    pub fn router(&self) -> Router<S> {
        let mut router = Router::new();
        for r in &self.routes {
            router = router.route(r.path, guarded(r.access, &r.handler));
        }
        router
    }

    pub(crate) fn settings() -> SchemaSettings {
        SchemaSettings::draft2020_12().with(|s| s.definitions_path = "#/components/schemas".into())
    }

    pub(crate) fn generator() -> SchemaGenerator {
        Self::settings().into_generator()
    }
}
