//! The route table: every endpoint is declared once as a [`Route`]. From the table we build
//! the axum router (with access checks), the OpenAPI 3.1 document, and the action catalog the
//! MCP server and agents use. Schemas are derived from Rust types (schemars), never written by hand.

mod access;
pub mod cursor;
mod examples;
pub mod idempotency;
mod mcp;
mod openapi;
pub mod paging;
mod paths;
mod registry;
mod route;

pub use access::{Access, Caller, Principal};
pub use cursor::{Cursor, CursorPage};
pub use idempotency::{IdempotencyKey, RequiredIdempotencyKey};
pub use mcp::{DENIED_WORDS, McpTool, mcp_name_denied};
pub use openapi::{ApiInfo, CatalogEntry};
pub use paging::{Page, PageQuery};
pub use registry::KeyRegistry;
pub use route::{Api, ErrorSpec, Method, Route, SchemaRef};
