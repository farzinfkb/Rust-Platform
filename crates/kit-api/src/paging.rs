//! Page lists per the contract: `?page=&page_size=` → `{results, count}`; page size at most 100;
//! a page past the last one is 404 (except page 1 of an empty list).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const MAX_PAGE_SIZE: u32 = 100;
pub const DEFAULT_PAGE_SIZE: u32 = 20;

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
    pub fn page(&self) -> u32 {
        self.page.unwrap_or(1).max(1)
    }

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
    pub results: Vec<T>,
    pub count: i64,
}

impl<T> Page<T> {
    pub fn new(results: Vec<T>, count: i64) -> Self {
        Page { results, count }
    }
}
