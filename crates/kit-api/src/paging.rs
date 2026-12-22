//! Page lists per the contract: `?page=&page_size=` → `{results, count}`; page size at most 100;
//! a page past the last one is 404 (except page 1 of an empty list).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Largest page size; a larger `page_size` is reduced to this.
pub const MAX_PAGE_SIZE: u32 = 100;
/// Page size when `page_size` is not sent.
pub const DEFAULT_PAGE_SIZE: u32 = 20;

/// Which page of a list to return.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
pub struct PageQuery {
    /// 1-based page number.
    #[serde(default, deserialize_with = "number_or_string")]
    pub page: Option<u32>,
    /// Items per page, 1..=100 (default 20).
    #[serde(default, deserialize_with = "number_or_string")]
    pub page_size: Option<u32>,
}

/// Query strings arrive as strings; inside `#[serde(flatten)]` serde no longer coerces them, so
/// accept both forms (modules flatten `PageQuery` into their own filter structs).
fn number_or_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        N(u32),
        S(String),
    }
    match Option::<Raw>::deserialize(d)? {
        None => Ok(None),
        Some(Raw::N(n)) => Ok(Some(n)),
        Some(Raw::S(s)) if s.is_empty() => Ok(None),
        Some(Raw::S(s)) => s.parse().map(Some).map_err(serde::de::Error::custom),
    }
}

impl PageQuery {
    /// Requested page number, 1-based; a missing value or 0 means 1.
    pub fn page(&self) -> u32 {
        self.page.unwrap_or(1).max(1)
    }

    /// Items per page: [`DEFAULT_PAGE_SIZE`] when not sent, clamped to `1..=`[`MAX_PAGE_SIZE`].
    pub fn size(&self) -> u32 {
        self.page_size
            .unwrap_or(DEFAULT_PAGE_SIZE)
            .clamp(1, MAX_PAGE_SIZE)
    }

    /// SQL `LIMIT`.
    pub fn limit(&self) -> i64 {
        i64::from(self.size())
    }

    /// SQL `OFFSET`.
    pub fn offset(&self) -> i64 {
        i64::from(self.page() - 1) * i64::from(self.size())
    }

    /// True when this page lies past the end of a list of `count` items (answer 404 `not_found`).
    pub fn is_past_end(&self, count: i64) -> bool {
        self.page() > 1 && self.offset() >= count
    }
}

/// Named after its item type in OpenAPI (`PageAdminOrder`), so adding a module never renumbers
/// the page types other modules and the apps refer to.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[schemars(rename = "Page{T}")]
pub struct Page<T> {
    /// The items of this page.
    pub results: Vec<T>,
    /// Total number of items across all pages.
    pub count: i64,
}

impl<T> Page<T> {
    /// Wraps one page of items; `count` is the size of the whole list, not of `results`.
    pub fn new(results: Vec<T>, count: i64) -> Self {
        Page { results, count }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::Query, http::Uri};

    /// How modules use it: next to their own filters.
    #[derive(Debug, Deserialize)]
    struct Filter {
        q: Option<String>,
        #[serde(flatten)]
        page: PageQuery,
    }

    fn page(page: Option<u32>, page_size: Option<u32>) -> PageQuery {
        PageQuery { page, page_size }
    }

    fn read(query: &str) -> Result<Filter, String> {
        let uri: Uri = format!("/?{query}").parse().expect("uri");
        Query::try_from_uri(&uri)
            .map(|Query(f)| f)
            .map_err(|e| e.to_string())
    }

    #[test]
    fn sizes_and_pages_are_clamped() {
        for (sent, size) in [
            (None, DEFAULT_PAGE_SIZE),
            (Some(0), 1),
            (Some(1), 1),
            (Some(MAX_PAGE_SIZE), MAX_PAGE_SIZE),
            (Some(MAX_PAGE_SIZE + 1), MAX_PAGE_SIZE),
            (Some(u32::MAX), MAX_PAGE_SIZE),
        ] {
            assert_eq!(page(None, sent).size(), size, "{sent:?}");
            assert_eq!(page(None, sent).limit(), i64::from(size), "{sent:?}");
        }
        assert_eq!((page(None, None).page(), page(None, None).offset()), (1, 0));
        assert_eq!(
            (page(Some(0), None).page(), page(Some(0), None).offset()),
            (1, 0)
        );
        assert_eq!(page(Some(3), Some(50)).offset(), 100);
        // The largest page does not overflow.
        assert_eq!(page(Some(u32::MAX), Some(100)).offset(), 429_496_729_400);
    }

    #[test]
    fn query_strings_are_read_under_flatten() {
        let f = read("q=x&page=2&page_size=5").expect("numbers");
        assert_eq!(
            (f.q.as_deref(), f.page.page(), f.page.size()),
            (Some("x"), 2, 5)
        );
        let f = read("page=&page_size=").expect("empty means not sent");
        assert_eq!((f.page.page, f.page.page_size), (None, None));
        let f = read("").expect("nothing sent");
        assert_eq!((f.page.page, f.page.page_size), (None, None));
        for bad in ["page=x", "page=-1", "page=1.5", "page_size=99999999999"] {
            assert!(read(bad).is_err(), "{bad}");
        }
        let json: PageQuery = serde_json::from_str(r#"{"page": 4}"#).expect("a number");
        assert_eq!(json.page(), 4);
    }

    #[test]
    fn only_pages_after_the_last_are_past_the_end() {
        let past = |n, count| page(Some(n), Some(10)).is_past_end(count);
        assert!(!past(1, 0), "page 1 of an empty list exists");
        assert!(past(2, 0) && past(2, 10) && past(3, 11));
        assert!(!past(1, 10) && !past(2, 11) && !past(2, 20));
    }
}
