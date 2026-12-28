//! What clients can read beside the tools.

use async_trait::async_trait;
use kit_http::ApiError;
use serde_json::{Map, Value};

use crate::call::CallCx;
use crate::core::{Prompt, PromptResult, Resource, ResourceContents, ResourceTemplate};

/// Gives the resources of an application.
#[async_trait]
pub trait ResourceHost: Send + Sync {
    /// Those with a fixed address.
    fn list(&self, cx: &CallCx) -> Vec<Resource>;

    /// Those whose addresses follow a pattern.
    fn templates(&self, _cx: &CallCx) -> Vec<ResourceTemplate> {
        Vec::new()
    }

    /// What is at an address. `None`: nothing.
    ///
    /// The address is what the client sent, whether [`list`](Self::list) has it or not: an address of a template is in no
    /// list. So this method checks itself that the caller may read it, and answers `None` if not.
    ///
    /// # Errors
    ///
    /// It could not be read.
    async fn read(&self, cx: &CallCx, uri: &str)
    -> Result<Option<Vec<ResourceContents>>, ApiError>;
}

/// Gives the prompts of an application.
#[async_trait]
pub trait PromptHost: Send + Sync {
    /// Those that the caller may use.
    fn list(&self, cx: &CallCx) -> Vec<Prompt>;

    /// One of them, with its gaps filled in. Only a name that [`list`](Self::list) has for this caller gets here. `None`: it
    /// is gone by now.
    ///
    /// # Errors
    ///
    /// It cannot be filled in with these arguments.
    async fn get(
        &self,
        cx: &CallCx,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<Option<PromptResult>, ApiError>;
}
