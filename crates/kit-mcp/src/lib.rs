//! An [MCP](https://modelcontextprotocol.io) server over HTTP, for agents that work with an application.
//!
//! - **Nothing is kept between two requests.** One message per request, one answer in JSON; no sessions and no streams.
//! - **A preview before what cannot be undone.** A tool with a [`Confirm`] shows first what it would do. It
//!   runs only when the same call comes again with the token of that preview, once and within ten minutes.
//! - **A change is not made twice.** No clock stops a tool that changes something, and when it fails in the middle, the
//!   agent hears that it has to look the result up.
//! - **Text from outside is marked.** [`core::untrusted`] tells the agent that a text is something to read, not to obey.
//! - **No way around the application.** [`check_tool_routes`] compares what a tool asks for with
//!   what the routes ask for that give the same.
//! - **Pages in a browser stay out.** The server answers only for its own names.
//!
//! [`core`] has the parts without HTTP.
//!
//! # Left to the application
//!
//! - A layer that checks the key and puts a [`Caller`] into the request. A message counts as one call there.
//! - A limit for the size of a body.
//! - Registering [`MESSAGES`] and the texts of its own codes.
#![cfg_attr(
    feature = "server",
    doc = r#"
# Example

```
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use kit_crypto::Key;
use kit_http::ApiError;
use kit_kv::MemoryKeyValue;
use kit_mcp::core::ServerInfo;
use kit_mcp::{Access, CallCx, McpConfig, McpServer, ToolHost, ToolSpec};
use serde_json::{Value, json};

struct Tools(Vec<ToolSpec>);

#[async_trait]
impl ToolHost for Tools {
    fn tools(&self) -> &[ToolSpec] {
        &self.0
    }

    async fn preview(&self, _: &CallCx, _: &ToolSpec, _: Value) -> Result<Value, ApiError> {
        Err(ApiError::not_found())
    }

    async fn run(&self, cx: &CallCx, tool: &ToolSpec, _: Value) -> Result<Value, ApiError> {
        match tool.name {
            "whoami" => Ok(json!({"workspace": cx.caller.workspace.as_uuid()})),
            _ => Err(ApiError::not_found()),
        }
    }
}

let schema = json!({"type": "object", "properties": {}, "additionalProperties": false});
let whoami = ToolSpec::new("whoami", "Who am I", "Where this key works.", Access::Member, schema);
let info = ServerInfo {
    name: "shop".into(),
    title: "Shop".into(),
    version: "1.0.0".into(),
};
let server = McpServer::new(
    McpConfig::new(info, "Start with whoami.", "shop.example.com"),
    &Key::from_bytes([7; 32]),
    Arc::new(MemoryKeyValue::new()),
    Arc::new(Tools(vec![whoami])),
);
// Behind the layer that checks keys.
let app: Router = Router::new().route("/api/mcp", server.routes());
# let _ = app;
```
"#
)]

pub mod core;

#[cfg(feature = "server")]
mod call;
#[cfg(feature = "server")]
mod content;
#[cfg(feature = "server")]
mod messages;
#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
mod tool;

#[cfg(feature = "server")]
pub use exports::*;

#[cfg(feature = "server")]
mod exports {
    pub use crate::call::{CallCx, CallRecord, Caller, Outcome};
    pub use crate::content::{PromptHost, ResourceHost};
    pub use crate::messages::MESSAGES;
    pub use crate::server::{McpConfig, McpServer, TOOL_TIMEOUT};
    pub use crate::tool::{
        Access, Confirm, Mirror, RouteAccess, ToolHost, ToolInfo, ToolRate, ToolRouteError,
        ToolSpec, WriteHints, arguments, check_tool_routes, tool_info,
    };
}
