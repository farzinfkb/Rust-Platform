//! The route table: every endpoint is declared once as a [`Route`]. From the table we build
//! the axum router (with access checks), the OpenAPI 3.1 document, and the action catalog the
//! MCP server and agents use. Schemas are derived from Rust types (schemars), never written by hand.

mod access;
pub mod cursor;
mod examples;
mod external;
pub mod idempotency;
mod inventory;
mod mcp;
mod names;
mod openapi;
#[cfg(feature = "operations")]
mod operation;
pub mod paging;
mod paths;
mod registry;
mod route;
#[cfg(feature = "testing")]
pub mod testing;
#[cfg(feature = "mcp")]
mod tools;

pub use access::{Access, Caller, Principal};
pub use cursor::{Cursor, CursorPage};
pub use external::ExternalDoc;
pub use idempotency::{IdempotencyKey, RequiredIdempotencyKey};
pub use inventory::RouteEntry;
pub use mcp::{DENIED_WORDS, McpTool, mcp_name_denied};
pub use openapi::{ApiInfo, CatalogEntry};
#[cfg(feature = "operations")]
pub use operation::{
    Args, Idem, OnOperation, Operation, OperationBuilder, OperationCx, OperationRecord,
    OperationRules, RateLimiter,
};
pub use paging::{Page, PageQuery};
pub use registry::KeyRegistry;
pub use route::{Api, ErrorSpec, Method, Route, SchemaRef};
#[cfg(feature = "mcp")]
pub use tools::{McpBinding, RouteTools, ToolRequest};
