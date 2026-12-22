//! OpenAPI 3.x to TypeScript generator; `serde_json` is its only dependency.
//!
//! The output has the shape openapi-typescript 7 gives (`paths`, `components`, `operations`),
//! followed by named aliases: a schema by its name, and for each operation (by its operationId in
//! PascalCase) its path parameters, query, JSON body and success body. A schema named `ErrorCode`
//! that is an `enum` is the list of codes of the `{"error":{"code","message","fields"}}` envelope
//! and gets a documented alias.
//!
//! What JSON Schema says that TypeScript cannot (minimum, maxLength, pattern) is left to the server's checks;
//! `format`, `default` and `description` become doc comments. `example`/`examples` are ignored.
//!
//! [`generate`] is pure (it builds anywhere, wasm32 included); [`write_if_changed`] needs the
//! default `fs` feature.

mod aliases;
mod error;
mod refs;

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

pub use error::Error;
use refs::{BadRef, bad_ref, percent_decoded, ref_type};

const METHODS: [&str; 8] = [
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];
const GROUPS: [&str; 4] = ["query", "header", "path", "cookie"];
/// keywords that narrow the type of the `$ref` they stand beside
const NARROWING: [&str; 8] = [
    "const",
    "enum",
    "properties",
    "items",
    "prefixItems",
    "allOf",
    "oneOf",
    "anyOf",
];
/// names an alias may not take: what the file declares or uses, and TypeScript's own types
const TAKEN: &[&str] = &[
    "paths",
    "webhooks",
    "components",
    "operations",
    "Record",
    "NonNullable",
    "string",
    "number",
    "boolean",
    "null",
    "undefined",
    "unknown",
    "never",
    "any",
    "object",
    "void",
    "symbol",
    "bigint",
    "type",
    "interface",
    "keyof",
    "$defs",
    // reserved words: legal in a schema name, never as a type alias
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "function",
    "if",
    "import",
    "in",
    "instanceof",
    "new",
    "return",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "var",
    "while",
    "with",
    "implements",
    "let",
    "package",
    "private",
    "protected",
    "public",
    "static",
    "yield",
    "await",
];

/// text for a `//` comment: the characters that end a line in TypeScript become spaces, so a
/// document's title or schema name can never continue as code
fn line_comment(s: &str) -> String {
    s.replace(['\n', '\r', '\u{2028}', '\u{2029}'], " ")
}

/// how loosely a type binds: a union member needs no parentheses, an array item or an intersection member may
#[derive(Clone, Copy, PartialEq, Eq)]
enum Prec {
    Union,
    Inter,
    Atom,
}

struct Ts(String, Prec);

fn atom(s: impl Into<String>) -> Ts {
    Ts(s.into(), Prec::Atom)
}

fn union(ts: Vec<Ts>) -> Ts {
    let mut seen = HashSet::new();
    let mut parts: Vec<Ts> = ts
        .into_iter()
        .filter(|t| seen.insert(t.0.clone()))
        .collect();
    match parts.len() {
        0 => atom("never"),
        1 => parts.remove(0),
        _ => Ts(
            parts
                .into_iter()
                .map(|t| t.0)
                .collect::<Vec<_>>()
                .join(" | "),
            Prec::Union,
        ),
    }
}

fn inter(ts: Vec<Ts>) -> Ts {
    let mut parts = ts;
    match parts.len() {
        0 => atom("unknown"),
        1 => parts.remove(0),
        _ => Ts(
            parts
                .into_iter()
                .map(|t| {
                    if t.1 == Prec::Union {
                        format!("({})", t.0)
                    } else {
                        t.0
                    }
                })
                .collect::<Vec<_>>()
                .join(" & "),
            Prec::Inter,
        ),
    }
}

fn pad(n: usize) -> String {
    "    ".repeat(n)
}

fn lit_str(s: &str) -> String {
    // JSON leaves these two raw; older TypeScript parsers read them as line ends in a literal.
    serde_json::to_string(s)
        .unwrap_or_default()
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn is_ident(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// a property name as TypeScript takes it: bare when it can be, else quoted
fn key(name: &str) -> String {
    if is_ident(name) {
        name.to_string()
    } else {
        lit_str(name)
    }
}

/// a status as a key: `200` bare, `default` and `4XX` quoted
fn status_key(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        s.to_string()
    } else {
        lit_str(s)
    }
}

fn literal(v: &Value) -> String {
    match v {
        Value::String(s) => lit_str(s),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".into(),
        _ => "unknown".into(),
    }
}

/// `users.set_password` -> `UsersSetPassword`
fn pascal(id: &str) -> String {
    let mut out = String::new();
    for part in id
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|p| !p.is_empty())
    {
        let mut cs = part.chars();
        if let Some(f) = cs.next() {
            out.push(f.to_ascii_uppercase());
            out.extend(cs);
        }
    }
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        format!("Op{out}")
    } else {
        out
    }
}

/// the doc comment of a schema, a parameter or a response (empty when it says nothing)
fn doc_lines(lines: &[String], ind: usize) -> String {
    let lines: Vec<String> = lines.iter().map(|l| l.replace("*/", "*\\/")).collect();
    match lines.as_slice() {
        [] => String::new(),
        [one] if !one.contains('\n') => format!("{}/** {one} */\n", pad(ind)),
        _ => {
            let mut s = format!("{}/**\n", pad(ind));
            for l in &lines {
                for (i, part) in l.split('\n').enumerate() {
                    let part = part.trim_end();
                    let lead = if i == 0 { "" } else { "    " };
                    if part.is_empty() {
                        s += &format!("{} *\n", pad(ind));
                    } else {
                        s += &format!("{} * {lead}{part}\n", pad(ind));
                    }
                }
            }
            s + &format!("{} */\n", pad(ind))
        }
    }
}

fn schema_doc(s: &Value, ind: usize) -> String {
    let mut lines = Vec::new();
    if let Some(f) = s.get("format").and_then(Value::as_str) {
        lines.push(format!("Format: {f}"));
    }
    if let Some(d) = s.get("description").and_then(Value::as_str) {
        lines.push(format!("@description {d}"));
    }
    if let Some(d) = s.get("default") {
        lines.push(format!("@default {d}"));
    }
    if s.get("deprecated") == Some(&Value::Bool(true)) {
        lines.push("@deprecated".into());
    }
    doc_lines(&lines, ind)
}

fn desc_doc(d: Option<&str>, ind: usize) -> String {
    d.map(|d| doc_lines(&[format!("@description {d}")], ind))
        .unwrap_or_default()
}

/// References followed from one to the next.
const MAX_REFS: usize = 32;

struct Gen<'a> {
    doc: &'a Value,
}

impl<'a> Gen<'a> {
    fn new(doc: &'a Value) -> Self {
        Gen { doc }
    }

    /// what `v` stands for: a component may itself be a reference (one that leads back to itself is nothing)
    fn resolve(&self, mut v: &'a Value) -> &'a Value {
        for _ in 0..MAX_REFS {
            let Some(path) = v
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|r| r.strip_prefix('#'))
            else {
                return v;
            };
            v = self
                .doc
                .pointer(&percent_decoded(path))
                .unwrap_or(&Value::Null);
        }
        &Value::Null
    }

    /// the TypeScript type of a schema; `ind` is the depth its object literals open at
    fn ty(&self, s: &Value, ind: usize) -> Ts {
        let o = match s {
            Value::Bool(false) => return atom("never"),
            Value::Object(o) => o,
            _ => return atom("unknown"),
        };
        let nullable = o.get("nullable") == Some(&Value::Bool(true));
        let with_null = |t: Ts| {
            if nullable {
                union(vec![t, atom("null")])
            } else {
                t
            }
        };
        if let Some(r) = o.get("$ref").and_then(Value::as_str) {
            let mut parts = vec![atom(ref_type(r))];
            // JSON Schema applies what stands beside a `$ref` too: serde's tag of an enum variant
            // is there. Annotations and a bare `type` add nothing to the type.
            if NARROWING.iter().any(|k| o.contains_key(*k)) {
                parts.extend(self.parts(o, ind));
            }
            return with_null(inter(parts));
        }
        let parts = self.parts(o, ind);
        with_null(if parts.is_empty() {
            atom("unknown")
        } else {
            inter(parts)
        })
    }

    /// what each keyword of a schema (its `$ref` aside) says of the type; all of it holds at once
    fn parts(&self, o: &Map<String, Value>, ind: usize) -> Vec<Ts> {
        let mut parts = Vec::new();
        let types = types_of(o);
        if let Some(c) = o.get("const") {
            parts.push(atom(literal(c)));
        } else if let Some(Value::Array(e)) = o.get("enum") {
            let mut ts: Vec<Ts> = e.iter().map(|v| atom(literal(v))).collect();
            if types.contains(&"null") {
                ts.push(atom("null"));
            }
            parts.push(union(ts));
        } else if !types.is_empty() {
            parts.push(union(
                types.iter().map(|t| self.one_type(o, t, ind)).collect(),
            ));
        }
        if let Some(Value::Array(xs)) = o.get("allOf") {
            parts.push(inter(xs.iter().map(|x| self.ty(x, ind)).collect()));
        }
        for kw in ["oneOf", "anyOf"] {
            if let Some(Value::Array(xs)) = o.get(kw) {
                parts.push(union(xs.iter().map(|x| self.ty(x, ind)).collect()));
            }
        }
        parts
    }

    fn one_type(&self, o: &Map<String, Value>, t: &str, ind: usize) -> Ts {
        match t {
            "string" => atom("string"),
            "integer" | "number" => atom("number"),
            "boolean" => atom("boolean"),
            "null" => atom("null"),
            "array" if o.contains_key("prefixItems") => self.tuple(o, ind),
            "array" => {
                let item = o
                    .get("items")
                    .map_or_else(|| atom("unknown"), |i| self.ty(i, ind));
                atom(if item.1 == Prec::Atom {
                    format!("{}[]", item.0)
                } else {
                    format!("({})[]", item.0)
                })
            }
            "object" => self.object(o, ind),
            _ => atom("unknown"),
        }
    }

    /// `prefixItems`: `[A, B?, ...C[]]`. Items past `minItems` are optional; the rest is left out when
    /// `items` is `false` or `maxItems` leaves no room for it.
    fn tuple(&self, o: &Map<String, Value>, ind: usize) -> Ts {
        let bound = |k: &str| {
            let n = o.get(k).and_then(Value::as_u64)?;
            usize::try_from(n).ok()
        };
        let (min, max) = (bound("minItems").unwrap_or(0), bound("maxItems"));
        let mut prefix: Vec<&Value> = o
            .get("prefixItems")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .collect();
        let open =
            max.is_none_or(|m| m > prefix.len()) && o.get("items") != Some(&Value::Bool(false));
        prefix.truncate(max.unwrap_or(usize::MAX));
        let group = |t: Ts| {
            if t.1 == Prec::Atom {
                t.0
            } else {
                format!("({})", t.0)
            }
        };
        let mut parts: Vec<String> = prefix
            .into_iter()
            .enumerate()
            .map(|(i, s)| {
                let t = self.ty(s, ind);
                if i < min {
                    t.0
                } else {
                    format!("{}?", group(t))
                }
            })
            .collect();
        if open {
            let rest = o
                .get("items")
                .map_or_else(|| atom("unknown"), |i| self.ty(i, ind));
            parts.push(format!("...{}[]", group(rest)));
        }
        atom(format!("[{}]", parts.join(", ")))
    }

    fn object(&self, o: &Map<String, Value>, ind: usize) -> Ts {
        let props = o
            .get("properties")
            .and_then(Value::as_object)
            .filter(|p| !p.is_empty());
        let extra = o.get("additionalProperties");
        // A map with number keys: schemars writes the values under a pattern of the key.
        let patterns = o.get("patternProperties").and_then(Value::as_object);
        if let (None, Some(patterns)) = (props, patterns.filter(|p| !p.is_empty())) {
            let mut types: Vec<String> = Vec::new();
            for schema in patterns.values() {
                let t = self.ty(schema, ind + 1).0;
                if !types.contains(&t) {
                    types.push(t);
                }
            }
            return atom(format!(
                "{{\n{}[key: string]: {};\n{}}}",
                pad(ind + 1),
                types.join(" | "),
                pad(ind)
            ));
        }
        let Some(props) = props else {
            return match extra {
                Some(Value::Bool(false)) => atom("Record<string, never>"),
                Some(s @ Value::Object(m)) if !m.is_empty() => {
                    let t = self.ty(s, ind + 1);
                    atom(format!(
                        "{{\n{}[key: string]: {};\n{}}}",
                        pad(ind + 1),
                        t.0,
                        pad(ind)
                    ))
                }
                // no properties and nothing said of the rest: any object (openapi-typescript's
                // --empty-objects-unknown); JSON Schema allows any property there
                _ => atom(format!(
                    "{{\n{}[key: string]: unknown;\n{}}}",
                    pad(ind + 1),
                    pad(ind)
                )),
            };
        };
        let required: HashSet<&str> = o
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let mut s = String::from("{\n");
        for (name, ps) in props {
            s += &schema_doc(ps, ind + 1);
            let opt = if required.contains(name.as_str()) {
                ""
            } else {
                "?"
            };
            s += &format!(
                "{}{}{opt}: {};\n",
                pad(ind + 1),
                key(name),
                self.ty(ps, ind + 1).0
            );
        }
        // with properties the rest can only be `unknown`: an index type must take every property's type
        if matches!(extra, Some(Value::Bool(true)))
            || extra.is_some_and(|e| e.as_object().is_some())
            || patterns.is_some_and(|p| !p.is_empty())
        {
            s += &format!("{}[key: string]: unknown;\n", pad(ind + 1));
        }
        s += &format!("{}}}", pad(ind));
        atom(s)
    }

    /// the type of a parameter: its `$ref` when it is one, else its schema's
    fn param_type(&self, p: &Value, ind: usize) -> String {
        match p.get("$ref").and_then(Value::as_str) {
            Some(r) => ref_type(r),
            None => self.ty(p.get("schema").unwrap_or(&Value::Null), ind).0,
        }
    }

    /// `parameters: { query?; header?; path?; cookie? }` of these parameters (a path's, then its operation's)
    fn params_block(&self, lists: &[&'a Value], ind: usize) -> String {
        let mut by_key: Vec<(String, String, &'a Value)> = Vec::new();
        for list in lists {
            for p in list.as_array().into_iter().flatten() {
                let r = self.resolve(p);
                let (Some(name), Some(at)) = (r["name"].as_str(), r["in"].as_str()) else {
                    continue;
                };
                by_key.retain(|(n, i, _)| !(n == name && i == at));
                by_key.push((name.to_string(), at.to_string(), p));
            }
        }
        let mut s = format!("{}parameters: {{\n", pad(ind));
        for g in GROUPS {
            let mine: Vec<&(String, String, &Value)> =
                by_key.iter().filter(|(_, at, _)| at == g).collect();
            if mine.is_empty() {
                s += &format!("{}{g}?: never;\n", pad(ind + 1));
                continue;
            }
            let any_required = mine
                .iter()
                .any(|(_, _, p)| self.resolve(p)["required"] == Value::Bool(true));
            s += &format!(
                "{}{g}{}: {{\n",
                pad(ind + 1),
                if any_required { "" } else { "?" }
            );
            for (name, _, p) in mine {
                let r = self.resolve(p);
                if p.get("$ref").is_none() {
                    let d = r
                        .get("description")
                        .or_else(|| r["schema"].get("description"))
                        .and_then(Value::as_str);
                    s += &desc_doc(d, ind + 2);
                }
                let opt = if r["required"] == Value::Bool(true) {
                    ""
                } else {
                    "?"
                };
                s += &format!(
                    "{}{}{opt}: {};\n",
                    pad(ind + 2),
                    key(name),
                    self.param_type(p, ind + 2)
                );
            }
            s += &format!("{}}};\n", pad(ind + 1));
        }
        s + &format!("{}}};\n", pad(ind))
    }

    fn content(&self, c: &Value, ind: usize) -> String {
        let mut s = format!("{}content: {{\n", pad(ind));
        for (ct, m) in c.as_object().into_iter().flatten() {
            let t = m
                .get("schema")
                .map_or_else(|| atom("unknown"), |sc| self.ty(sc, ind + 1));
            s += &format!("{}{}: {};\n", pad(ind + 1), lit_str(ct), t.0);
        }
        s + &format!("{}}};\n", pad(ind))
    }

    /// a response as a type (an object literal opening at `ind`)
    fn response(&self, r: &Value, ind: usize) -> String {
        if let Some(rf) = r.get("$ref").and_then(Value::as_str) {
            return ref_type(rf);
        }
        let mut s = format!("{{\n{}headers: {{\n", pad(ind + 1));
        for (name, h) in r
            .get("headers")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let opt = if self.resolve(h)["required"] == Value::Bool(true) {
                ""
            } else {
                "?"
            };
            s += &format!(
                "{}{}{opt}: {};\n",
                pad(ind + 2),
                key(name),
                self.param_type(h, ind + 2)
            );
        }
        s += &format!(
            "{}[name: string]: unknown;\n{}}};\n",
            pad(ind + 2),
            pad(ind + 1)
        );
        match r
            .get("content")
            .filter(|c| c.as_object().is_some_and(|m| !m.is_empty()))
        {
            Some(c) => s += &self.content(c, ind + 1),
            None => s += &format!("{}content?: never;\n", pad(ind + 1)),
        }
        s + &format!("{}}}", pad(ind))
    }

    fn request_body(&self, b: Option<&Value>, ind: usize) -> String {
        let Some(b) = b else {
            return format!("{}requestBody?: never;\n", pad(ind));
        };
        let opt = if self.resolve(b)["required"] == Value::Bool(true) {
            ""
        } else {
            "?"
        };
        if let Some(r) = b.get("$ref").and_then(Value::as_str) {
            return format!("{}requestBody{opt}: {};\n", pad(ind), ref_type(r));
        }
        let mut s = format!("{}requestBody{opt}: {{\n", pad(ind));
        s += &self.content(&b["content"], ind + 1);
        s + &format!("{}}};\n", pad(ind))
    }

    /// an operation as a type (an object literal opening at `ind`)
    fn operation(&self, op: &'a Value, path_params: &'a Value, ind: usize) -> String {
        let mut s = String::from("{\n");
        s += &self.params_block(&[path_params, &op["parameters"]], ind + 1);
        s += &self.request_body(op.get("requestBody"), ind + 1);
        s += &format!("{}responses: {{\n", pad(ind + 1));
        for (st, r) in op["responses"].as_object().into_iter().flatten() {
            s += &desc_doc(
                self.resolve(r).get("description").and_then(Value::as_str),
                ind + 2,
            );
            s += &format!(
                "{}{}: {};\n",
                pad(ind + 2),
                status_key(st),
                self.response(r, ind + 2)
            );
        }
        s += &format!("{}}};\n", pad(ind + 1));
        s + &format!("{}}}", pad(ind))
    }

    fn op_doc(op: &Value, ind: usize) -> String {
        let mut lines = Vec::new();
        if let Some(t) = op.get("summary").and_then(Value::as_str) {
            lines.push(t.to_string());
        }
        if let Some(d) = op.get("description").and_then(Value::as_str) {
            lines.push(format!("@description {d}"));
        }
        if op.get("deprecated") == Some(&Value::Bool(true)) {
            lines.push("@deprecated".into());
        }
        doc_lines(&lines, ind)
    }

    /// the operations, each with its method and path, in the order of the document
    fn ops(&self) -> Vec<(&'a str, &'a str, &'a Value)> {
        let mut out = Vec::new();
        for (path, item) in self.doc["paths"].as_object().into_iter().flatten() {
            for m in METHODS {
                if let Some(op) = item.get(m) {
                    out.push((path.as_str(), m, op));
                }
            }
        }
        out
    }

    fn paths(&self) -> String {
        let mut s = String::from("export interface paths {\n");
        for (path, item) in self.doc["paths"].as_object().into_iter().flatten() {
            s += &format!("{}{}: {{\n", pad(1), lit_str(path));
            s += &self.params_block(&[&item["parameters"]], 2);
            for m in METHODS {
                let Some(op) = item.get(m) else {
                    s += &format!("{}{m}?: never;\n", pad(2));
                    continue;
                };
                s += &Self::op_doc(op, 2);
                match op.get("operationId").and_then(Value::as_str) {
                    Some(id) => s += &format!("{}{m}: operations[{}];\n", pad(2), lit_str(id)),
                    None => {
                        s += &format!(
                            "{}{m}: {};\n",
                            pad(2),
                            self.operation(op, &item["parameters"], 2)
                        )
                    }
                }
            }
            s += &format!("{}}};\n", pad(1));
        }
        s + "}\n"
    }

    fn components(&self) -> String {
        let c = &self.doc["components"];
        let mut s = String::from("export interface components {\n");
        let section = |name: &str, body: &dyn Fn(&str, &Value) -> String| -> String {
            match c
                .get(name)
                .and_then(Value::as_object)
                .filter(|m| !m.is_empty())
            {
                None => format!("{}{name}: never;\n", pad(1)),
                Some(m) => {
                    let mut out = format!("{}{name}: {{\n", pad(1));
                    for (k, v) in m {
                        out += &body(k, v);
                    }
                    out + &format!("{}}};\n", pad(1))
                }
            }
        };
        s += &section("schemas", &|k, v| {
            format!(
                "{}{}{}: {};\n",
                schema_doc(v, 2),
                pad(2),
                key(k),
                self.ty(v, 2).0
            )
        });
        s += &section("responses", &|k, v| {
            let d = desc_doc(v.get("description").and_then(Value::as_str), 2);
            format!("{d}{}{}: {};\n", pad(2), key(k), self.response(v, 2))
        });
        s += &section("parameters", &|k, v| {
            let d = desc_doc(v.get("description").and_then(Value::as_str), 2);
            format!("{d}{}{}: {};\n", pad(2), key(k), self.param_type(v, 2))
        });
        s += &section("requestBodies", &|k, v| {
            if let Some(r) = v.get("$ref").and_then(Value::as_str) {
                return format!("{}{}: {};\n", pad(2), key(k), ref_type(r));
            }
            let opt = if v["required"] == Value::Bool(true) {
                ""
            } else {
                "?"
            };
            let mut out = format!("{}{}: {{\n", pad(2), key(k));
            out +=
                &self
                    .content(&v["content"], 3)
                    .replacen("content:", &format!("content{opt}:"), 1);
            out + &format!("{}}};\n", pad(2))
        });
        s += &section("headers", &|k, v| {
            let d = desc_doc(v.get("description").and_then(Value::as_str), 2);
            format!("{d}{}{}: {};\n", pad(2), key(k), self.param_type(v, 2))
        });
        s += &format!("{}pathItems: never;\n", pad(1));
        s + "}\n"
    }

    fn operations(&self) -> String {
        let named: Vec<_> = self
            .ops()
            .into_iter()
            .filter(|(_, _, op)| op.get("operationId").is_some())
            .collect();
        if named.is_empty() {
            return "export type operations = Record<string, never>;\n".into();
        }
        let mut s = String::from("export interface operations {\n");
        for (path, _, op) in named {
            let id = op["operationId"].as_str().unwrap_or_default();
            s += &format!(
                "{}{}: {};\n",
                pad(1),
                lit_str(id),
                self.operation(op, &self.doc["paths"][path]["parameters"], 1)
            );
        }
        s + "}\n"
    }

    /// whether a schema (through its `$ref`s) lists its values with `enum`
    fn is_enum(&self, s: &Value) -> bool {
        let r = self.resolve(s);
        r.get("enum").is_some_and(Value::is_array)
    }

    /// the media type an alias reads: JSON when there is, else the first
    fn media(content: &Value) -> Option<&str> {
        let m = content.as_object()?;
        if m.contains_key("application/json") {
            return Some("application/json");
        }
        m.keys().next().map(String::as_str)
    }

    /// the whole file
    fn dts(&self) -> String {
        let info = &self.doc["info"];
        let mut s = format!(
            "// {} {}: TypeScript types of the OpenAPI document.\n\
             // Made by `kit-tsgen`; do not edit by hand.\n\
             // The shape is openapi-typescript 7's (paths, components, operations); named aliases come last.\n\n",
            line_comment(info["title"].as_str().unwrap_or("API")),
            line_comment(info["version"].as_str().unwrap_or("")),
        );
        s += &self.paths();
        s += "export type webhooks = Record<string, never>;\n";
        s += &self.components();
        s += "export type $defs = Record<string, never>;\n";
        s += &self.operations();
        s += "\n";
        s += &self.aliases();
        s
    }
}

/// the JSON Schema types a schema says (`type`, or what its keywords imply)
fn types_of(o: &Map<String, Value>) -> Vec<&str> {
    match o.get("type") {
        Some(Value::String(t)) => vec![t.as_str()],
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
        _ if ["properties", "additionalProperties", "patternProperties"]
            .iter()
            .any(|k| o.contains_key(*k)) =>
        {
            vec!["object"]
        }
        _ if o.contains_key("items") || o.contains_key("prefixItems") => vec!["array"],
        _ => vec![],
    }
}

/// TypeScript declarations (the text of a `.d.ts` file) for an OpenAPI 3.x document.
///
/// Pure: no I/O, deterministic for equal input (object keys come in the order `serde_json::Map`
/// iterates: sorted, or the document's own with serde_json's `preserve_order` feature).
pub fn generate(doc: &Value) -> Result<String, Error> {
    let Some(o) = doc.as_object() else {
        return Err(Error::NotAnObject);
    };
    let version = o.get("openapi").and_then(Value::as_str).unwrap_or_default();
    if !version.starts_with("3.") {
        return Err(Error::UnsupportedVersion(version.to_string()));
    }
    match bad_ref(doc) {
        None => {}
        Some(BadRef::Inner(r)) => return Err(Error::InnerRef(r.to_owned())),
        Some(BadRef::Unknown(r)) => return Err(Error::UnknownRef(r.to_owned())),
    }
    Ok(Gen::new(doc).dts())
}

/// Write `contents` to `path` unless the file already holds exactly that; the parent directory is
/// created when missing. Returns whether the file was written.
#[cfg(feature = "fs")]
pub fn write_if_changed(
    path: impl AsRef<std::path::Path>,
    contents: &str,
) -> std::io::Result<bool> {
    let path = path.as_ref();
    if std::fs::read(path).is_ok_and(|old| old == contents.as_bytes()) {
        return Ok(false);
    }
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, contents)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn ty(s: Value) -> String {
        let doc = json!({});
        Gen::new(&doc).ty(&s, 0).0
    }

    #[test]
    fn the_tricky_schemas() {
        assert_eq!(ty(json!({"type": ["string", "null"]})), "string | null");
        assert_eq!(
            ty(json!({"type": "string", "nullable": true})),
            "string | null"
        );
        assert_eq!(
            ty(json!({"type": ["string", "integer"]})),
            "string | number"
        );
        assert_eq!(
            ty(json!({"oneOf": [{"type": "null"}, {"$ref": "#/components/schemas/User"}]})),
            r#"null | components["schemas"]["User"]"#
        );
        assert_eq!(
            ty(
                json!({"allOf": [{"$ref": "#/components/schemas/A"}, {"anyOf": [{"type": "string"}, {"type": "integer"}]}]})
            ),
            r#"components["schemas"]["A"] & (string | number)"#
        );
        assert_eq!(
            ty(json!({"type": ["string", "null"], "enum": ["a", "b"]})),
            r#""a" | "b" | null"#
        );
        assert_eq!(
            ty(json!({"enum": ["a", null, 3, true]})),
            r#""a" | null | 3 | true"#
        );
        assert_eq!(ty(json!({"const": "ping"})), r#""ping""#);
        assert_eq!(
            ty(json!({"type": "array", "items": {"type": ["number", "null"]}})),
            "(number | null)[]"
        );
        assert_eq!(
            ty(json!({"type": "array", "items": {"$ref": "#/components/schemas/A~1b"}})),
            r#"components["schemas"]["A/b"][]"#
        );
        assert_eq!(ty(json!({"type": "array"})), "unknown[]");
        // A Rust tuple as schemars writes it.
        assert_eq!(
            ty(json!({"type": "array", "minItems": 2, "maxItems": 2,
                      "prefixItems": [{"type": "string"}, {"type": ["integer", "null"]}]})),
            "[string, number | null]"
        );
        let pair = json!([{"type": "string"}, {"type": ["integer", "null"]}]);
        assert_eq!(
            ty(json!({"prefixItems": pair, "items": false, "minItems": 1})),
            "[string, (number | null)?]"
        );
        assert_eq!(
            ty(json!({"prefixItems": pair, "minItems": 2, "items": {"type": ["string", "null"]}})),
            "[string, number | null, ...(string | null)[]]"
        );
        assert_eq!(
            ty(json!({"prefixItems": pair, "minItems": 1, "maxItems": 1})),
            "[string]"
        );
        assert_eq!(
            ty(
                json!({"type": "array", "items": {"type": "array", "prefixItems": pair, "minItems": 2, "maxItems": 2}})
            ),
            "[string, number | null][]"
        );
        assert_eq!(ty(json!({})), "unknown");
        assert_eq!(
            ty(json!({"description": "as the engine gives it"})),
            "unknown"
        );
        assert_eq!(
            ty(json!({"type": "object", "additionalProperties": false})),
            "Record<string, never>"
        );
        assert_eq!(
            ty(json!({"type": "object"})),
            "{\n    [key: string]: unknown;\n}"
        );
        assert_eq!(
            ty(json!({"type": "object", "additionalProperties": {"type": "integer"}})),
            "{\n    [key: string]: number;\n}"
        );
        assert_eq!(
            ty(json!({"type": ["object", "null"], "additionalProperties": {"type": "string"}})),
            "{\n    [key: string]: string;\n} | null"
        );
        // A map with integer keys flattened into a struct.
        assert_eq!(
            ty(json!({
                "type": "object", "additionalProperties": false, "required": ["a"],
                "properties": {"a": {"type": "string"}},
                "patternProperties": {"^\\d+$": {"type": "string"}}
            })),
            "{\n    a: string;\n    [key: string]: unknown;\n}"
        );
        // A map with integer keys, as schemars writes it.
        assert_eq!(
            ty(json!({
                "type": "object", "additionalProperties": false,
                "patternProperties": {"^\\d+$": {"type": "string"}}
            })),
            "{\n    [key: string]: string;\n}"
        );
    }

    #[test]
    fn what_stands_beside_a_ref_narrows_it() {
        let a = r#"components["schemas"]["A"]"#;
        // A newtype variant of an internally tagged enum, as schemars writes it.
        let variant = json!({
            "$ref": "#/components/schemas/A", "type": "object", "required": ["kind"],
            "properties": {"kind": {"type": "string", "const": "a"}}
        });
        let tagged = format!("{a} & {{\n    kind: \"a\";\n}}");
        assert_eq!(ty(variant.clone()), tagged);
        assert_eq!(
            ty(json!({"type": "array", "items": variant})),
            format!("({tagged})[]")
        );
        assert_eq!(
            ty(json!({"$ref": "#/components/schemas/A", "enum": ["x", "y"], "nullable": true})),
            format!(r#"{a} & ("x" | "y") | null"#)
        );
        // Annotations, and a type without structure, change nothing.
        assert_eq!(
            ty(json!({
                "$ref": "#/components/schemas/A", "type": "object", "description": "d",
                "default": {}, "examples": [{}], "deprecated": true
            })),
            a
        );
    }

    #[test]
    fn an_object_with_required_and_optional_fields() {
        let got = ty(json!({
            "type": "object", "additionalProperties": false, "required": ["id", "x-y"],
            "properties": {
                "id": {"type": "integer", "description": "the id */ here"},
                "x-y": {"type": "string", "format": "date-time"},
                "tags": {"type": "array", "items": {"type": "string", "enum": ["a", "b"]}, "default": []},
                "more": {"type": "object", "additionalProperties": true, "properties": {"n": {"type": "number"}}}
            }
        }));
        let want = r#"{
    /** @description the id *\/ here */
    id: number;
    more?: {
        n?: number;
        [key: string]: unknown;
    };
    /** @default [] */
    tags?: ("a" | "b")[];
    /** Format: date-time */
    "x-y": string;
}"#;
        assert_eq!(got, want);
    }

    #[test]
    fn names() {
        assert_eq!(pascal("admins.set_password"), "AdminsSetPassword");
        assert_eq!(pascal("2fa.on"), "Op2faOn");
        let doc = json!({"paths": {
            "/a": {"post": {"operationId": "certs.manual_start", "requestBody": {"content": {"application/json": {}}}}},
            "/b": {"post": {"operationId": "certs.manual.start", "requestBody": {"content": {"application/json": {}}}}},
            "/c": {"post": {"operationId": "users.add", "requestBody": {"content": {"application/json": {}}}}}
        }});
        let a = Gen::new(&doc).aliases();
        for name in [
            "Certs_ManualStartBody",
            "Certs_Manual_StartBody",
            "UsersAddBody",
        ] {
            assert!(a.contains(&format!("export type {name} = ")), "{name}: {a}");
        }
        assert_eq!(key("ok_1"), "ok_1");
        assert_eq!(key("x-y"), "\"x-y\"");
        assert_eq!(status_key("4XX"), "\"4XX\"");
    }

    #[test]
    fn reserved_names_get_no_alias() {
        let doc = json!({"openapi": "3.0.3", "components": {"schemas": {"paths": {}, "Record": {}, "Ok": {}}}});
        let out = generate(&doc).unwrap_or_default();
        assert!(out.contains("export type Ok = "));
        assert!(!out.contains("export type Record = "));
        assert!(
            out.contains("// no alias (the name is taken or not an identifier): Record, paths")
        );
    }

    #[test]
    fn error_code_alias_only_for_an_enum() {
        let with = json!({"openapi": "3.1.0", "components": {"schemas": {"ErrorCode": {"type": "string", "enum": ["x"]}}}});
        let out = generate(&with).unwrap_or_default();
        assert!(out.contains("export type ErrorCode = components[\"schemas\"][\"ErrorCode\"];"));
        assert!(out.contains("/** every `code` of the"));
        let without = json!({"openapi": "3.1.0", "components": {"schemas": {"ErrorCode": {"type": "string"}}}});
        assert!(
            !generate(&without)
                .unwrap_or_default()
                .contains("/** every `code`")
        );
        assert!(
            !generate(&json!({"openapi": "3.1.0"}))
                .unwrap_or_default()
                .contains("ErrorCode")
        );
    }

    #[test]
    fn document_text_never_becomes_code() {
        let evil = "x\nexport const pwned = 1;\u{2028}export const pwned2 = 2;\r//";
        let out = generate(&json!({
            "openapi": "3.1.0",
            "info": {"title": evil, "version": evil},
            "components": {"schemas": {
                evil: {"type": "string", "description": "*/ export const pwned3 = 3;"},
                "class": {"type": "string"}
            }}
        }))
        .expect("document");
        for line in out.split(['\n', '\r', '\u{2028}', '\u{2029}']) {
            assert!(!line.trim_start().starts_with("export const"), "{line}");
        }
        assert_eq!(
            ref_type("#/x; export const pwned4 = 4/schemas/Ref"),
            "unknown"
        );
        assert!(!out.contains("*/ export"), "{out}");
        assert!(!out.contains("export type class ="), "{out}");
    }

    #[test]
    fn bad_documents() {
        assert_eq!(generate(&json!([])), Err(Error::NotAnObject));
        assert_eq!(
            generate(&json!({})),
            Err(Error::UnsupportedVersion(String::new()))
        );
        assert_eq!(
            generate(&json!({"openapi": "2.0"})),
            Err(Error::UnsupportedVersion("2.0".into()))
        );
        assert!(generate(&json!({"openapi": "3.0.0"})).is_ok());
    }

    #[cfg(feature = "fs")]
    #[test]
    fn write_if_changed_writes_once() {
        let dir = std::env::temp_dir().join(format!("kit-tsgen-test-{}", std::process::id()));
        let file = dir.join("nested/api.d.ts");
        assert_eq!(write_if_changed(&file, "a").ok(), Some(true));
        assert_eq!(write_if_changed(&file, "a").ok(), Some(false));
        assert_eq!(write_if_changed(&file, "b").ok(), Some(true));
        assert_eq!(std::fs::read_to_string(&file).ok().as_deref(), Some("b"));
        std::fs::remove_dir_all(&dir).unwrap_or_default();
    }
}
