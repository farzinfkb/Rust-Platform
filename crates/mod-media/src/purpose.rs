//! What each upload purpose allows: storage class, MIME types, size and who may use it.
//!
//! The purposes are the app's: it keeps its own enum (whose `JsonSchema` is the purpose component
//! of its API) and implements [`MediaPurpose`] for it.

use std::fmt::Debug;
use std::hash::Hash;

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// One mebibyte, for [`Rules::max_size`].
pub const MIB: u64 = 1024 * 1024;

/// Rendition widths of a public site image, unless the purpose says otherwise.
pub const DEFAULT_WIDTHS: &[u32] = &[480, 960, 1600];

/// What a file is for: the app's purpose enum. Decides bucket, allowed types, size limit,
/// permissions, renditions and erasure.
///
/// Keep a purpose for as long as files of it are stored: reading a file of an unknown one answers 500,
/// and the staff list leaves it out.
pub trait MediaPurpose:
    Copy + Eq + Hash + Debug + Send + Sync + Serialize + DeserializeOwned + JsonSchema + 'static
{
    /// Every purpose, in the order the app documents them.
    fn all() -> &'static [Self];
    /// The stored key (`snake_case`, also the first segment of the object key).
    fn as_str(self) -> &'static str;
    /// The purpose whose [`MediaPurpose::as_str`] is `s`; `None` when [`MediaPurpose::all`] has
    /// none.
    fn parse(s: &str) -> Option<Self> {
        Self::all().iter().copied().find(|p| p.as_str() == s)
    }
    /// Visibility, accepted types, size limit and permissions of this purpose.
    fn rules(self) -> Rules;
    /// Public site assets: their metadata and renditions are readable without signing in
    /// (`GET /api/v1/public/media/{id}`) and they get AVIF/WebP renditions.
    fn is_site_asset(self) -> bool;
    /// Rendition widths of a site asset. Part of the variants job's dedupe key.
    fn widths(self) -> &'static [u32] {
        DEFAULT_WIDTHS
    }
    /// Files personal to the uploader with no other reader: retired with the account.
    fn personal(self) -> bool;
    /// Description of `createMediaUpload` (which purpose needs which permission).
    fn upload_doc() -> &'static str {
        "Ask for a presigned upload (PUT) for a purpose; each purpose has its own types, size limit and upload permission"
    }
    /// Description of `getPublicMedia`.
    fn public_doc() -> &'static str {
        "A public site image with its permanent URL, pixel size and AVIF/WebP renditions, no sign-in; 404 for anything else; ETag, Cache-Control"
    }
}

/// Checks an app's purposes: keys round-trip, every purpose allows some type and size, public
/// purposes have no staff view permission, nothing script-capable is allowed (SVG, HTML, JS), and
/// renditions only exist for public purposes. Call it from the app's tests.
pub fn check_purposes<P: MediaPurpose>() -> Result<(), String> {
    for p in P::all() {
        if P::parse(p.as_str()) != Some(*p) {
            return Err(format!("{p:?}: key does not round-trip"));
        }
        let r = p.rules();
        if r.types.is_empty() || r.max_size == 0 {
            return Err(format!("{p:?}: no types or no size"));
        }
        if r.visibility == Visibility::Public && r.view_perm.is_some() {
            return Err(format!("{p:?}: public with a view permission"));
        }
        if p.is_site_asset() && (r.visibility != Visibility::Public || p.widths().is_empty()) {
            return Err(format!("{p:?}: site asset must be public with widths"));
        }
        if p.personal() && r.visibility == Visibility::Public && p.is_site_asset() {
            return Err(format!("{p:?}: a personal file cannot be a site asset"));
        }
        for (mime, ext) in r.types {
            if ["svg", "html", "xml", "javascript"]
                .iter()
                .any(|s| mime.contains(s))
                && !mime.contains("openxmlformats")
                || matches!(
                    *ext,
                    "svg" | "html" | "htm" | "xhtml" | "xml" | "js" | "mjs"
                )
            {
                return Err(format!("{p:?}: script-capable type {mime}"));
            }
        }
    }
    Ok(())
}

/// Who can read a stored file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    /// Served from the public bucket at a permanent URL.
    Public,
    /// Served through short-lived presigned URLs, only to people allowed to see it.
    Private,
}

impl Visibility {
    /// The stored and serialized form: `public` or `private`.
    pub fn as_str(self) -> &'static str {
        match self {
            Visibility::Public => "public",
            Visibility::Private => "private",
        }
    }

    /// Inverse of [`Visibility::as_str`]; `None` for any other text.
    pub fn parse(s: &str) -> Option<Visibility> {
        match s {
            "public" => Some(Visibility::Public),
            "private" => Some(Visibility::Private),
            _ => None,
        }
    }
}

/// The rules of one purpose.
pub struct Rules {
    /// Decides the bucket and how the file is read.
    pub visibility: Visibility,
    /// Allowed (MIME type, file extension) pairs; the extension of the object key comes from here.
    pub types: &'static [(&'static str, &'static str)],
    /// Largest accepted file in bytes, inclusive.
    pub max_size: u64,
    /// Permission needed to upload; `None`: any signed-in user.
    pub upload_perm: Option<&'static str>,
    /// Permission that lets staff read a private object of this purpose (besides the uploader).
    pub view_perm: Option<&'static str>,
}

/// Raster images, including AVIF and GIF; (MIME type, extension) pairs for [`Rules::types`].
pub const IMAGES: &[(&str, &str)] = &[
    ("image/jpeg", "jpg"),
    ("image/png", "png"),
    ("image/webp", "webp"),
    ("image/avif", "avif"),
    ("image/gif", "gif"),
];
/// JPEG, PNG and WebP, for profile pictures.
pub const AVATARS: &[(&str, &str)] = &[
    ("image/jpeg", "jpg"),
    ("image/png", "png"),
    ("image/webp", "webp"),
];
/// Raster only (never SVG: it can carry script); `.ico` for favicons under both MIME names.
pub const BRAND_IMAGES: &[(&str, &str)] = &[
    ("image/jpeg", "jpg"),
    ("image/png", "png"),
    ("image/webp", "webp"),
    ("image/x-icon", "ico"),
    ("image/vnd.microsoft.icon", "ico"),
];
/// Common images, PDF and plain text, for files attached to a message or an order.
pub const ATTACHMENTS: &[(&str, &str)] = &[
    ("image/jpeg", "jpg"),
    ("image/png", "png"),
    ("image/webp", "webp"),
    ("image/gif", "gif"),
    ("application/pdf", "pdf"),
    ("text/plain", "txt"),
];
/// Scans and photos of identity documents; no GIF and no plain text.
pub const DOCUMENTS: &[(&str, &str)] = &[
    ("image/jpeg", "jpg"),
    ("image/png", "png"),
    ("image/webp", "webp"),
    ("application/pdf", "pdf"),
];
/// MP4 and WebM video.
pub const VIDEOS: &[(&str, &str)] = &[("video/mp4", "mp4"), ("video/webm", "webm")];

impl Rules {
    /// The extension for an allowed MIME type (already normalized by [`normalize_mime`]).
    pub fn extension(&self, mime: &str) -> Option<&'static str> {
        self.types.iter().find(|(m, _)| *m == mime).map(|(_, e)| *e)
    }
}

/// Lower-case MIME type without parameters (`Image/PNG; x=y` -> `image/png`).
pub fn normalize_mime(s: &str) -> String {
    s.split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_normalization() {
        assert_eq!(normalize_mime(" Image/PNG; charset=x "), "image/png");
        assert_eq!(normalize_mime(""), "");
    }

    #[test]
    fn the_type_tables_carry_nothing_script_capable() {
        for t in [
            IMAGES,
            AVATARS,
            BRAND_IMAGES,
            ATTACHMENTS,
            DOCUMENTS,
            VIDEOS,
        ] {
            for (mime, ext) in t {
                assert!(!mime.contains("svg") && !mime.contains("html"), "{mime}");
                assert!(!matches!(*ext, "svg" | "html" | "js"), "{ext}");
            }
        }
    }
}
