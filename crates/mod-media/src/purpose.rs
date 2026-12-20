//! What each upload purpose allows: storage class, MIME types, size and who may use it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

const MIB: u64 = 1024 * 1024;

/// What a file is for. Decides bucket, allowed types, size limit and permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    /// Image inside CMS content (public).
    CmsImage,
    /// Product or category image (public).
    CatalogImage,
    /// Product video shown on the product page (public, mp4 or webm, never transcoded).
    CatalogVideo,
    /// File attached to a support ticket (private).
    TicketAttachment,
    /// File attached to a staff chat message (private; only the channel's members read it,
    /// decisions §106.4).
    ChatAttachment,
    /// Training lesson video (private).
    TrainingVideo,
    /// Site brand image: logo or favicon (public).
    BrandImage,
    /// Profile picture (public).
    Avatar,
    /// Identity document a customer attaches to a KYC submission (private; only the uploader and
    /// staff with `kyc.review` read it, decisions §64).
    KycDocument,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    /// Served from the public bucket at a permanent URL.
    Public,
    /// Served through short-lived presigned URLs, only to people allowed to see it.
    Private,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Visibility::Public => "public",
            Visibility::Private => "private",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Visibility> {
        match s {
            "public" => Some(Visibility::Public),
            "private" => Some(Visibility::Private),
            _ => None,
        }
    }
}

/// The rules of one purpose.
pub struct Rules {
    pub visibility: Visibility,
    /// Allowed (MIME type, file extension) pairs; the extension of the object key comes from here.
    pub types: &'static [(&'static str, &'static str)],
    pub max_size: u64,
    /// Permission needed to upload; `None`: any signed-in user.
    pub upload_perm: Option<&'static str>,
    /// Permission that lets staff read a private object of this purpose (besides the uploader).
    pub view_perm: Option<&'static str>,
}

const IMAGES: &[(&str, &str)] = &[
    ("image/jpeg", "jpg"),
    ("image/png", "png"),
    ("image/webp", "webp"),
    ("image/avif", "avif"),
    ("image/gif", "gif"),
];
const AVATARS: &[(&str, &str)] = &[
    ("image/jpeg", "jpg"),
    ("image/png", "png"),
    ("image/webp", "webp"),
];
/// Raster only (never SVG: it can carry script); `.ico` for favicons under both MIME names.
const BRAND_IMAGES: &[(&str, &str)] = &[
    ("image/jpeg", "jpg"),
    ("image/png", "png"),
    ("image/webp", "webp"),
    ("image/x-icon", "ico"),
    ("image/vnd.microsoft.icon", "ico"),
];
const ATTACHMENTS: &[(&str, &str)] = &[
    ("image/jpeg", "jpg"),
    ("image/png", "png"),
    ("image/webp", "webp"),
    ("image/gif", "gif"),
    ("application/pdf", "pdf"),
    ("text/plain", "txt"),
];
/// Scans and photos of identity documents; no GIF and no plain text.
const DOCUMENTS: &[(&str, &str)] = &[
    ("image/jpeg", "jpg"),
    ("image/png", "png"),
    ("image/webp", "webp"),
    ("application/pdf", "pdf"),
];
const VIDEOS: &[(&str, &str)] = &[("video/mp4", "mp4"), ("video/webm", "webm")];

impl Purpose {
    pub const ALL: &'static [Purpose] = &[
        Purpose::CmsImage,
        Purpose::CatalogImage,
        Purpose::CatalogVideo,
        Purpose::TicketAttachment,
        Purpose::ChatAttachment,
        Purpose::TrainingVideo,
        Purpose::BrandImage,
        Purpose::Avatar,
        Purpose::KycDocument,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Purpose::CmsImage => "cms_image",
            Purpose::CatalogImage => "catalog_image",
            Purpose::CatalogVideo => "catalog_video",
            Purpose::TicketAttachment => "ticket_attachment",
            Purpose::ChatAttachment => "chat_attachment",
            Purpose::TrainingVideo => "training_video",
            Purpose::BrandImage => "brand_image",
            Purpose::Avatar => "avatar",
            Purpose::KycDocument => "kyc_document",
        }
    }

    pub fn parse(s: &str) -> Option<Purpose> {
        Self::ALL.iter().copied().find(|p| p.as_str() == s)
    }

    /// Public site assets: their metadata and renditions are readable without signing in
    /// (`GET /api/v1/public/media/{id}`). Avatars are public files too but not site content.
    pub fn is_site_asset(self) -> bool {
        matches!(
            self,
            Purpose::CmsImage | Purpose::CatalogImage | Purpose::BrandImage
        )
    }

    pub fn rules(self) -> Rules {
        match self {
            Purpose::CmsImage => Rules {
                visibility: Visibility::Public,
                types: IMAGES,
                max_size: 10 * MIB,
                upload_perm: Some("cms.edit"),
                view_perm: None,
            },
            Purpose::CatalogImage => Rules {
                visibility: Visibility::Public,
                types: IMAGES,
                max_size: 10 * MIB,
                upload_perm: Some("catalog.edit"),
                view_perm: None,
            },
            Purpose::CatalogVideo => Rules {
                visibility: Visibility::Public,
                types: VIDEOS,
                max_size: 100 * MIB,
                upload_perm: Some("catalog.edit"),
                view_perm: None,
            },
            Purpose::TicketAttachment => Rules {
                visibility: Visibility::Private,
                types: ATTACHMENTS,
                max_size: 10 * MIB,
                upload_perm: None,
                view_perm: Some("tickets.view"),
            },
            // No staff override: the access port (channel membership) is the only reader besides
            // the uploader.
            Purpose::ChatAttachment => Rules {
                visibility: Visibility::Private,
                types: ATTACHMENTS,
                max_size: 10 * MIB,
                upload_perm: Some("admin.access"),
                view_perm: None,
            },
            Purpose::TrainingVideo => Rules {
                visibility: Visibility::Private,
                types: VIDEOS,
                max_size: 2048 * MIB,
                upload_perm: Some("training.manage"),
                view_perm: Some("training.view"),
            },
            Purpose::BrandImage => Rules {
                visibility: Visibility::Public,
                types: BRAND_IMAGES,
                max_size: MIB,
                upload_perm: Some("settings.manage"),
                view_perm: None,
            },
            Purpose::Avatar => Rules {
                visibility: Visibility::Public,
                types: AVATARS,
                max_size: 2 * MIB,
                upload_perm: None,
                view_perm: None,
            },
            // Any signed-in customer uploads; reading is the uploader's and the KYC reviewers'
            // (`kyc.review`, read from the session per request). Never a public URL.
            Purpose::KycDocument => Rules {
                visibility: Visibility::Private,
                types: DOCUMENTS,
                max_size: 10 * MIB,
                upload_perm: None,
                view_perm: Some("kyc.review"),
            },
        }
    }
}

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
    fn purposes_round_trip_and_have_sane_rules() {
        for p in Purpose::ALL {
            assert_eq!(Purpose::parse(p.as_str()), Some(*p));
            let r = p.rules();
            assert!(!r.types.is_empty() && r.max_size > 0);
            // Public purposes never have a staff view permission; private ones do, except chat
            // files, which only the uploader and the channel's members read (§106.4).
            if r.visibility == Visibility::Public {
                assert!(
                    r.view_perm.is_none(),
                    "{p:?}: public with a view permission"
                );
            } else {
                assert_eq!(
                    r.view_perm.is_none(),
                    *p == Purpose::ChatAttachment,
                    "{p:?}: private purposes have a staff view permission"
                );
            }
        }
        assert_eq!(Purpose::parse("nope"), None);
    }

    #[test]
    fn script_capable_types_are_never_allowed() {
        for p in Purpose::ALL {
            for (mime, ext) in p.rules().types {
                assert!(!mime.contains("svg") && !mime.contains("html"), "{mime}");
                assert!(!matches!(*ext, "svg" | "html" | "js"), "{ext}");
            }
        }
    }

    #[test]
    fn mime_normalization() {
        assert_eq!(normalize_mime(" Image/PNG; charset=x "), "image/png");
        assert_eq!(normalize_mime(""), "");
    }
}
