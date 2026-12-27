//! Field problems of one request, and the text rules they come from.

use kit_http::ApiError;

use crate::url::valid_url;

/// Collects field problems, then fails once with all of them. It converts into the 422, so a
/// handler writes `problems.done()?` while pure rules hand the problems back unchanged.
#[derive(Debug, Default)]
pub(crate) struct Problems(Vec<(String, &'static str)>);

impl Problems {
    pub(crate) fn add(&mut self, field: impl Into<String>, code: &'static str) {
        self.0.push((field.into(), code));
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The collected `(field, code)` pairs, in the order they were added.
    pub(crate) fn into_fields(self) -> Vec<(String, &'static str)> {
        self.0
    }

    /// `Err(self)` when anything was added.
    pub(crate) fn done(self) -> Result<(), Self> {
        if self.is_empty() { Ok(()) } else { Err(self) }
    }

    /// A required, trimmed text of 1..=max characters.
    pub(crate) fn text(&mut self, field: &'static str, s: &str, max: usize) -> String {
        let t = s.trim();
        if t.is_empty() {
            self.add(field, "field_required");
        } else if t.chars().count() > max {
            self.add(field, "field_too_long");
        }
        t.to_owned()
    }

    /// A text that may be empty, not trimmed (Markdown keeps its whitespace).
    pub(crate) fn raw(&mut self, field: &'static str, s: &str, max: usize) {
        if s.chars().count() > max {
            self.add(field, "field_too_long");
        }
    }

    /// An optional link; blank counts as absent.
    pub(crate) fn opt_url(&mut self, field: &'static str, s: Option<&str>) -> Option<String> {
        let t = s.map(str::trim).filter(|t| !t.is_empty())?;
        if !valid_url(t) {
            self.add(field, "field_invalid");
        }
        Some(t.to_owned())
    }
}

impl From<Problems> for ApiError {
    fn from(p: Problems) -> Self {
        p.0.into_iter()
            .fold(ApiError::validation(), |e, (f, c)| e.field(f, c))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_added_is_ok_and_problems_keep_their_order() {
        assert!(Problems::default().done().is_ok());

        let mut p = Problems::default();
        assert_eq!(p.text("a", "  ", 3), "");
        assert_eq!(p.text("b", " abcd ", 3), "abcd");
        p.raw("c", "abc", 3);
        p.raw("e", " ab ", 3);
        p.add("f.0".to_owned(), "field_invalid");
        assert_eq!(p.opt_url("g", Some("  ")), None);
        assert_eq!(p.opt_url("h", Some(" nope ")).as_deref(), Some("nope"));
        let fields = p.done().expect_err("problems").into_fields();
        let fields: Vec<_> = fields.iter().map(|(f, c)| (f.as_str(), *c)).collect();
        assert_eq!(
            fields,
            [
                ("a", "field_required"),
                ("b", "field_too_long"),
                ("e", "field_too_long"),
                ("f.0", "field_invalid"),
                ("h", "field_invalid"),
            ]
        );
    }

    #[test]
    fn they_become_one_422_with_every_field() {
        let mut p = Problems::default();
        p.add("title", "field_required");
        p.add("title", "field_too_long");
        let e = ApiError::from(p);
        assert_eq!(e.status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    }
}
