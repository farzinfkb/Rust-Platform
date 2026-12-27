//! Content rules: validation and normalization of what an entry holds.

use crate::model::{Content, FaqItem, Kind};
use crate::problems::Problems;
use crate::url::valid_url;

pub(crate) const MAX_TITLE: usize = 200;
pub(crate) const MAX_EXCERPT: usize = 500;
pub(crate) const MAX_BODY: usize = 200_000;
pub(crate) const MAX_META_TITLE: usize = 120;
pub(crate) const MAX_META_DESC: usize = 320;
pub(crate) const MAX_COVER_ALT: usize = 200;
pub(crate) const MAX_SLUG: usize = 120;
pub(crate) const MAX_FAQ_ITEMS: usize = 100;
pub(crate) const MAX_QUESTION: usize = 300;
pub(crate) const MAX_ANSWER: usize = 5000;

// ------------------------------------------------------------------ validation

/// The rules only content has, on top of the shared ones.
pub(crate) trait CmsRules {
    /// An optional text, trimmed; blank counts as absent.
    fn opt_text(&mut self, field: &'static str, s: Option<&str>, max: usize) -> Option<String>;
    /// A required link.
    fn url(&mut self, field: &'static str, s: &str) -> String;
    fn slug(&mut self, field: &'static str, s: &str) -> String;
}

impl CmsRules for Problems {
    fn opt_text(&mut self, field: &'static str, s: Option<&str>, max: usize) -> Option<String> {
        let t = s.map(str::trim).filter(|t| !t.is_empty())?;
        self.raw(field, t, max);
        Some(t.to_owned())
    }

    fn url(&mut self, field: &'static str, s: &str) -> String {
        let t = s.trim();
        if t.is_empty() {
            self.add(field, "field_required");
        } else if !valid_url(t) {
            self.add(field, "field_invalid");
        }
        t.to_owned()
    }

    fn slug(&mut self, field: &'static str, s: &str) -> String {
        let t = s.trim();
        if t.is_empty() {
            self.add(field, "field_required");
        } else if !valid_slug(t) {
            self.add(field, "field_invalid");
        }
        t.to_owned()
    }
}

fn persian_letter(c: char) -> bool {
    matches!(c as u32,
        0x0621..=0x063A | 0x0641..=0x064A | 0x0671..=0x06D3 | 0x0660..=0x0669 | 0x06F0..=0x06F9)
}

/// Lowercase Latin, digits, hyphen and Persian/Arabic letters and digits; no leading, trailing
/// or doubled hyphen; 1..=120 characters.
pub(crate) fn valid_slug(s: &str) -> bool {
    let n = s.chars().count();
    (1..=MAX_SLUG).contains(&n)
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || persian_letter(c))
        && !s.starts_with('-')
        && !s.ends_with('-')
        && !s.contains("--")
}

/// Validates and normalizes content for an entry of `kind` (author existence is checked
/// separately, it needs the database).
pub(crate) fn validate_content(kind: Kind, c: &Content) -> Result<Content, Problems> {
    let (content, p) = check_content(kind, c);
    p.done()?;
    Ok(content)
}

/// The rules of [`validate_content`] with the problems handed back beside the content
/// (the proposal handlers turn them into field codes). The content is only meaningful when
/// the problems are empty.
pub(crate) fn check_content(kind: Kind, c: &Content) -> (Content, Problems) {
    let mut p = Problems::default();
    let slug = p.slug("slug", &c.slug);
    let title = p.text("title", &c.title, MAX_TITLE);
    let excerpt = c.excerpt.trim().to_owned();
    p.raw("excerpt", &excerpt, MAX_EXCERPT);
    p.raw("body", &c.body, MAX_BODY);
    let meta_title = p.opt_text("meta_title", c.meta_title.as_deref(), MAX_META_TITLE);
    let meta_description = p.opt_text(
        "meta_description",
        c.meta_description.as_deref(),
        MAX_META_DESC,
    );
    let canonical_url = p.opt_url("canonical_url", c.canonical_url.as_deref());
    let og_image_url = p.opt_url("og_image_url", c.og_image_url.as_deref());
    let cover_image_url = p.opt_url("cover_image_url", c.cover_image_url.as_deref());
    let cover_image_alt = p.opt_text(
        "cover_image_alt",
        c.cover_image_alt.as_deref(),
        MAX_COVER_ALT,
    );

    let mut faq_items = Vec::with_capacity(c.faq_items.len());
    if kind != Kind::FaqGroup && !c.faq_items.is_empty() {
        p.add("faq_items", "field_invalid");
    } else if c.faq_items.len() > MAX_FAQ_ITEMS {
        p.add("faq_items", "field_too_long");
    } else {
        for (i, it) in c.faq_items.iter().enumerate() {
            let q = it.question.trim();
            let a = it.answer.trim();
            let (qn, an) = (q.chars().count(), a.chars().count());
            let (qk, ak) = (
                format!("faq_items.{i}.question"),
                format!("faq_items.{i}.answer"),
            );
            if qn == 0 {
                p.add(qk.as_str(), "field_required");
            } else if qn > MAX_QUESTION {
                p.add(qk.as_str(), "field_too_long");
            }
            if an == 0 {
                p.add(ak.as_str(), "field_required");
            } else if an > MAX_ANSWER {
                p.add(ak.as_str(), "field_too_long");
            }
            faq_items.push(FaqItem {
                question: q.to_owned(),
                answer: a.to_owned(),
            });
        }
    }
    let content = Content {
        slug,
        title,
        excerpt,
        body: c.body.clone(),
        faq_items,
        meta_title,
        meta_description,
        canonical_url,
        noindex: c.noindex,
        og_image_url,
        cover_image_url,
        cover_image_alt,
        author_id: c.author_id,
    };
    (content, p)
}

/// What a live entry must have: a body (article, page) or at least one question (faq_group).
pub(crate) fn check_complete(kind: Kind, c: &Content) -> Result<(), Problems> {
    let mut p = Problems::default();
    match kind {
        Kind::FaqGroup if c.faq_items.is_empty() => p.add("faq_items", "field_required"),
        Kind::Article | Kind::Page if c.body.trim().is_empty() => p.add("body", "field_required"),
        _ => {}
    }
    p.done()
}
