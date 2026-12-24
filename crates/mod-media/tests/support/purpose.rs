//! The test app's purposes: the nine of the app this module came from, with the same rules, so
//! the tests cover a real catalog.

#![allow(
    dead_code,
    reason = "shared by several test binaries, not all use everything"
)]

use mod_media::{
    ATTACHMENTS, AVATARS, BRAND_IMAGES, DOCUMENTS, IMAGES, MIB, MediaPurpose, Rules, VIDEOS,
    Visibility,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// What a file is for. Decides bucket, allowed types, size limit and permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Purpose {
    /// Image inside CMS content (public).
    CmsImage,
    /// Product or category image (public).
    CatalogImage,
    /// Product video shown on the product page (public, mp4 or webm, never transcoded).
    CatalogVideo,
    /// File attached to a support ticket (private).
    TicketAttachment,
    /// File attached to a staff chat message (private; only the channel's members read it).
    ChatAttachment,
    /// Training lesson video (private).
    TrainingVideo,
    /// Site brand image: logo or favicon (public).
    BrandImage,
    /// Profile picture (public).
    Avatar,
    /// Identity document a customer attaches to a KYC submission (private; only the uploader and
    /// staff with `kyc.review` read it).
    KycDocument,
}

/// Rendition widths of product images: small app-icon cards and a gallery.
pub(crate) const CATALOG_WIDTHS: &[u32] = &[128, 256, 512, 1024];

impl MediaPurpose for Purpose {
    fn all() -> &'static [Self] {
        &[
            Purpose::CmsImage,
            Purpose::CatalogImage,
            Purpose::CatalogVideo,
            Purpose::TicketAttachment,
            Purpose::ChatAttachment,
            Purpose::TrainingVideo,
            Purpose::BrandImage,
            Purpose::Avatar,
            Purpose::KycDocument,
        ]
    }

    fn as_str(self) -> &'static str {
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

    fn is_site_asset(self) -> bool {
        matches!(
            self,
            Purpose::CmsImage | Purpose::CatalogImage | Purpose::BrandImage
        )
    }

    fn widths(self) -> &'static [u32] {
        match self {
            Purpose::CatalogImage => CATALOG_WIDTHS,
            _ => mod_media::DEFAULT_WIDTHS,
        }
    }

    fn personal(self) -> bool {
        matches!(self, Purpose::KycDocument | Purpose::Avatar)
    }

    fn rules(self) -> Rules {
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
