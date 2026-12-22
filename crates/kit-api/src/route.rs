use axum::{Router, middleware, routing::MethodRouter};
use schemars::{JsonSchema, Schema, SchemaGenerator, generate::SchemaSettings};
use serde_json::Value;

use crate::access::{self, Access};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub fn lower(self) -> &'static str {
        match self {
            Method::Get => "get",
            Method::Post => "post",
            Method::Put => "put",
            Method::Patch => "patch",
            Method::Delete => "delete",
        }
    }

    pub fn changes(self) -> bool {
        self != Method::Get
    }
}

/// A function producing a JSON Schema for a Rust type, registering its definitions.
pub type SchemaRef = fn(&mut SchemaGenerator) -> Schema;

/// Shorthand to reference a type's schema: `schema::<T>`.
pub fn schema<T: JsonSchema>(g: &mut SchemaGenerator) -> Schema {
    g.subschema_for::<T>()
}

/// An error a route may return.
#[derive(Debug, Clone, Copy)]
pub struct ErrorSpec {
    pub status: u16,
    pub code: &'static str,
}

/// One endpoint, declared once.
pub struct Route<S> {
    pub method: Method,
    /// axum path syntax, e.g. `/api/v1/products/{id}`.
    pub path: &'static str,
    /// Stable, unique, camelCase.
    pub operation_id: &'static str,
    pub tag: &'static str,
    /// The `.doc` text. OpenAPI shows its first clause as `summary` and the whole text as
    /// `description`; MCP tools show the whole text.
    pub summary: &'static str,
    /// Long description set with [`Route::describe`]; wins over the `.doc` text in OpenAPI.
    pub description: Option<&'static str>,
    pub access: Access,
    pub query: Option<SchemaRef>,
    pub body: Option<SchemaRef>,
    /// The body may be omitted (the handler treats no body as the defaults).
    pub body_optional: bool,
    /// Success status (200/201/202/204) and its body schema (None for 204).
    pub status: u16,
    pub response: Option<SchemaRef>,
    /// Example of the success body; required for every route with a body (FrontEnd builds mocks).
    pub example: Option<fn() -> Value>,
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
            handler,
        }
    }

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

    #[must_use]
    pub fn query<T: JsonSchema>(mut self) -> Self {
        self.query = Some(schema::<T>);
        self
    }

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

    #[must_use]
    pub fn errors(mut self, errors: &'static [ErrorSpec]) -> Self {
        self.errors = errors;
        self
    }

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
}

/// The whole API: all modules' routes.
pub struct Api<S> {
    pub(crate) routes: Vec<Route<S>>,
    /// Components replaced when the document is built (see [`Api::key_component`]).
    pub(crate) overrides: Vec<(&'static str, serde_json::Value)>,
    /// String values replaced inside every example (see [`Api::example_text`]).
    pub(crate) example_texts: Vec<(&'static str, &'static str)>,
}

impl<S: Clone + Send + Sync + 'static> Default for Api<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: Clone + Send + Sync + 'static> Api<S> {
    pub fn new() -> Self {
        Self {
            routes: Vec::new(),
            overrides: Vec::new(),
            example_texts: Vec::new(),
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

    /// Checks invariants the contract depends on; call in a test and at startup.
    pub fn validate(&self) -> Result<(), String> {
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
        Ok(())
    }

    /// The axum router with per-route access checks. The auth layer that inserts
    /// [`crate::Principal`] must wrap this router.
    pub fn router(&self) -> Router<S> {
        let mut router = Router::new();
        for r in &self.routes {
            let access = r.access;
            let h = r
                .handler
                .clone()
                .route_layer(middleware::from_fn(move |req, next| {
                    access::check(access, req, next)
                }));
            router = router.route(r.path, h);
        }
        router
    }

    pub(crate) fn generator() -> SchemaGenerator {
        SchemaSettings::draft2020_12()
            .with(|s| s.definitions_path = "#/components/schemas".into())
            .into_generator()
    }
}
