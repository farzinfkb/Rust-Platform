//! Golden test: `tests/fixtures/api.json` must generate exactly `tests/golden/api.d.ts`.
//! Regenerate with `UPDATE_GOLDEN=1 cargo test -p kit-tsgen --test golden`.

use std::path::Path;

// Embedded at compile time (and tracked by the compiler), not read through a path baked into
// the binary: a shared target dir may reuse a test binary built from another checkout.
const FIXTURE: &str = include_str!("fixtures/api.json");
const GOLDEN: &str = include_str!("golden/api.d.ts");

fn fixture() -> serde_json::Value {
    serde_json::from_str(FIXTURE).unwrap_or_default()
}

#[test]
fn the_fixture_matches_the_golden_file() {
    let got = kit_tsgen::generate(&fixture()).unwrap_or_default();
    assert!(!got.is_empty(), "the fixture did not generate");
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/api.d.ts");
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&file, &got).unwrap_or_default();
        return; // the embedded copy is the old file until the next build
    }
    assert!(
        got == GOLDEN,
        "tests/golden/api.d.ts differs (UPDATE_GOLDEN=1 cargo test -p kit-tsgen):\n{got}"
    );
}

#[test]
fn generation_is_deterministic() {
    let doc = fixture();
    assert_eq!(kit_tsgen::generate(&doc), kit_tsgen::generate(&doc));
}

#[test]
fn a_shared_path_item_is_refused_instead_of_losing_its_operations() {
    let doc = serde_json::json!({
        "openapi": "3.1.0",
        "paths": {"/a": {"$ref": "#/components/pathItems/X"}},
        "components": {"pathItems": {"X": {"get": {"responses": {}}}}},
    });
    assert_eq!(
        kit_tsgen::generate(&doc),
        Err(kit_tsgen::Error::UnknownRef(
            "#/components/pathItems/X".into()
        ))
    );
}

#[test]
fn a_component_that_is_a_reference_itself_is_followed() {
    let reference = |to: &str| serde_json::json!({"$ref": format!("#/components/{to}")});
    let doc = serde_json::json!({
        "openapi": "3.1.0",
        "paths": {"/a": {"get": {
            "parameters": [reference("parameters/Outer"), reference("parameters/Loop")],
            "responses": {}}}},
        "components": {
            "parameters": {
                "Outer": reference("parameters/Inner"),
                "Inner": {"name": "page", "in": "query", "schema": {"type": "integer"}},
                "Loop": reference("parameters/Loop"),
            },
            "requestBodies": {
                "Outer": reference("requestBodies/Inner"),
                "Inner": {"content": {"application/json": {"schema": {"type": "string"}}}},
            },
        },
    });
    let ts = kit_tsgen::generate(&doc).unwrap_or_default();
    assert!(
        ts.contains("page?: components[\"parameters\"][\"Outer\"];"),
        "{ts}"
    );
    assert!(
        ts.contains("Outer: components[\"requestBodies\"][\"Inner\"];"),
        "{ts}"
    );
}

#[test]
fn a_parameter_of_the_operation_replaces_the_one_of_its_path() {
    let page = |required: bool| {
        serde_json::json!([{"name": "page", "in": "query", "required": required,
            "schema": {"type": "integer"}}])
    };
    let doc = serde_json::json!({
        "openapi": "3.1.0",
        "paths": {"/a": {
            "parameters": page(true),
            "get": {"operationId": "list", "parameters": page(false), "responses": {}},
        }},
    });
    let ts = kit_tsgen::generate(&doc).unwrap_or_default();
    assert!(ts.contains("page?: number"), "{ts}");
    let alias = "ListQuery = NonNullable<operations[\"list\"][\"parameters\"][\"query\"]>;";
    assert!(ts.contains(alias), "{ts}");
}

#[test]
fn the_types_of_a_json_schema_are_those_of_an_openapi_document() {
    let types = |at: &str| {
        serde_json::json!({
            "savedView": {
                "type": "object",
                "required": ["name", "filters"],
                "properties": {
                    "name": {"type": "string", "default": {"$ref": "#/$defs/data"}},
                    "filters": {"type": "array", "items": {"$ref": format!("{at}/viewFilter")}},
                    "default": {"$ref": format!("{at}/viewFilter")},
                },
            },
            "viewFilter": {"type": "string", "enum": ["open", "closed"]},
        })
    };
    let schema = serde_json::json!({"title": "Shop", "$defs": types("#/$defs")});
    let same = serde_json::json!({
        "openapi": "3.1.0",
        "info": {"title": "Shop", "version": ""},
        "components": {"schemas": types("#/components/schemas")},
    });
    let ts = kit_tsgen::generate_from_defs(&schema).unwrap_or_default();
    assert!(
        ts.contains("filters: components[\"schemas\"][\"viewFilter\"][];"),
        "{ts}"
    );
    assert!(ts.contains("export type savedView = "), "{ts}");
    assert_eq!(Ok(ts), kit_tsgen::generate(&same));

    use kit_tsgen::Error;
    for (document, error) in [
        (serde_json::json!([]), Error::NotAnObject),
        (serde_json::json!({"title": "x"}), Error::NoDefs),
        (
            serde_json::json!({"$defs": {"a": {"$ref": "#/$defs/b"}}}),
            Error::UnknownRef("#/components/schemas/b".into()),
        ),
    ] {
        assert_eq!(kit_tsgen::generate_from_defs(&document), Err(error));
    }
}
