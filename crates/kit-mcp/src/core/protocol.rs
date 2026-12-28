use std::fmt;

use serde::Serialize;
use serde_json::{Map, Value, json};

/// The versions that this server speaks, the newest first. Older ones make a server take several calls in one message,
/// which would slip past limits and logs that count messages.
pub const PROTOCOL_VERSIONS: [&str; 2] = ["2025-11-25", "2025-06-18"];

/// The body is no JSON.
pub const PARSE_ERROR: i32 = -32700;
/// The JSON is no message.
pub const INVALID_REQUEST: i32 = -32600;
/// The server does not have the method.
pub const METHOD_NOT_FOUND: i32 = -32601;
/// The method cannot run with these parameters.
pub const INVALID_PARAMS: i32 = -32602;
/// The server failed.
pub const INTERNAL: i32 = -32603;
/// There is no such resource.
pub const RESOURCE_NOT_FOUND: i32 = -32002;

/// The version to speak with a client that asks for `asked`: that one, or else the newest.
pub fn negotiate(asked: Option<&str>) -> &'static str {
    PROTOCOL_VERSIONS
        .into_iter()
        .find(|known| Some(*known) == asked)
        .unwrap_or(PROTOCOL_VERSIONS[0])
}

/// The id of a request, which its answer repeats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum RpcId {
    /// A text.
    Text(String),
    /// A whole number.
    Number(i64),
    /// None could be read.
    Null,
}

impl RpcId {
    fn read(value: &Value) -> Option<Self> {
        match value {
            Value::String(id) => Some(Self::Text(id.clone())),
            Value::Number(id) => id.as_i64().map(Self::Number),
            _ => None,
        }
    }
}

/// A call that waits for an answer.
#[derive(Clone, PartialEq)]
pub struct RpcRequest {
    /// Its id.
    pub id: RpcId,
    /// What it calls.
    pub method: String,
    /// With what; empty if it did not say.
    pub params: Map<String, Value>,
}

/// Without what the client sent: the method can be anything too.
impl fmt::Debug for RpcRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcRequest")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// What a body is.
#[derive(Debug, Clone, PartialEq)]
pub enum Classified {
    /// A call.
    Request(RpcRequest),
    /// Something the client tells, by its method. Nobody waits for an answer.
    Notification(String),
    /// An answer to a question that this server never asks.
    Response,
    /// None of these.
    Invalid {
        /// The id, if there is one to answer to.
        id: RpcId,
        /// What is wrong with it.
        reason: &'static str,
    },
}

/// Tells what a body is. Several messages in an array are [`Classified::Invalid`].
pub fn classify(body: Value) -> Classified {
    let invalid = |id, reason| Classified::Invalid { id, reason };
    let mut body = match body {
        Value::Object(body) => body,
        Value::Array(_) => {
            return invalid(RpcId::Null, "Send one message per request, not a batch.");
        }
        _ => return invalid(RpcId::Null, "Not a JSON-RPC 2.0 message."),
    };
    if body.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return invalid(RpcId::Null, "Not a JSON-RPC 2.0 message.");
    }
    let given = body.remove("id");
    let id = given.as_ref().and_then(RpcId::read);
    let params = match body.remove("params") {
        None => Map::new(),
        Some(Value::Object(params)) => params,
        Some(_) => return invalid(id.unwrap_or(RpcId::Null), "params must be an object."),
    };
    match (body.remove("method"), given, id) {
        (Some(Value::String(method)), None, _) => Classified::Notification(method),
        (Some(Value::String(method)), Some(_), Some(id)) => {
            Classified::Request(RpcRequest { id, method, params })
        }
        (Some(Value::String(_)), Some(_), None) => {
            invalid(RpcId::Null, "id must be a string or an integer.")
        }
        (None, Some(_), _) if body.contains_key("result") || body.contains_key("error") => {
            Classified::Response
        }
        (_, _, id) => invalid(id.unwrap_or(RpcId::Null), "A request needs a method."),
    }
}

/// Why a call has no result.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct RpcError {
    /// One of the codes of this module.
    pub code: i32,
    /// For the developer of the client.
    pub message: String,
    /// For the client.
    pub data: Option<Value>,
}

impl RpcError {
    /// One without data.
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// With data for the client.
    #[must_use]
    pub fn data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

/// The message that answers a call.
pub fn rpc_result(id: &RpcId, result: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// The message that says why a call has no result.
pub fn rpc_error(id: &RpcId, error: &RpcError) -> Value {
    let mut body = json!({"code": error.code, "message": error.message});
    if let Some(data) = &error.data {
        body["data"] = data.clone();
    }
    json!({"jsonrpc": "2.0", "id": id, "error": body})
}

/// How the server introduces itself.
#[derive(Debug, Clone, Serialize)]
pub struct ServerInfo {
    /// For programs.
    pub name: String,
    /// For people.
    pub title: String,
    /// Of the application.
    pub version: String,
}

/// Something to read, at a fixed address.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Resource {
    /// Its address.
    pub uri: String,
    /// For programs.
    pub name: String,
    /// For people.
    pub title: String,
    /// What it holds.
    pub description: String,
    /// Such as `text/markdown`.
    pub mime_type: String,
}

/// Many things to read, whose addresses follow one pattern.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceTemplate {
    /// The pattern (RFC 6570).
    pub uri_template: String,
    /// For programs.
    pub name: String,
    /// For people.
    pub title: String,
    /// What they hold.
    pub description: String,
    /// Such as `text/markdown`.
    pub mime_type: String,
}

/// What a resource says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceContents {
    /// Its address.
    pub uri: String,
    /// Such as `text/markdown`.
    pub mime_type: String,
    /// The text.
    pub text: String,
}

/// A text that a person can start a conversation with.
#[derive(Debug, Clone, Serialize)]
pub struct Prompt {
    /// For programs.
    pub name: String,
    /// For people.
    pub title: String,
    /// What it is for.
    pub description: String,
    /// What to fill in.
    pub arguments: Vec<PromptArgument>,
}

/// A gap in a prompt.
#[derive(Debug, Clone, Serialize)]
pub struct PromptArgument {
    /// Its name.
    pub name: String,
    /// What belongs there.
    pub description: String,
    /// Whether it must be filled in.
    pub required: bool,
}

/// A prompt whose gaps are filled in.
#[derive(Debug, Clone, Serialize)]
pub struct PromptResult {
    /// What it is for.
    pub description: String,
    /// What it says.
    pub messages: Vec<PromptMessage>,
}

/// One message of a prompt.
#[derive(Debug, Clone, Serialize)]
pub struct PromptMessage {
    role: &'static str,
    content: Value,
}

impl PromptMessage {
    /// In the words of the person.
    pub fn user(text: impl Into<String>) -> Self {
        Self::new("user", text.into())
    }

    /// In the words of the model.
    pub fn assistant(text: impl Into<String>) -> Self {
        Self::new("assistant", text.into())
    }

    fn new(role: &'static str, text: String) -> Self {
        Self {
            role,
            content: json!({"type": "text", "text": text}),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_known_version_is_kept_and_another_becomes_the_newest() {
        assert_eq!(negotiate(Some("2025-06-18")), "2025-06-18");
        assert_eq!(negotiate(Some("2025-11-25")), "2025-11-25");
        for other in [None, Some("2025-03-26"), Some("2024-11-05"), Some("")] {
            assert_eq!(negotiate(other), "2025-11-25");
        }
    }

    #[test]
    fn messages_are_told_apart() {
        let call = |id: Value| json!({"jsonrpc": "2.0", "id": id, "method": "ping"});
        for (id, read) in [
            (json!("a"), RpcId::Text("a".into())),
            (json!(-7), RpcId::Number(-7)),
        ] {
            assert_eq!(
                classify(call(id)),
                Classified::Request(RpcRequest {
                    id: read,
                    method: "ping".into(),
                    params: Map::new()
                })
            );
        }
        assert_eq!(
            classify(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})),
            Classified::Notification("notifications/initialized".into())
        );
        for answer in [
            json!({"jsonrpc": "2.0", "id": 1, "result": {}}),
            json!({"jsonrpc": "2.0", "id": 1, "error": {}}),
        ] {
            assert_eq!(classify(answer), Classified::Response);
        }
    }

    #[test]
    fn what_is_no_message_is_answered_to_the_id_it_has() {
        for (body, id) in [
            (
                json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}]),
                RpcId::Null,
            ),
            (json!("ping"), RpcId::Null),
            (json!({"id": 1, "method": "ping"}), RpcId::Null),
            (
                json!({"jsonrpc": "1.0", "id": 1, "method": "ping"}),
                RpcId::Null,
            ),
            (
                json!({"jsonrpc": "2.0", "id": 1.5, "method": "ping"}),
                RpcId::Null,
            ),
            (
                json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
                RpcId::Null,
            ),
            (
                json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": [1]}),
                RpcId::Number(1),
            ),
            (
                json!({"jsonrpc": "2.0", "id": 1, "method": 7}),
                RpcId::Number(1),
            ),
            (json!({"jsonrpc": "2.0", "id": 1}), RpcId::Number(1)),
            (json!({"jsonrpc": "2.0"}), RpcId::Null),
        ] {
            let told = body.to_string();
            match classify(body) {
                Classified::Invalid { id: got, .. } => assert_eq!(got, id, "{told}"),
                other => panic!("{told}: {other:?}"),
            }
        }
    }

    #[test]
    fn answers_have_the_form_of_the_protocol() {
        assert_eq!(
            rpc_result(&RpcId::Number(1), &json!({})),
            json!({"jsonrpc": "2.0", "id": 1, "result": {}})
        );
        let error = RpcError::new(RESOURCE_NOT_FOUND, "gone");
        assert_eq!(
            rpc_error(&RpcId::Null, &error),
            json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32002, "message": "gone"}})
        );
        let error = error.data(json!({"uri": "x"}));
        assert_eq!(rpc_error(&RpcId::Null, &error)["error"]["data"]["uri"], "x");
    }
}
