//! Checks for the tests of an application: that its router, its document and its contract say the same.

use std::collections::{BTreeMap, BTreeSet};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Map, Value};
use tower::ServiceExt as _;

use crate::inventory::RouteEntry;
use crate::openapi::ApiInfo;
use crate::paths::{literal, parameter};
use crate::route::Api;

/// A method that no route has.
const UNKNOWN: &str = "PROBE";

/// Asks the finished router for every route of [`Api::inventory`] and tells what is not as the table says: a route that is
/// not there, one with another method, and one that lets in somebody who has not signed in.
///
/// Only requests without a session are sent, and no public route is run. Leave out a layer that refuses every such request:
/// it hides whether anything is behind it, which is told too.
pub async fn probe_router(routes: &[RouteEntry], router: &Router) -> Vec<String> {
    let mut wrong = Vec::new();
    for route in routes {
        let named = format!("{} {}", route.method, route.path);
        let path = sample(route.path);
        let Some(answer) = ask(router, UNKNOWN, &path).await else {
            wrong.push(format!("{named}: no request can ask for it"));
            continue;
        };
        if matches!(answer.0, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            wrong.push(format!(
                "{named}: a layer in front answers {}, so nobody can tell whether it is mounted",
                answer.0
            ));
            continue;
        }
        if answer.0 != StatusCode::METHOD_NOT_ALLOWED {
            wrong.push(format!("{named}: not mounted, {} to a probe", answer.0));
            continue;
        }
        let mut methods = answer.1.split(',').map(str::trim);
        if !methods.any(|method| method == route.method) {
            wrong.push(format!("{named}: mounted for {} only", answer.1));
            continue;
        }
        if route.access == "public" {
            continue;
        }
        if let Some((status, _)) = ask(router, route.method, &path).await
            && !matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
        {
            wrong.push(format!("{named}: {status} without a session"));
        }
    }
    wrong
}

/// The status and the `Allow` of an answer.
async fn ask(router: &Router, method: &str, path: &str) -> Option<(StatusCode, String)> {
    let method = Method::from_bytes(method.as_bytes()).ok()?;
    let request = Request::builder().method(method).uri(path);
    let request = request.body(Body::empty()).ok()?;
    let answer = router.clone().oneshot(request).await;
    let answer = answer.unwrap_or_else(|never| match never {});
    let allow = answer.headers().get(header::ALLOW);
    let allow = allow.and_then(|v| v.to_str().ok()).unwrap_or_default();
    Some((answer.status(), allow.to_owned()))
}

/// A path with something in the place of each parameter.
fn sample(path: &str) -> String {
    let parts = path.split('/').map(|part| match parameter(part) {
        Some((before, _)) => literal(before) + "0",
        None => literal(part),
    });
    let parts: Vec<_> = parts.collect();
    parts.join("/")
}

/// The error codes of the routes that a document does not name in backticks, so that no code is added without a word on it.
pub fn undocumented_errors<S: Clone + Send + Sync + 'static>(
    api: &Api<S>,
    markdown: &str,
) -> Vec<&'static str> {
    let codes = api.error_codes().into_iter();
    codes
        .filter(|code| !markdown.contains(&format!("`{code}`")))
        .collect()
}

/// Compares the types of two contracts, [`Api::json_schema_defs`] or the `components.schemas` of OpenAPI documents: which
/// are missing or new, and per type what kind of value it is, the fields, which of them must be there, which can be null,
/// whether there can be others, the values of enums and the variants. Wording, formats and limits are not compared, because
/// generators differ in them.
pub fn compare_defs(baseline: &Value, built: &Value) -> Vec<String> {
    let mut wrong = Vec::new();
    let none = Map::new();
    let (old, new) = (
        definitions(baseline).unwrap_or(&none),
        definitions(built).unwrap_or(&none),
    );
    missing("type", old.keys(), new.keys(), "", &mut wrong);
    for (name, schema) in old {
        if let Some(other) = new.get(name) {
            compare(name, schema, other, &mut wrong);
        }
    }
    wrong
}

fn definitions(document: &Value) -> Option<&Map<String, Value>> {
    let inside = document.get("$defs");
    inside
        .or_else(|| document.pointer("/components/schemas"))?
        .as_object()
}

fn missing<'a>(
    what: &str,
    old: impl Iterator<Item = &'a String> + Clone,
    new: impl Iterator<Item = &'a String> + Clone,
    at: &str,
    wrong: &mut Vec<String>,
) {
    let (old, new): (BTreeSet<_>, BTreeSet<_>) = (old.collect(), new.collect());
    wrong.extend(
        old.difference(&new)
            .map(|name| format!("{at}{name}: the {what} is gone")),
    );
    wrong.extend(
        new.difference(&old)
            .map(|name| format!("{at}{name}: the {what} is new")),
    );
}

fn compare(at: &str, old: &Value, new: &Value, wrong: &mut Vec<String>) {
    let ((plain_old, old_null), (plain_new, new_null)) = (plain(old), plain(new));
    if old_null != new_null {
        wrong.push(format!(
            "{at}: null {}",
            if new_null { "is new" } else { "is gone" }
        ));
    }
    compare_plain(at, plain_old, plain_new, wrong);
}

/// The variants of two types, each with the one that says the same. `ordered`: they are the parts of a tuple.
fn compare_parts(at: &str, old: &[&Value], new: &[&Value], ordered: bool, wrong: &mut Vec<String>) {
    if old.len() != new.len() {
        wrong.push(format!(
            "{at}: {} variants instead of {}",
            new.len(),
            old.len()
        ));
        return;
    }
    let mut left = new.to_vec();
    let mut other = Vec::new();
    for (nth, was) in old.iter().enumerate() {
        let same = |is: &&Value| {
            let mut wrong = Vec::new();
            compare("", was, is, &mut wrong);
            wrong.is_empty()
        };
        match left.iter().position(same).filter(|_| !ordered) {
            Some(place) => {
                left.remove(place);
            }
            None => other.push((nth, *was)),
        }
    }
    for ((nth, was), is) in other.into_iter().zip(left) {
        compare(&format!("{at}|{nth}"), was, is, wrong);
    }
}

fn compare_plain(at: &str, old: &Value, new: &Value, wrong: &mut Vec<String>) {
    if values(old) != values(new) {
        wrong.push(format!("{at}: other values"));
    }
    let mut composed = false;
    for (words, ordered) in [
        (&["oneOf", "anyOf"][..], false),
        (&["allOf"], false),
        (&["prefixItems"], true),
    ] {
        // Values to choose from are compared as a set.
        let choice = words.contains(&"anyOf");
        let (was, is) = (parts(old, words, choice), parts(new, words, choice));
        composed |= !was.is_empty() || !is.is_empty();
        compare_parts(at, &was, &is, ordered, wrong);
    }
    let told = |v: &Value| v["$ref"].is_null() && (!composed || !v["type"].is_null());
    if told(old) && told(new) && kinds(old) != kinds(new) {
        wrong.push(format!("{at}: another kind of value"));
    }
    let (was, is) = (strings(&old["required"]), strings(&new["required"]));
    for name in was.symmetric_difference(&is) {
        let now = if is.contains(name) {
            "must"
        } else {
            "need not"
        };
        wrong.push(format!("{at}.{name}: {now} be there now"));
    }
    if let (Value::Object(was), Value::Object(is)) = (&old["properties"], &new["properties"]) {
        missing("field", was.keys(), is.keys(), &format!("{at}."), wrong);
        for (name, schema) in was {
            if let Some(other) = is.get(name) {
                compare(&format!("{at}.{name}"), schema, other, wrong);
            }
        }
    } else if old["properties"].is_object() != new["properties"].is_object() {
        wrong.push(format!("{at}: an object on one side only"));
    }
    let (was, is) = (&old["items"], &new["items"]);
    if was.is_object() || is.is_object() {
        compare(&format!("{at}[]"), was, is, wrong);
    }
    let (was, is) = (&old["additionalProperties"], &new["additionalProperties"]);
    if was.is_object() || is.is_object() {
        compare(&format!("{at}{{}}"), was, is, wrong);
    } else if (*was == false) != (*is == false) {
        let now = if *is == false { "cannot" } else { "can" };
        wrong.push(format!("{at}: there {now} be other fields now"));
    }
    if old["$ref"] != new["$ref"] {
        let (was, is) = (name_of(&old["$ref"]), name_of(&new["$ref"]));
        if was != is {
            wrong.push(format!("{at}: another type"));
        }
    }
}

/// A schema without its way of saying "or null" and without a wrapping of one, and whether it said "or null".
fn plain(schema: &Value) -> (&Value, bool) {
    if let Some([one]) = schema["allOf"].as_array().map(Vec::as_slice) {
        return plain(one);
    }
    let listed = |word: &str| {
        let all = schema[word].as_array();
        all.is_some_and(|all| all.iter().any(|v| v.is_null() || v == "null"))
    };
    let mut null = listed("type") || listed("enum");
    for word in ["anyOf", "oneOf"] {
        let Some(all) = schema[word].as_array() else {
            continue;
        };
        let mut others = all.iter().filter(|v| v["type"] != "null");
        null |= all.iter().any(|v| v["type"] == "null");
        if let (Some(one), None) = (others.next(), others.next()) {
            let (one, inside) = plain(one);
            return (one, null || inside);
        }
    }
    (schema, null)
}

/// What is under these words of a schema. Of a choice only what is more than a value.
fn parts<'a>(schema: &'a Value, words: &[&str], choice: bool) -> Vec<&'a Value> {
    let all = words.iter().filter_map(|word| schema[*word].as_array());
    all.flatten()
        .filter(|v| !choice || (v["type"] != "null" && values(v).is_empty()))
        .collect()
}

/// What kinds of JSON values it takes, without null. Empty for any.
fn kinds(schema: &Value) -> BTreeSet<&str> {
    let mut all: BTreeSet<&str> = match &schema["type"] {
        Value::String(one) => [one.as_str()].into(),
        more => strings(more),
    };
    if all.is_empty() {
        let one = schema.get("const").into_iter();
        let listed = schema["enum"].as_array().into_iter().flatten();
        all.extend(one.chain(listed).map(|value| match value {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Number(n) if n.is_f64() => "number",
            Value::Number(_) => "integer",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        }));
        for word in ["oneOf", "anyOf"] {
            all.extend(
                schema[word]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(kinds),
            );
        }
    }
    all.remove("null");
    all
}

fn name_of(reference: &Value) -> Option<&str> {
    reference.as_str()?.rsplit('/').next()
}

fn strings(list: &Value) -> BTreeSet<&str> {
    let items = list.as_array().into_iter().flatten();
    items.filter_map(Value::as_str).collect()
}

/// The values of an enum, whichever way it is written.
fn values(schema: &Value) -> BTreeSet<String> {
    if let Some(one) = schema.get("const") {
        return [one.to_string()].into();
    }
    if let Some(all) = schema["enum"].as_array() {
        let named = all.iter().filter(|v| !v.is_null());
        return named.map(Value::to_string).collect();
    }
    let parts = schema["oneOf"]
        .as_array()
        .or_else(|| schema["anyOf"].as_array());
    let parts = parts.into_iter().flatten();
    parts.flat_map(values).collect()
}

/// Compares the operations of an OpenAPI document with those of the [`Api`]: which are missing or new, and per operation
/// its id, its parameters, its JSON body, its answers, the JSON of those that are a success, and its permissions. Types with
/// a name are compared by that: [`compare_defs`] looks into them. The CSRF header and `Accept-Language` belong to the
/// document as a whole and are not compared.
pub fn compare_operations<S: Clone + Send + Sync + 'static>(
    baseline: &Value,
    api: &Api<S>,
) -> Vec<String> {
    let info = ApiInfo {
        title: "",
        version: "",
        description: "",
    };
    let built = api.openapi(&info);
    let (old, new) = (operations(baseline), operations(&built));
    let mut wrong = Vec::new();
    missing("operation", old.keys(), new.keys(), "", &mut wrong);
    for (name, (old_path, was)) in &old {
        let Some((new_path, is)) = new.get(name) else {
            continue;
        };
        if was["operationId"] != is["operationId"] {
            wrong.push(format!("{name}: another operationId"));
        }
        let had = parameters(baseline, old_path, was);
        let has = parameters(&built, new_path, is);
        let needed = |all: &Parameters| -> BTreeSet<_> {
            let all = all.iter();
            all.map(|(key, (required, _))| (key.clone(), *required))
                .collect()
        };
        if needed(&had) != needed(&has) {
            wrong.push(format!("{name}: other parameters"));
        }
        for (key, (_, was)) in &had {
            // One that need not be there can say so with null or without.
            if let Some((_, is)) = has.get(key) {
                let at = format!("{name} {}", key.0);
                compare_plain(&at, plain(was).0, plain(is).0, &mut wrong);
            }
        }
        compare_bodies(name, (baseline, was), (&built, is), &mut wrong);
        let answers = |v: &Value| -> BTreeSet<String> {
            let all = v["responses"].as_object().into_iter().flatten();
            all.map(|(status, _)| status.clone()).collect()
        };
        if answers(was) != answers(is) {
            wrong.push(format!("{name}: other answers"));
        }
        if permissions(was) != permissions(is) {
            wrong.push(format!("{name}: another permission"));
        }
    }
    wrong
}

/// The JSON of a request and of the answers that are a success. A status that only one has is told elsewhere.
fn compare_bodies(
    name: &str,
    (baseline, was): (&Value, &Value),
    (built, is): (&Value, &Value),
    wrong: &mut Vec<String>,
) {
    let json = |v: &Value| v["content"]["application/json"]["schema"].clone();
    let old = resolved(baseline, &was["requestBody"]);
    let new = resolved(built, &is["requestBody"]);
    compare(&format!("{name} body"), &json(old), &json(new), wrong);
    if (old["required"] == true) != (new["required"] == true) {
        let now = if new["required"] == true {
            "must"
        } else {
            "need not"
        };
        wrong.push(format!("{name} body: {now} be there now"));
    }
    let answers = was["responses"].as_object().into_iter().flatten();
    for (status, old) in answers.filter(|(status, _)| status.starts_with('2')) {
        if let Some(new) = is["responses"].get(status) {
            let (old, new) = (resolved(baseline, old), resolved(built, new));
            compare(&format!("{name} {status}"), &json(old), &json(new), wrong);
        }
    }
}

/// What a reference inside the document leads to.
fn resolved<'a>(document: &'a Value, part: &'a Value) -> &'a Value {
    let place = part["$ref"].as_str().and_then(|r| r.strip_prefix('#'));
    place.and_then(|p| document.pointer(p)).unwrap_or(part)
}

/// Each operation with the item of its path.
fn operations(document: &Value) -> BTreeMap<String, (&Value, &Value)> {
    const METHODS: [&str; 8] = [
        "get", "put", "post", "delete", "options", "head", "patch", "trace",
    ];
    let paths = document["paths"].as_object().into_iter().flatten();
    let all = paths.flat_map(|(path, item)| {
        let fields = item.as_object().into_iter().flatten();
        let methods = fields.filter(|(field, _)| METHODS.contains(&field.as_str()));
        methods.map(move |(method, operation)| (format!("{method} {path}"), (item, operation)))
    });
    all.collect()
}

/// By name and place: whether it must be there, and its schema.
type Parameters<'a> = BTreeMap<(String, String), (bool, &'a Value)>;

fn parameters<'a>(document: &'a Value, path: &'a Value, operation: &'a Value) -> Parameters<'a> {
    // Those of the operation come last, for they replace those of the path.
    let all = [path, operation].into_iter();
    let all = all.flat_map(|v| v["parameters"].as_array().into_iter().flatten());
    let all = all.map(|p| {
        let p = resolved(document, p);
        let mut name = p["name"].as_str().unwrap_or_default().to_owned();
        let place = p["in"].as_str().unwrap_or_default().to_owned();
        if place == "header" {
            name.make_ascii_lowercase();
        }
        ((name, place), (p["required"] == true, &p["schema"]))
    });
    all.filter(|((name, _), _)| !matches!(name.as_str(), "x-csrftoken" | "accept-language"))
        .collect()
}

/// Those that a caller needs, and those of which one is enough.
fn permissions(operation: &Value) -> (BTreeSet<&str>, BTreeSet<&str>) {
    let mut all = strings(&operation["x-permissions"]);
    all.extend(operation["x-permission"].as_str());
    (all, strings(&operation["x-permissions-any"]))
}
