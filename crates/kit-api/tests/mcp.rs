//! Which routes become MCP tools, and what a dangerous one asks for.

use axum::routing::get;
use kit_api::{Access, Api, DENIED_WORDS, Method, Route};
use schemars::JsonSchema;
use serde_json::json;

fn route(method: Method, path: &'static str, id: &'static str, access: Access) -> Route<()> {
    Route::new(method, path, id, access, get(|| async {})).doc("t", "Do it")
}

fn tools(route: Route<()>) -> Vec<kit_api::McpTool> {
    Api::new().module(vec![route]).mcp_tools()
}

#[test]
fn only_safe_permission_routes_are_tools() {
    let perm = Access::Perm("things.view");
    let plain = || route(Method::Get, "/things", "listThings", perm);
    let named = |path, id| route(Method::Get, path, id, perm);
    let access = |a| route(Method::Get, "/things", "listThings", a);
    let example = || json!("x");
    for (case, route, is_tool) in [
        ("a permission route", plain(), true),
        ("public", access(Access::Public), false),
        ("signed-in only", access(Access::Authenticated), false),
        (
            "several permissions",
            access(Access::AnyOf(&["a.b"])),
            false,
        ),
        ("no_mcp", plain().no_mcp(), false),
        ("stream", plain().event_stream::<String>(example), false),
        ("csv", plain().csv_download(example), false),
        ("redirect", plain().redirect(), false),
        ("no content", plain().no_content(), true),
        ("reveal in the id", named("/things", "revealThing"), false),
        (
            "secret in the path",
            named("/things/secrets", "list"),
            false,
        ),
        (
            "credential, any case",
            named("/things", "listCREDENTIALs"),
            false,
        ),
        ("dangerous", plain().dangerous(true), true),
    ] {
        assert_eq!(tools(route).len(), usize::from(is_tool), "{case}");
    }
    assert_eq!(DENIED_WORDS, ["reveal", "secret", "credential"]);
}

#[test]
fn a_dangerous_tool_requires_confirm_true() {
    let perm = Access::Perm("things.edit");
    for (route, dangerous) in [
        (route(Method::Delete, "/things/{id}", "a", perm), true),
        (
            route(Method::Post, "/things/{id}", "b", perm).dangerous(true),
            true,
        ),
        (
            route(Method::Delete, "/things/{id}", "c", perm).dangerous(false),
            false,
        ),
        (route(Method::Post, "/things/{id}", "d", perm), false),
    ] {
        let tool = tools(route).remove(0);
        let schema = &tool.input_schema;
        let required = schema["required"].as_array().expect("required");
        assert_eq!(tool.dangerous, dangerous, "{}", tool.name);
        assert_eq!(required.contains(&json!("confirm")), dangerous, "{schema}");
        assert_eq!(
            schema["properties"]["confirm"]["const"] == json!(true),
            dangerous,
            "{schema}"
        );
        assert_eq!(tool.description.contains("DANGEROUS"), dangerous);
        // An argument the schema does not name cannot slip through instead.
        assert_eq!(schema["additionalProperties"], json!(false));
    }
}

/// The body, behind a reference to `Part`.
#[derive(JsonSchema)]
#[allow(dead_code, reason = "only its schema is used")]
struct Order {
    part: Part,
}

#[derive(JsonSchema)]
#[allow(dead_code, reason = "only its schema is used")]
struct Part {
    id: String,
}

#[derive(JsonSchema)]
#[allow(dead_code, reason = "only its schema is used")]
struct Shop {
    shop: String,
}

#[derive(JsonSchema)]
#[allow(dead_code, reason = "only its schema is used")]
struct Page {
    page: Option<u32>,
}

#[test]
fn the_input_schema_names_everything_a_call_needs() {
    let perm = Access::Perm("orders.edit");
    let put = || route(Method::Put, "/orders/v{id}", "putOrder", perm);
    let full = tools(
        put()
            .query::<Shop>()
            .body::<Order>()
            .if_match()
            .idempotent_required(),
    )
    .remove(0)
    .input_schema;
    assert_eq!(
        full["required"],
        json!(["path", "query", "body", "if_match", "idempotency_key"])
    );
    assert_eq!(full["properties"]["path"]["required"], json!(["id"]));
    // Every reference in the schema leads somewhere inside it.
    let order = full["properties"]["body"]["$ref"].as_str().expect("ref");
    let order = full.pointer(&order[1..]).expect("definition");
    let part = order["properties"]["part"]["$ref"].as_str().expect("ref");
    let part = full.pointer(&part[1..]).expect("definition");
    assert_eq!(part["required"], json!(["id"]));

    let loose = tools(
        put()
            .query::<Page>()
            .optional_body::<Order>()
            .if_match_optional()
            .idempotent(),
    )
    .remove(0)
    .input_schema;
    assert_eq!(loose["required"], json!(["path"]));
    for name in ["query", "body", "if_match", "idempotency_key"] {
        assert!(loose["properties"][name].is_object(), "{name}");
    }
}

#[test]
fn a_required_idempotency_key_is_an_argument_however_the_route_says_so() {
    let perm = Access::Perm("things.edit");
    let mut only_required = route(Method::Post, "/things", "addThing", perm);
    only_required.idempotency_required = true;
    let api = Api::new().module(vec![only_required]);
    assert!(api.catalog()[0].idempotent);
    let tool = api.mcp_tools().remove(0);
    assert!(tool.idempotent && tool.idempotency_required);
    let schema = &tool.input_schema;
    assert!(
        schema["properties"]["idempotency_key"].is_object(),
        "{schema}"
    );
    assert_eq!(schema["required"], json!(["idempotency_key"]));
}
