//! What a tool is, and who runs it.

use std::collections::HashSet;
use std::time::Duration;

use async_trait::async_trait;
use kit_http::ApiError;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::call::{CallCx, Caller};
use crate::core::cut;

/// Who may call a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Every key of the workspace.
    Member,
    /// A key with this permission.
    Permission(&'static str),
}

impl Access {
    /// `member`, or the permission.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Member => "member",
            Self::Permission(permission) => permission,
        }
    }

    pub(crate) fn allows(self, caller: &Caller) -> bool {
        match self {
            Self::Member => true,
            Self::Permission(permission) => caller.has(permission),
        }
    }
}

/// When a tool shows a preview first, and runs only when the call comes again with the token of that preview.
#[derive(Debug, Clone, Copy)]
pub enum Confirm {
    /// Never.
    Never,
    /// Always.
    Always,
    /// When the arguments ask for something that only a person should start. The function gets them before the tool has
    /// looked at them: let it say yes to what it does not understand.
    When(fn(&Value) -> bool),
}

impl Confirm {
    /// `never`, `always` or `conditional`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::Always => "always",
            Self::When(_) => "conditional",
        }
    }

    pub(crate) fn needed(self, args: &Value) -> bool {
        match self {
            Self::Never => false,
            Self::Always => true,
            Self::When(asks) => asks(args),
        }
    }
}

/// What clients may know of a tool that changes something.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "three independent hints of the protocol"
)]
pub struct WriteHints {
    /// It takes something away.
    pub destructive: bool,
    /// The same call again changes nothing more.
    pub idempotent: bool,
    /// It reaches people or systems outside.
    pub open_world: bool,
}

/// How often a key may call a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolRate {
    /// Tools with the same counter share the limit.
    pub counter: &'static str,
    /// So many calls.
    pub limit: u32,
    /// In this time, which begins with the first of them.
    pub per: Duration,
    /// The code of the refusal, which has status 429.
    pub code: &'static str,
}

/// A route of the application that gives the same answer as a tool, or makes the same change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mirror {
    /// Such as `GET`.
    pub method: &'static str,
    /// Such as `/api/contacts/{id}`.
    pub path: &'static str,
    /// What the route asks for: [`Access::as_str`] of the tool if it is `None`.
    pub access: Option<&'static str>,
}

/// A tool as clients see it, and the rules that the server holds its calls to.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ToolSpec {
    /// For programs.
    pub name: &'static str,
    /// For people.
    pub title: &'static str,
    /// For the agent.
    pub description: String,
    /// Who may call it.
    pub access: Access,
    /// JSON Schema of the arguments: an object. The two fields of a confirm are added where they belong.
    pub input_schema: Value,
    /// `None`: it changes nothing.
    pub write: Option<WriteHints>,
    /// Whether it shows a preview first.
    pub confirm: Confirm,
    /// For [`check_tool_routes`].
    pub mirrors: Vec<Mirror>,
    /// How often a key may call it.
    pub rate: Option<ToolRate>,
    /// What the record of a call keeps of the arguments. `None`: all of them.
    pub kept_args: Option<fn(&Value) -> Value>,
}

impl ToolSpec {
    /// A tool that changes nothing.
    pub fn new(
        name: &'static str,
        title: &'static str,
        description: impl Into<String>,
        access: Access,
        input_schema: Value,
    ) -> Self {
        Self {
            name,
            title,
            description: description.into(),
            access,
            input_schema,
            write: None,
            confirm: Confirm::Never,
            mirrors: Vec::new(),
            rate: None,
            kept_args: None,
        }
    }

    /// It changes something. Such a call runs to its end, however long it takes and even if the client is gone.
    #[must_use]
    pub const fn writes(mut self, hints: WriteHints) -> Self {
        self.write = Some(hints);
        self
    }

    /// When it shows a preview first.
    #[must_use]
    pub const fn confirm(mut self, confirm: Confirm) -> Self {
        self.confirm = confirm;
        self
    }

    /// Adds a route that gives the same and asks for the same as the tool.
    #[must_use]
    pub fn mirrors(mut self, method: &'static str, path: &'static str) -> Self {
        self.mirrors.push(Mirror {
            method,
            path,
            access: None,
        });
        self
    }

    /// Limits how often a key may call it.
    #[must_use]
    pub const fn rate(mut self, rate: ToolRate) -> Self {
        self.rate = Some(rate);
        self
    }

    /// Leaves out of the record what is not to be kept, such as the text of a message.
    #[must_use]
    pub const fn keep_args(mut self, kept: fn(&Value) -> Value) -> Self {
        self.kept_args = Some(kept);
        self
    }

    /// As an item of `tools/list`.
    pub(crate) fn described(&self) -> Value {
        let mut schema = self.input_schema.clone();
        let mut description = self.description.clone();
        if let Some(note) = self.confirm_note() {
            description = format!("{description} {note}");
            schema["properties"]["confirm"] = json!({
                "type": "boolean",
                "description": "true only on the second call, after the person said yes to the preview.",
            });
            schema["properties"]["confirmToken"] = json!({
                "type": "string",
                "description": "The confirmToken of the preview, together with confirm: true.",
            });
        }
        let hints = self.write.unwrap_or(WriteHints {
            idempotent: true,
            ..WriteHints::default()
        });
        json!({
            "name": self.name,
            "title": self.title,
            "description": description,
            "inputSchema": schema,
            "annotations": {
                "title": self.title,
                "readOnlyHint": self.write.is_none(),
                "destructiveHint": hints.destructive,
                "idempotentHint": hints.idempotent,
                "openWorldHint": hints.open_world,
            },
        })
    }

    const fn confirm_note(&self) -> Option<&'static str> {
        match self.confirm {
            Confirm::Never => None,
            Confirm::Always => Some(
                "Needs a confirm: call it without `confirm` to get a preview and a confirmToken (nothing changes), show \
                 the preview to the person, and only after they say yes call it again with the same arguments, `confirm: \
                 true` and the token.",
            ),
            Confirm::When(_) => Some(
                "Some arguments need a confirm: such a call without `confirm` gives a preview and a confirmToken and \
                 changes nothing. Show it to the person, and only after they say yes call it again with the same \
                 arguments, `confirm: true` and the token.",
            ),
        }
    }
}

/// Runs the tools of an application.
///
/// An answer that is no object is given as `{"result": …}`. An error becomes the answer of the tool, in the language of the
/// request. When a call that changes something fails with a status of 500 and above, the client hears that the change may
/// have been made; one that says that something is not set up is told as it is.
#[async_trait]
pub trait ToolHost: Send + Sync {
    /// All of them. The list never changes.
    fn tools(&self) -> &[ToolSpec];

    /// Refuses arguments that the tool cannot run with, before there is a preview and before a token is spent. See
    /// [`arguments`].
    ///
    /// # Errors
    ///
    /// What is wrong with them.
    fn check(&self, _tool: &ToolSpec, _args: &Value) -> Result<(), ApiError> {
        Ok(())
    }

    /// What [`run`](Self::run) would do. It changes nothing. Only tools with a [`Confirm`] are asked.
    ///
    /// # Errors
    ///
    /// Why it cannot run.
    async fn preview(&self, cx: &CallCx, tool: &ToolSpec, args: Value) -> Result<Value, ApiError>;

    /// Does it.
    ///
    /// # Errors
    ///
    /// Why it could not. Where nothing was done yet, [`CallCx::refused_before_work`] keeps the token of the confirm good.
    async fn run(&self, cx: &CallCx, tool: &ToolSpec, args: Value) -> Result<Value, ApiError>;

    /// What the call did that spent [`CallCx::confirm_token`], for a client that lost the answer and sends the same again.
    /// `None`: nobody can tell, and the client hears that the token was used. It counts for [`ToolSpec::rate`] and runs like
    /// [`run`](Self::run), so it may also make a change that never came to be.
    ///
    /// # Errors
    ///
    /// It could not be looked up.
    async fn replay(
        &self,
        _cx: &CallCx,
        _tool: &ToolSpec,
        _args: Value,
    ) -> Result<Option<Value>, ApiError> {
        Ok(None)
    }
}

/// The arguments of a tool in their own type. Give the type `#[serde(deny_unknown_fields)]`: an agent then hears of a
/// misspelt name.
///
/// # Errors
///
/// 422 `validation_failed` that says what is wrong.
pub fn arguments<T: DeserializeOwned>(args: &Value) -> Result<T, ApiError> {
    T::deserialize(args)
        .map_err(|e| ApiError::validation().field("arguments", cut(&e.to_string(), 300).text))
}

/// A tool for a page that tells people what an agent can do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInfo {
    /// For programs.
    pub name: &'static str,
    /// For people.
    pub title: &'static str,
    /// [`Access::as_str`].
    pub access: &'static str,
    /// Whether it changes nothing.
    pub read_only: bool,
    /// [`Confirm::as_str`].
    pub confirm: &'static str,
}

/// The [`ToolInfo`] of a tool.
pub const fn tool_info(tool: &ToolSpec) -> ToolInfo {
    ToolInfo {
        name: tool.name,
        title: tool.title,
        access: tool.access.as_str(),
        read_only: tool.write.is_none(),
        confirm: tool.confirm.as_str(),
    }
}

/// A route that the application has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteAccess<'a> {
    /// Such as `GET`.
    pub method: &'a str,
    /// Such as `/api/contacts/{id}`.
    pub path: &'a str,
    /// The permission it asks for, or another word of the application for who may use it.
    pub access: &'a str,
}

/// Why the tools do not fit the application.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ToolRouteError {
    /// Two tools have one name.
    #[error("the tool {0} is there twice")]
    Twice(&'static str),
    /// The arguments are not described as an object.
    #[error("the input schema of the tool {0} is no object")]
    Schema(&'static str),
    /// It asks for a confirm, but says that it changes nothing.
    #[error("the tool {0} asks for a confirm but does not say that it writes")]
    ConfirmsNothing(&'static str),
    /// It says that it changes nothing, but its route does.
    #[error("the tool {tool} mirrors {route} but does not say that it writes")]
    Writes {
        /// The tool.
        tool: &'static str,
        /// The method and the path.
        route: String,
    },
    /// There is no such route.
    #[error("the tool {tool} mirrors {route}, which the application does not have")]
    NoRoute {
        /// The tool.
        tool: &'static str,
        /// The method and the path.
        route: String,
    },
    /// The route asks for something else.
    #[error("the tool {tool} gives {route} for {given}, but the route asks for {asked}")]
    Access {
        /// The tool.
        tool: &'static str,
        /// The method and the path.
        route: String,
        /// What the tool says.
        given: &'static str,
        /// What the route says.
        asked: String,
    },
}

/// Compares the tools with the routes they mirror. Call it at startup and do not start on an error: a tool then asks for
/// what its routes ask for. An exception is one that a [`Mirror`] names in its `access`, and that one is not judged here:
/// read those in a review. A `POST` that only searches may be mirrored by a tool that reads.
///
/// # Errors
///
/// The first thing that does not fit.
pub fn check_tool_routes(
    tools: &[ToolSpec],
    routes: &[RouteAccess<'_>],
) -> Result<(), ToolRouteError> {
    let mut names = HashSet::new();
    for tool in tools {
        if !names.insert(tool.name) {
            return Err(ToolRouteError::Twice(tool.name));
        }
        if tool.input_schema["type"] != "object" {
            return Err(ToolRouteError::Schema(tool.name));
        }
        if tool.write.is_none() && !matches!(tool.confirm, Confirm::Never) {
            return Err(ToolRouteError::ConfirmsNothing(tool.name));
        }
        for mirror in &tool.mirrors {
            let route = format!("{} {}", mirror.method, mirror.path);
            if tool.write.is_none() && ["PUT", "PATCH", "DELETE"].contains(&mirror.method) {
                return Err(ToolRouteError::Writes {
                    tool: tool.name,
                    route,
                });
            }
            let Some(found) = routes
                .iter()
                .find(|r| r.method == mirror.method && r.path == mirror.path)
            else {
                return Err(ToolRouteError::NoRoute {
                    tool: tool.name,
                    route,
                });
            };
            let given = mirror.access.unwrap_or(tool.access.as_str());
            if found.access != given {
                return Err(ToolRouteError::Access {
                    tool: tool.name,
                    route,
                    given,
                    asked: found.access.to_owned(),
                });
            }
        }
    }
    Ok(())
}

/// The arguments of a call without the two fields of a confirm.
pub(crate) struct Given {
    pub(crate) args: Value,
    pub(crate) confirm: bool,
    pub(crate) token: Option<String>,
}

impl Given {
    pub(crate) fn read(tool: &ToolSpec, args: Option<&Value>) -> Result<Self, ApiError> {
        let refuse = |field: &str| ApiError::validation().field(field, "field_invalid");
        let mut args = match args {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(args)) => args.clone(),
            Some(_) => return Err(refuse("arguments")),
        };
        if let Some((name, _)) = args
            .iter()
            .find(|(name, v)| name.contains('\0') || has_nul(v))
        {
            return Err(refuse(&name.replace('\0', "")));
        }
        let (mut confirm, mut token) = (false, None);
        if !matches!(tool.confirm, Confirm::Never) {
            confirm = match args.remove("confirm") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(yes)) => yes,
                Some(_) => return Err(refuse("confirm")),
            };
            token = match args.remove("confirmToken") {
                None | Some(Value::Null) => None,
                Some(Value::String(token)) => Some(token),
                Some(_) => return Err(refuse("confirmToken")),
            };
        }
        Ok(Self {
            args: Value::Object(args),
            confirm,
            token,
        })
    }
}

/// Postgres takes no NUL.
pub(crate) fn has_nul(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains('\0'),
        Value::Array(items) => items.iter().any(has_nul),
        Value::Object(fields) => fields.iter().any(|(k, v)| k.contains('\0') || has_nul(v)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &'static str) -> ToolSpec {
        let schema = json!({"type": "object", "properties": {}});
        ToolSpec::new(
            name,
            "Title",
            "Does it.",
            Access::Permission("items.read"),
            schema,
        )
    }

    #[test]
    fn a_tool_is_held_to_the_route_it_mirrors() {
        let routes = [RouteAccess {
            method: "GET",
            path: "/items",
            access: "items.read",
        }];
        let good = tool("items").mirrors("GET", "/items");
        assert_eq!(
            check_tool_routes(&[good.clone(), tool("b")], &routes),
            Ok(())
        );
        assert_eq!(
            check_tool_routes(&[good.clone(), good.clone()], &routes),
            Err(ToolRouteError::Twice("items"))
        );
        assert!(matches!(
            check_tool_routes(&[tool("items").mirrors("POST", "/items")], &routes),
            Err(ToolRouteError::NoRoute { .. })
        ));
        let mut wider = good.clone();
        wider.access = Access::Member;
        let refused = check_tool_routes(&[wider.clone()], &routes).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "the tool items gives GET /items for member, but the route asks for items.read"
        );
        wider.mirrors[0].access = Some("items.read");
        assert_eq!(check_tool_routes(&[wider], &routes), Ok(()));
        for method in ["PUT", "PATCH", "DELETE"] {
            let refused = check_tool_routes(&[tool("items").mirrors(method, "/items")], &routes);
            assert!(matches!(refused, Err(ToolRouteError::Writes { .. })));
        }
        assert_eq!(
            check_tool_routes(&[tool("items").confirm(Confirm::Always)], &routes),
            Err(ToolRouteError::ConfirmsNothing("items"))
        );
        let mut shapeless = good;
        shapeless.input_schema = json!({"type": "string"});
        assert_eq!(
            check_tool_routes(&[shapeless], &routes),
            Err(ToolRouteError::Schema("items"))
        );
    }

    #[test]
    fn a_description_tells_of_the_confirm() {
        let plain = tool("items").described();
        assert_eq!(plain["description"], "Does it.");
        assert_eq!(plain["annotations"]["readOnlyHint"], true);
        assert_eq!(plain["inputSchema"]["properties"], json!({}));
        let hints = WriteHints {
            destructive: true,
            ..WriteHints::default()
        };
        for (confirm, says, word) in [
            (Confirm::Always, "Needs a confirm", "always"),
            (Confirm::When(|_| true), "Some arguments", "conditional"),
        ] {
            let tool = tool("drop").writes(hints).confirm(confirm);
            let told = tool.described();
            assert!(told["description"].as_str().unwrap().contains(says));
            assert!(told["inputSchema"]["properties"]["confirmToken"].is_object());
            assert_eq!(told["annotations"]["readOnlyHint"], false);
            assert_eq!(told["annotations"]["destructiveHint"], true);
            let info = tool_info(&tool);
            assert_eq!((info.confirm, info.read_only), (word, false));
            assert_eq!(info.access, "items.read");
        }
    }

    #[test]
    fn the_fields_of_a_confirm_belong_to_tools_that_have_one() {
        let args = json!({"id": 1, "confirm": true, "confirmToken": "t"});
        let asks = tool("drop").confirm(Confirm::Always);
        let given = Given::read(&asks, Some(&args)).unwrap();
        assert_eq!(given.args, json!({"id": 1}));
        assert_eq!((given.confirm, given.token.as_deref()), (true, Some("t")));
        let given = Given::read(&tool("items"), Some(&args)).unwrap();
        assert_eq!((given.args, given.confirm), (args, false));
        assert_eq!(Given::read(&asks, None).unwrap().args, json!({}));
        for (bad, field) in [
            (json!([1]), "arguments"),
            (json!({"confirm": "true"}), "confirm"),
            (json!({"confirmToken": 1}), "confirmToken"),
            (json!({"a": [{"b": "\0"}]}), "a"),
            (json!({"a": {"\0": 1}}), "a"),
        ] {
            let refused = Given::read(&asks, Some(&bad)).err().unwrap();
            assert!(refused.fields.contains_key(field), "{bad}");
        }
    }

    #[test]
    fn arguments_say_what_is_wrong_with_them() {
        #[derive(Debug, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            id: u32,
        }
        assert_eq!(arguments::<Args>(&json!({"id": 7})).unwrap().id, 7);
        let refused = arguments::<Args>(&json!({"id": 7, "idd": 8})).unwrap_err();
        assert!(refused.fields["arguments"][0].contains("idd"));
    }
}
