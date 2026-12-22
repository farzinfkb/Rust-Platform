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
