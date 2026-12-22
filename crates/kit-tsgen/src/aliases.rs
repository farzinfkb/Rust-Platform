//! The named aliases that follow the declarations.

use crate::*;

impl Gen<'_> {
    /// the named aliases: not openapi-typescript's (its `--root-types` names them otherwise), only
    /// for reading
    pub(crate) fn aliases(&self) -> String {
        let mut taken: HashSet<String> = TAKEN.iter().map(|s| s.to_string()).collect();
        let mut s = String::from(
            "// Named aliases (not part of openapi-typescript's output): each schema by its name, and each\n\
             // operation's path parameters, query, JSON body and success body by its operationId in PascalCase.\n",
        );
        let mut skipped = Vec::new();
        for name in self.doc["components"]["schemas"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, _)| k)
        {
            if is_ident(name) && taken.insert(name.clone()) {
                if name == "ErrorCode"
                    && self.is_enum(&self.doc["components"]["schemas"][name.as_str()])
                {
                    s += &doc_lines(
                        &[
                            "every `code` of the `{\"error\":{...}}` envelope the document names"
                                .into(),
                        ],
                        0,
                    );
                }
                s += &format!(
                    "export type {name} = components[\"schemas\"][{}];\n",
                    lit_str(name)
                );
            } else {
                skipped.push(name.clone());
            }
        }
        // two ids that read the same in PascalCase (`a.b_c` and `a.b.c`) keep their dots as `_`
        // (`A_BC`, `A_B_C`)
        let mut same: HashMap<String, usize> = std::collections::HashMap::new();
        for (_, _, op) in self.ops() {
            if let Some(id) = op.get("operationId").and_then(Value::as_str) {
                *same.entry(pascal(id)).or_default() += 1;
            }
        }
        for (path, method, op) in self.ops() {
            let Some(id) = op.get("operationId").and_then(Value::as_str) else {
                continue;
            };
            let mut base = pascal(id);
            if same.get(&base).copied().unwrap_or(0) > 1 {
                base = id.split('.').map(pascal).collect::<Vec<_>>().join("_");
            }
            let o = format!("operations[{}]", lit_str(id));
            let mut lines = Vec::new();
            let r = self.resolve(op);
            let params: Vec<&Value> = self.doc["paths"][path]["parameters"]
                .as_array()
                .into_iter()
                .flatten()
                .chain(r["parameters"].as_array().into_iter().flatten())
                .map(|p| self.resolve(p))
                .collect();
            for (g, suffix) in [("path", "Path"), ("query", "Query")] {
                let mine: Vec<&&Value> = params.iter().filter(|p| p["in"] == g).collect();
                if mine.is_empty() {
                    continue;
                }
                let t = if mine.iter().any(|p| p["required"] == Value::Bool(true)) {
                    format!("{o}[\"parameters\"][\"{g}\"]")
                } else {
                    format!("NonNullable<{o}[\"parameters\"][\"{g}\"]>")
                };
                lines.push((format!("{base}{suffix}"), t));
            }
            if let Some(b) = op.get("requestBody")
                && let Some(ct) = Self::media(&self.resolve(b)["content"])
            {
                lines.push((
                    format!("{base}Body"),
                    format!(
                        "NonNullable<NonNullable<{o}[\"requestBody\"]>[\"content\"]>[{}]",
                        lit_str(ct)
                    ),
                ));
            }
            let ok = op["responses"]
                .as_object()
                .into_iter()
                .flatten()
                .find(|(st, r)| {
                    st.starts_with('2')
                        && self
                            .resolve(r)
                            .get("content")
                            .is_some_and(|c| Self::media(c).is_some())
                });
            if let Some((st, resp)) = ok
                && let Some(ct) = Self::media(&self.resolve(resp)["content"])
            {
                let idx = if st.bytes().all(|b| b.is_ascii_digit()) {
                    st.clone()
                } else {
                    lit_str(st)
                };
                lines.push((
                    format!("{base}Response"),
                    format!("{o}[\"responses\"][{idx}][\"content\"][{}]", lit_str(ct)),
                ));
            }
            if lines.is_empty() {
                continue;
            }
            let summary = op
                .get("summary")
                .and_then(Value::as_str)
                .map(|t| format!(": {t}"))
                .unwrap_or_default();
            s += &doc_lines(&[format!("{} {path}{summary}", method.to_uppercase())], 0);
            for (name, t) in lines {
                if is_ident(&name) && taken.insert(name.clone()) {
                    s += &format!("export type {name} = {t};\n");
                } else {
                    skipped.push(name);
                }
            }
        }
        if !skipped.is_empty() {
            s += &format!(
                "// no alias (the name is taken or not an identifier): {}\n",
                line_comment(&skipped.join(", "))
            );
        }
        s
    }
}
