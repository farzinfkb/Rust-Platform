//! Names of an existing contract, types with two sides, and documents for others.
#![cfg(feature = "testing")]

use axum::routing::{get, post};
use kit_api::testing::{compare_defs, compare_operations, undocumented_errors};
use kit_api::{Access, Api, ApiInfo, ErrorSpec, ExternalDoc, Method, Route};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Differs between a request and an answer: `color` may be left out of the first.
#[derive(Serialize, Deserialize, JsonSchema)]
struct Label {
    #[serde(default)]
    color: String,
    text: String,
}

/// Differs only by what is in it.
#[derive(Serialize, Deserialize, JsonSchema)]
struct Item {
    label: Label,
}

/// Only in requests.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[allow(dead_code, reason = "only its schema is used")]
struct Change {
    item: Item,
}

/// The same on both sides.
#[derive(Serialize, Deserialize, JsonSchema)]
struct Mark {
    seen: bool,
}

/// Only for people, with one part that others have too.
#[derive(Serialize, Deserialize, JsonSchema)]
struct Profile {
    home: Home,
    mark: Mark,
}

/// The query of such a route, which nothing in a document refers to.
#[derive(Serialize, Deserialize, JsonSchema)]
struct Wanted {
    part: Option<Part>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
enum Part {
    Home,
    Mark,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Home {
    street: String,
}

const TAKEN: &[ErrorSpec] = &[
    ErrorSpec {
        status: 409,
        code: "name_taken",
    },
    ErrorSpec {
        status: 403,
        code: "session_required",
    },
];

fn api() -> Api<()> {
    let access = Access::Perm("items.write");
    let example = || json!({"label": {"color": "red", "text": "a"}});
    Api::new().module(vec![
        Route::new(
            Method::Post,
            "/items",
            "createItem",
            access,
            post(|| async {}),
        )
        .doc("items", "Create an item")
        .body::<Change>()
        .returns::<Item>(201, example)
        .errors(TAKEN),
        Route::new(Method::Post, "/marks", "mark", access, post(|| async {}))
            .doc("items", "Mark")
            .body::<Mark>()
            .returns::<Mark>(200, || json!({"seen": true})),
        Route::new(
            Method::Get,
            "/open",
            "open",
            Access::Public,
            get(|| async {}),
        )
        .doc("items", "Open"),
        Route::new(
            Method::Get,
            "/me",
            "me",
            Access::Authenticated,
            get(|| async {}),
        )
        .doc("items", "Who asks")
        .query::<Wanted>()
        .returns::<Profile>(
            200,
            || json!({"home": {"street": "a"}, "mark": {"seen": true}}),
        ),
        Route::new(
            Method::Delete,
            "/marks",
            "unmark",
            Access::AnyOf(&["items.write", "marks.write"]),
            axum::routing::delete(|| async {}),
        )
        .doc("items", "Take the mark away")
        .if_match(),
    ])
}

fn info() -> ApiInfo {
    ApiInfo {
        title: "Shop",
        version: "1",
        description: "",
    }
}

const NAMES: [(&str, &str); 8] = [
    ("Label", "label"),
    ("Item", "shopItem"),
    ("Change", "changeItem"),
    ("Mark", "mark"),
    ("Profile", "profile"),
    ("Home", "home"),
    ("Wanted", "wanted"),
    ("Part", "part"),
];

/// The names of the types and what they refer to.
fn shape(defs: &Value) -> Vec<(String, Vec<String>)> {
    fn references(v: &Value, all: &mut Vec<String>) {
        match v {
            Value::Array(items) => items.iter().for_each(|v| references(v, all)),
            Value::Object(fields) => {
                all.extend(
                    fields
                        .get("$ref")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                );
                fields.values().for_each(|v| references(v, all));
            }
            _ => {}
        }
    }
    let types = defs["$defs"].as_object().unwrap().iter();
    let types = types.map(|(name, schema)| {
        let mut all = Vec::new();
        references(schema, &mut all);
        (name.clone(), all)
    });
    types.collect()
}

fn named(names: &[(&str, &[&str])]) -> Vec<(String, Vec<String>)> {
    let names = names.iter();
    names
        .map(|(name, to)| {
            let to = to.iter().map(|to| format!("#/$defs/{to}"));
            ((*name).to_owned(), to.collect())
        })
        .collect()
}

#[test]
fn components_take_the_names_of_the_contract() {
    let api = api().schema_names(NAMES, true);
    api.validate_components(&info()).unwrap();
    let defs = api.json_schema_defs("Shop");
    assert_eq!(defs["title"], "Shop");
    assert_eq!(
        shape(&defs),
        named(&[
            ("changeItem", &["shopItem"]),
            ("home", &[]),
            ("label", &[]),
            ("mark", &[]),
            ("part", &[]),
            ("profile", &["home", "mark"]),
            ("shopItem", &["label"]),
            ("wanted", &["part"]),
        ])
    );
    let document = api.openapi(&info());
    let body = &document["paths"]["/items"]["post"]["requestBody"]["content"];
    assert_eq!(
        body["application/json"]["schema"]["$ref"],
        "#/components/schemas/changeItem"
    );
    assert!(document["components"]["schemas"]["Error"].is_object());
}

#[test]
fn names_that_do_not_fit_are_told() {
    let wrong = |api: Api<()>| api.validate_components(&info()).unwrap_err();
    let with = |rust, contract| wrong(api().schema_names([(rust, contract)], false));
    assert!(wrong(api().schema_names(NAMES[1..].to_vec(), true)).contains("Label has no name"));
    assert!(with("Label", "Item").contains("both Item"));
    assert!(with("Label", "Error").contains("both Error"));
    assert!(with("Label", "a-b").contains("no identifier"));
    let twice = [("Label", "a"), ("Label", "b")];
    assert!(wrong(api().schema_names(twice, false)).contains("Label is there twice"));
    api()
        .schema_names([("Label", "tag")], false)
        .validate_components(&info())
        .unwrap();
    // A slip of the pen, and one that is not for the application to name.
    assert!(with("Lable", "tag").contains("no type Lable"));
    assert!(with("Error", "failure").contains("no type Error"));
}

/// Named like the request side of [`Item`].
#[derive(Serialize, Deserialize, JsonSchema)]
struct ItemInput {
    count: u32,
}

/// Named like the request side of [`Mark`], which has none.
#[derive(Serialize, Deserialize, JsonSchema)]
struct MarkInput {
    count: u32,
}

#[test]
fn only_a_type_with_two_sides_takes_a_second_name() {
    let with = |body: fn(Route<()>) -> Route<()>| {
        let access = Access::Perm("items.write");
        let more = Route::new(Method::Post, "/more", "more", access, post(|| async {}));
        let more = body(more.doc("items", "More"));
        api().module(vec![more]).direction_split(true)
    };
    let free = with(|route| route.body::<MarkInput>());
    free.validate_components(&info()).unwrap();
    let taken = with(|route| route.body::<ItemInput>());
    let told = taken.validate_components(&info()).unwrap_err();
    assert!(told.contains("ItemInput is taken"), "{told}");

    let told = api().direction_split(true).schema_names(NAMES, true);
    let told = told.validate_components(&info()).unwrap_err();
    assert!(told.contains("ItemInput has no name"), "{told}");
}

#[test]
fn a_type_with_two_sides_is_described_twice_when_asked() {
    let both = api().json_schema_defs("");
    assert_eq!(both["$defs"]["Label"]["required"], json!(["text"]));

    let api = api().direction_split(true);
    api.validate_components(&info()).unwrap();
    let defs = api.json_schema_defs("");
    assert_eq!(
        shape(&defs),
        named(&[
            ("Change", &["ItemInput"]),
            ("Home", &[]),
            ("Item", &["Label"]),
            ("ItemInput", &["LabelInput"]),
            ("Label", &[]),
            ("LabelInput", &[]),
            ("Mark", &[]),
            ("Part", &[]),
            ("Profile", &["Home", "Mark"]),
            ("Wanted", &["Part"]),
        ])
    );
    assert_eq!(defs["$defs"]["LabelInput"]["required"], json!(["text"]));
    assert_eq!(defs["$defs"]["Label"]["required"], json!(["color", "text"]));

    let names = NAMES
        .into_iter()
        .chain([("LabelInput", "newLabel"), ("ItemInput", "newItem")]);
    let api = api.schema_names(names, true);
    api.validate_components(&info()).unwrap();
    let named = api.json_schema_defs("");
    let names: Vec<_> = named["$defs"].as_object().unwrap().keys().collect();
    assert_eq!(
        names,
        [
            "changeItem",
            "home",
            "label",
            "mark",
            "newItem",
            "newLabel",
            "part",
            "profile",
            "shopItem",
            "wanted"
        ]
    );
}

#[test]
fn a_document_for_programs_speaks_of_a_key_only() {
    let external = ExternalDoc {
        info: info(),
        security_scheme: "accessKey",
        tags: vec![("items", "What the shop has")],
        webhooks: Map::from_iter([("item.created".to_owned(), json!({"post": {}}))]),
    };
    let document = api().openapi_external(&external);
    let create = &document["paths"]["/items"]["post"];
    assert_eq!(create["security"], json!([{"accessKey": []}]));
    assert_eq!(create["x-permission"], "items.write");
    assert!(create.get("x-permissions").is_none());
    assert_eq!(document["paths"]["/open"]["get"]["security"], json!([]));
    // A key is refused there.
    assert!(document["paths"].get("/me").is_none());
    let types: Vec<_> = document["components"]["schemas"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    assert_eq!(types, ["Change", "Item", "Label", "Mark"]);
    let webhook = json!({"schema": {"$ref": "#/components/schemas/Home/properties/street"}});
    let external = ExternalDoc {
        webhooks: Map::from_iter([("moved".to_owned(), webhook)]),
        ..external
    };
    let with = api().openapi_external(&external);
    assert!(with["components"]["schemas"]["Home"].is_object());
    assert!(with["components"]["schemas"].get("Profile").is_none());
    let codes = |status: &str| {
        let schema = &create["responses"][status]["content"]["application/json"]["schema"];
        schema["properties"]["error"]["properties"]["code"]["enum"].clone()
    };
    assert_eq!(codes("409"), json!(["name_taken"]));
    assert!(!codes("403").to_string().contains("session_required"));
    let text = document.to_string();
    for word in [
        "csrf",
        "Csrf",
        "x-error-codes",
        "additionalProperties\":false",
    ] {
        assert!(!text.contains(word), "{word}: {text}");
    }
    assert_eq!(
        document["tags"],
        json!([{"name": "items", "description": "What the shop has"}])
    );
    assert!(document["webhooks"]["item.created"].is_object());
    assert_eq!(
        document["components"]["securitySchemes"],
        json!({"accessKey": {"type": "http", "scheme": "bearer"}})
    );
}

#[test]
fn two_contracts_are_compared_by_what_a_client_sees() {
    let old = json!({"$defs": {
        "a": {
            "type": "object",
            "required": ["id"],
            "properties": {
                "id": {"type": "string", "format": "uuid"},
                "kind": {"enum": ["x", "y"]},
                "note": {"type": ["string", "null"]},
                "parts": {"type": "array", "items": {"$ref": "#/$defs/b"}},
            },
        },
        "b": {"type": "string"},
        "gone": {"type": "string"},
    }});
    // Another generator writes the same differently.
    let same = json!({"components": {"schemas": {
        "a": {
            "type": "object",
            "description": "An A.",
            "required": ["id"],
            "properties": {
                "id": {"type": "string"},
                "kind": {"oneOf": [{"const": "x"}, {"const": "y"}]},
                "note": {"anyOf": [{"type": "string"}, {"type": "null"}]},
                "parts": {"type": "array", "items": {"$ref": "#/components/schemas/b"}},
            },
        },
        "b": {"type": "string"},
        "gone": {"type": "string"},
    }}});
    assert_eq!(compare_defs(&old, &same), Vec::<String>::new());

    let mut new = old.clone();
    let types = new["$defs"].as_object_mut().unwrap();
    types.remove("gone");
    types.insert("fresh".to_owned(), json!({}));
    new["$defs"]["a"]["required"] = json!(["kind"]);
    let fields = &mut new["$defs"]["a"]["properties"];
    fields["kind"]["enum"] = json!(["x"]);
    fields["note"] = json!({"type": "string"});
    fields["parts"]["items"]["$ref"] = json!("#/$defs/fresh");
    fields["more"] = json!({});
    assert_eq!(
        compare_defs(&old, &new),
        [
            "gone: the type is gone",
            "fresh: the type is new",
            "a.id: need not be there now",
            "a.kind: must be there now",
            "a.more: the field is new",
            "a.kind: other values",
            "a.note: null is gone",
            "a.parts[]: another type",
        ]
    );
}

#[test]
fn another_shape_is_told() {
    let told = |old: Value, new: Value| {
        let defs = |schema| json!({"$defs": {"a": schema, "b": {}, "c": {}}});
        compare_defs(&defs(old), &defs(new))
    };
    let text = || json!({"type": "string"});
    let object = |name: &str| json!({"type": "object", "properties": {name: {"type": "string"}}});
    let b = || json!({"$ref": "#/$defs/b"});
    for (old, new, expected) in [
        (
            text(),
            json!({"type": "integer"}),
            "a: another kind of value",
        ),
        (text(), json!({}), "a: another kind of value"),
        (
            text(),
            json!({"type": "array", "items": {"type": "string"}}),
            "a: another kind of value",
        ),
        (
            b(),
            json!({"type": "array", "items": b()}),
            "a: another type",
        ),
        (
            json!({"type": "array", "items": text()}),
            json!({"type": "array", "items": {"type": "boolean"}}),
            "a[]: another kind of value",
        ),
        (
            json!({"type": "object", "additionalProperties": text()}),
            json!({"type": "object", "additionalProperties": {"type": "integer"}}),
            "a{}: another kind of value",
        ),
        (
            json!({"type": "object"}),
            json!({"type": "object", "additionalProperties": false}),
            "a: there cannot be other fields now",
        ),
        (
            json!({"oneOf": [object("x"), object("y")]}),
            json!({"oneOf": [object("x"), object("z")]}),
            "a|1.y: the field is gone",
        ),
        (
            json!({"oneOf": [object("x"), object("y")]}),
            json!({"oneOf": [object("x")]}),
            "a: 0 variants instead of 2",
        ),
        (
            json!({"anyOf": [b(), text(), {"type": "null"}]}),
            json!({"anyOf": [b(), text()]}),
            "a: null is gone",
        ),
        (
            json!({"type": "array", "prefixItems": [b(), text()]}),
            json!({"anyOf": [b(), text()]}),
            "a: 2 variants instead of 0",
        ),
        (
            json!({"type": "array", "prefixItems": [b(), text()]}),
            json!({"type": "array", "prefixItems": [text(), b()]}),
            "a|0: another type",
        ),
        (
            json!({"type": "array", "prefixItems": [{"enum": ["a", "b"]}, text()]}),
            json!({"type": "array", "prefixItems": [{"enum": ["a", "c"]}, text()]}),
            "a|0: other values",
        ),
    ] {
        let wrong = told(old, new);
        assert!(
            wrong.iter().any(|w| w == expected),
            "{wrong:?} without {expected}"
        );
    }
    for (old, new) in [
        (json!({"allOf": [b()], "description": "One."}), b()),
        (
            json!({"enum": ["x", null]}),
            json!({"type": ["string", "null"], "enum": ["x", null]}),
        ),
        (
            json!({"type": "object"}),
            json!({"type": "object", "additionalProperties": true}),
        ),
        (
            json!({"oneOf": [object("x"), b(), object("y")]}),
            json!({"anyOf": [object("y"), object("x"), b()]}),
        ),
    ] {
        assert_eq!(told(old, new), Vec::<String>::new());
    }
}

#[test]
fn a_document_is_compared_with_the_routes() {
    let mut old = api().openapi(&info());
    assert_eq!(compare_operations(&old, &api()), Vec::<String>::new());
    let paths = old["paths"].as_object_mut().unwrap();
    paths.remove("/open");
    paths["/marks"]["post"]["operationId"] = json!("setMark");
    paths["/marks"]["post"]["x-permissions"] = json!(["marks.write"]);
    paths["/items"]["post"]["parameters"] = json!([{"name": "dry", "in": "query"}]);
    paths["/items"]["post"]["responses"]["418"] = json!({});
    paths["/marks"]["delete"]["x-permissions-any"] = json!(["items.write"]);
    old["components"]["parameters"]["IfMatch"]["required"] = json!(false);
    assert_eq!(
        compare_operations(&old, &api()),
        [
            "get /open: the operation is new",
            "delete /marks: other parameters",
            "delete /marks: another permission",
            "post /items: other parameters",
            "post /items: other answers",
            "post /marks: another operationId",
            "post /marks: another permission",
        ]
    );
}

#[test]
fn types_of_requests_and_answers_are_compared() {
    let built = api().openapi(&info());
    let told = |change: fn(&mut Value)| {
        let mut old = built.clone();
        change(&mut old);
        compare_operations(&old, &api())
    };
    let nothing = Vec::<String>::new();
    // What a path says for all its methods, and what is no method.
    let same = told(|old| {
        let path = &mut old["paths"]["/marks"];
        let own = path["delete"]["parameters"].take();
        path["delete"]["parameters"] = json!([]);
        path["summary"] = json!("Marks");
        path["parameters"] = own;
        path["post"]["parameters"] = json!([]);
    });
    // The other method of the path has them too then.
    assert_eq!(same, ["post /marks: other parameters"]);
    assert_eq!(
        told(|old| old["paths"]["/open"]["summary"] = json!("Open")),
        nothing
    );
    let body = told(|old| {
        let body = &mut old["paths"]["/items"]["post"]["requestBody"];
        body["content"]["application/json"]["schema"] =
            json!({"$ref": "#/components/schemas/Mark"});
        body["required"] = json!(false);
    });
    assert_eq!(
        body,
        [
            "post /items body: another type",
            "post /items body: must be there now"
        ]
    );
    let answer = told(|old| {
        let answer = &mut old["paths"]["/items"]["post"]["responses"]["201"];
        answer["content"]["application/json"]["schema"] =
            json!({"$ref": "#/components/schemas/Mark"});
    });
    assert_eq!(answer, ["post /items 201: another type"]);
    let parameter = told(|old| {
        old["components"]["parameters"]["IfMatch"]["schema"] = json!({"type": "integer"});
    });
    assert_eq!(parameter, ["delete /marks if-match: another kind of value"]);
}

#[test]
fn a_type_with_signs_in_its_name_stays() {
    #[derive(Serialize, JsonSchema)]
    #[schemars(rename = "Page<Home>")]
    struct Page {
        home: Home,
    }

    let route = Route::new(
        Method::Get,
        "/pages",
        "pages",
        Access::Public,
        get(|| async {}),
    );
    let route = route.returns::<Page>(200, || json!({"home": {"street": "a"}}));
    let external = ExternalDoc {
        info: info(),
        security_scheme: "accessKey",
        tags: Vec::new(),
        webhooks: serde_json::Map::new(),
    };
    let api: Api<()> = Api::new().module(vec![route]);
    let document = api.openapi_external(&external);
    let types = document["components"]["schemas"].as_object().unwrap();
    assert_eq!(types.keys().collect::<Vec<_>>(), ["Home", "Page<Home>"]);
}

#[test]
fn every_code_needs_a_word_in_the_documentation() {
    let missing = undocumented_errors(&api(), "- `session_required`: sign in.");
    assert!(missing.contains(&"name_taken"), "{missing:?}");
    assert!(!missing.contains(&"session_required"));
}
