//! What an operation declares: parameters, request body and responses.

use crate::*;

impl<'a> Gen<'a> {
    /// the type of a parameter: its `$ref` when it is one, else its schema's
    pub(crate) fn param_type(&self, p: &Value, ind: usize) -> String {
        match p.get("$ref").and_then(Value::as_str) {
            Some(r) => ref_type(r),
            None => self.ty(p.get("schema").unwrap_or(&Value::Null), ind).0,
        }
    }

    /// The parameters of `lists` as (name, place, parameter); one of a later list replaces its namesake
    /// in the same place, as an operation overrides its path.
    pub(crate) fn params(&self, lists: &[&'a Value]) -> Vec<(String, String, &'a Value)> {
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
        by_key
    }

    /// `parameters: { query?; header?; path?; cookie? }` of these parameters (a path's, then its operation's)
    pub(crate) fn params_block(&self, lists: &[&'a Value], ind: usize) -> String {
        let by_key = self.params(lists);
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

    pub(crate) fn content(&self, c: &Value, ind: usize) -> String {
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
    pub(crate) fn response(&self, r: &Value, ind: usize) -> String {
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

    pub(crate) fn request_body(&self, b: Option<&Value>, ind: usize) -> String {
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
    pub(crate) fn operation(&self, op: &'a Value, path_params: &'a Value, ind: usize) -> String {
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

    pub(crate) fn op_doc(op: &Value, ind: usize) -> String {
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
}
