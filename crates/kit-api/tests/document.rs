//! What an application without operations gets must not change: its document and its catalogue, byte for byte.
//! After a change that is meant: `UPDATE_GOLDEN=1 cargo test -p kit-api --test document`.

use axum::routing::{delete, get, post, put};
use kit_api::{Access, Api, ApiInfo, ErrorSpec, Method, Route};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

const GOLDEN: &str = include_str!("golden/document.json");

#[derive(Serialize, Deserialize, JsonSchema)]
struct Label {
    #[serde(default)]
    color: String,
    /// What it says.
    text: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Item {
    id: String,
    labels: Vec<Label>,
    kind: Kind,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Plain,
    /// Costs more.
    Fine,
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code, reason = "only its schema is used")]
struct Search {
    page: Option<u32>,
    kind: Option<Kind>,
}

const ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 404,
        code: "item_not_found",
    },
    ErrorSpec {
        status: 409,
        code: "name_taken",
    },
];

fn api() -> Api<()> {
    let one = || json!({"id": "1", "labels": [], "kind": "plain"});
    let write = Access::Perm("items.write");
    Api::new().module(vec![
        Route::new(
            Method::Get,
            "/items",
            "listItems",
            Access::Perm("items.view"),
            get(|| async {}),
        )
        .doc("items", "List items")
        .query::<Search>()
        .returns::<Vec<Item>>(200, || json!([])),
        Route::new(
            Method::Post,
            "/items",
            "createItem",
            write,
            post(|| async {}),
        )
        .doc("items", "Create an item")
        .body::<Item>()
        .returns::<Item>(201, one)
        .errors(ERRORS)
        .idempotent(),
        Route::new(
            Method::Put,
            "/items/{id}",
            "putItem",
            write,
            put(|| async {}),
        )
        .doc("items", "Replace an item")
        .optional_body::<Item>()
        .returns::<Item>(200, one)
        .errors(ERRORS)
        .if_match(),
        Route::new(
            Method::Delete,
            "/items/{id}",
            "deleteItem",
            write,
            delete(|| async {}),
        )
        .doc("items", "Delete an item")
        .no_content(),
        Route::new(
            Method::Get,
            "/me",
            "me",
            Access::Authenticated,
            get(|| async {}),
        )
        .doc("people", "Who asks")
        .returns::<Label>(200, || json!({"color": "red", "text": null})),
        Route::new(
            Method::Get,
            "/files/{*path}",
            "file",
            Access::Public,
            get(|| async {}),
        )
        .doc("files", "A file")
        .csv_download(|| json!("a,b")),
    ])
}

#[test]
fn the_document_and_the_catalogue_are_as_they_were() {
    let api = api();
    api.validate().unwrap();
    let tools = api.mcp_tools().into_iter().map(|tool| {
        json!({
            "name": tool.name,
            "description": tool.description,
            "input_schema": tool.input_schema,
            "dangerous": tool.dangerous,
        })
    });
    let tools: Vec<_> = tools.collect();
    let info = ApiInfo {
        title: "Shop",
        version: "1",
        description: "Sells.",
    };
    let both = json!({
        "openapi": api.openapi(&info),
        "tools": tools,
        "catalog": api.catalog(),
    });
    let got = serde_json::to_string_pretty(&both).unwrap() + "\n";
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/document.json");
        std::fs::write(file, got).unwrap();
        return; // the embedded copy is the old one until the next build
    }
    assert!(got == GOLDEN, "tests/golden/document.json differs:\n{got}");
}
