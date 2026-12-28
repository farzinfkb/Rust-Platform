//! The names of components in a document that an existing contract already has.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use crate::openapi::{ApiInfo, COMPONENT_PREFIX, Sides, collect_refs, copy_required};
use crate::route::Api;

/// The components of the error envelope, which keep their names.
const ENVELOPE: [&str; 2] = ["Error", "ErrorCode"];
/// What the request side of a type is called after.
const INPUT: &str = "Input";

/// How components are called. By default like their Rust types.
#[derive(Debug, Clone, Default)]
pub(crate) struct Names {
    /// Rust name to name in the contract.
    given: BTreeMap<&'static str, &'static str>,
    /// Every component needs a given name.
    strict: bool,
    pub(crate) split: bool,
    /// Given twice.
    twice: Vec<&'static str>,
}

impl<S: Clone + Send + Sync + 'static> Api<S> {
    /// Calls components by the names of an existing contract, in the document and in every reference to them, so that the
    /// types which clients generate do not change: `("AcceptInvitation", "acceptInvitation")`. A document without this has
    /// the names of the Rust types.
    ///
    /// [`Api::validate_components`] refuses two components with one name, a name that is no identifier, one for a type that
    /// the document does not have, and with `strict` a component that is not in the list. The names of the error envelope
    /// stay.
    #[must_use]
    pub fn schema_names(
        mut self,
        names: impl IntoIterator<Item = (&'static str, &'static str)>,
        strict: bool,
    ) -> Self {
        for (rust, contract) in names {
            if self.names.given.insert(rust, contract).is_some() {
                self.names.twice.push(rust);
            }
        }
        self.names.strict = strict;
        self
    }

    /// Describes a type that both requests and answers have twice where the two differ: a field with a default may be left
    /// out of a request and is always there in an answer. The answer keeps the name, and the request gets `<Name>Input`.
    /// Without this there is one description, which fits both.
    #[must_use]
    pub const fn direction_split(mut self, on: bool) -> Self {
        self.names.split = on;
        self
    }

    /// The components as one JSON Schema document, `{"$schema": …, "title": …, "$defs": {name: schema}}`, without those of
    /// the error envelope.
    #[must_use]
    pub fn json_schema_defs(&self, title: &str) -> Value {
        let mut document = self.openapi(&ApiInfo {
            title: "",
            version: "",
            description: "",
        });
        let mut definitions = document["components"]["schemas"].take();
        if let Value::Object(definitions) = &mut definitions {
            definitions.retain(|name, _| !ENVELOPE.contains(&name.as_str()));
        }
        each_ref(&mut definitions, &mut |name| format!("#/$defs/{name}"));
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "title": title,
            "$defs": definitions,
        })
    }
}

impl Names {
    /// The name of a component in the document.
    pub(crate) fn of<'a>(&self, name: &'a str) -> &'a str {
        self.given.get(name).copied().unwrap_or(name)
    }

    /// Says what is wrong with the names of `components`, which have those of their Rust types.
    pub(crate) fn check(&self, components: &Value) -> Result<(), String> {
        if let Some(name) = self.twice.first() {
            return Err(format!("schema_names: {name} is there twice"));
        }
        let is_ours = |name: &str| !ENVELOPE.contains(&name);
        let mut given = self.given.keys();
        if let Some(name) = given.find(|n| !is_ours(n) || components.get(**n).is_none()) {
            return Err(format!("schema_names: there is no type {name} to name"));
        }
        let mut taken: BTreeMap<&str, &str> = ENVELOPE.map(|name| (name, name)).into();
        let components = components.as_object().into_iter().flatten();
        for (name, _) in components.filter(|(name, _)| is_ours(name)) {
            let given = self.of(name);
            let has_name = self.given.contains_key(name.as_str());
            if self.strict && !has_name {
                return Err(format!("schema_names: {name} has no name"));
            }
            // A generic type can have another one of its own.
            if has_name && !is_identifier(given) {
                return Err(format!("schema_names: {given:?} is no identifier"));
            }
            if let Some(other) = taken.insert(given, name) {
                return Err(format!("schema_names: {other} and {name} are both {given}"));
            }
        }
        Ok(())
    }

    /// Gives the components of a document their names.
    pub(crate) fn rename(&self, document: &mut Value) {
        if self.given.is_empty() {
            return;
        }
        if let Value::Object(schemas) = &mut document["components"]["schemas"] {
            let named = std::mem::take(schemas).into_iter();
            *schemas = named
                .map(|(name, schema)| (self.of(&name).to_owned(), schema))
                .collect();
        }
        each_ref(document, &mut |name| {
            format!("{COMPONENT_PREFIX}{}", self.of(name))
        });
    }
}

fn is_identifier(name: &str) -> bool {
    let mut letters = name.chars();
    letters
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && letters.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Rewrites every reference to a component.
fn each_ref(v: &mut Value, to: &mut impl FnMut(&str) -> String) {
    match v {
        Value::Array(items) => items.iter_mut().for_each(|x| each_ref(x, to)),
        Value::Object(fields) => {
            for (key, x) in fields {
                match x {
                    Value::String(reference) if key == "$ref" => {
                        if let Some(name) = reference.strip_prefix(COMPONENT_PREFIX) {
                            *reference = to(name);
                        }
                    }
                    _ => each_ref(x, to),
                }
            }
        }
        _ => {}
    }
}

/// Gives the types of requests a description of their own where that of answers is another one. Returns the names for them
/// that another type has.
pub(crate) fn split(
    paths: &mut Map<String, Value>,
    schemas: &mut Map<String, Value>,
    sides: &Sides,
) -> Vec<String> {
    let mut answered = BTreeSet::new();
    for operation in operations(paths) {
        collect_refs(&operation["responses"], schemas, &mut answered);
    }
    let mut answers = BTreeMap::new();
    let both = || sides.accepted.intersection(&answered);
    for name in both() {
        let (Some(schema), Some(as_sent)) = (schemas.get(name), sides.sent.get(name)) else {
            continue;
        };
        let mut answer = schema.clone();
        copy_required(&mut answer, as_sent);
        if answer != *schema {
            answers.insert(name.clone(), answer);
        }
    }
    // One that has such a type in it has two sides as well.
    loop {
        let mut more = Vec::new();
        for name in both().filter(|name| !answers.contains_key(*name)) {
            if let Some(schema) = schemas.get(name)
                && refers_to(schema, &answers)
            {
                more.push((name.clone(), schema.clone()));
            }
        }
        if more.is_empty() {
            break;
        }
        answers.extend(more);
    }
    let split: BTreeSet<String> = answers.keys().cloned().collect();
    let mut to_input = |name: &str| {
        let input = if split.contains(name) { INPUT } else { "" };
        format!("{COMPONENT_PREFIX}{name}{input}")
    };
    let mut taken = Vec::new();
    for (name, answer) in answers {
        if let Some(mut input) = schemas.insert(name.clone(), answer) {
            each_ref(&mut input, &mut to_input);
            let name = format!("{name}{INPUT}");
            if schemas.insert(name.clone(), input).is_some() {
                taken.push(name);
            }
        }
    }
    for name in sides.accepted.difference(&answered) {
        if let Some(schema) = schemas.get_mut(name) {
            each_ref(schema, &mut to_input);
        }
    }
    let items = paths.values_mut().filter_map(Value::as_object_mut);
    for operation in items.flat_map(Map::values_mut) {
        for part in ["requestBody", "parameters"] {
            if let Some(part) = operation.get_mut(part) {
                each_ref(part, &mut to_input);
            }
        }
    }
    taken
}

fn operations(paths: &Map<String, Value>) -> impl Iterator<Item = &Value> {
    let items = paths.values().filter_map(Value::as_object);
    items.flat_map(Map::values)
}

fn refers_to(schema: &Value, names: &BTreeMap<String, Value>) -> bool {
    match schema {
        Value::Array(items) => items.iter().any(|x| refers_to(x, names)),
        Value::Object(fields) => fields.iter().any(|(key, x)| match x {
            Value::String(reference) if key == "$ref" => reference
                .strip_prefix(COMPONENT_PREFIX)
                .is_some_and(|name| names.contains_key(name)),
            _ => refers_to(x, names),
        }),
        _ => false,
    }
}
