//! A small purpose catalog for the unit tests.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::purpose::{DOCUMENTS, IMAGES, MIB, MediaPurpose, Rules, VIDEOS, Visibility};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Toy {
    /// Public site image with its own widths.
    Logo,
    /// Public site image with the default widths.
    Banner,
    /// Public video, not a site asset.
    Clip,
    /// Private and personal.
    Passport,
}

impl MediaPurpose for Toy {
    fn all() -> &'static [Self] {
        &[Toy::Logo, Toy::Banner, Toy::Clip, Toy::Passport]
    }

    fn as_str(self) -> &'static str {
        match self {
            Toy::Logo => "logo",
            Toy::Banner => "banner",
            Toy::Clip => "clip",
            Toy::Passport => "passport",
        }
    }

    fn rules(self) -> Rules {
        let public = |types, max_size| Rules {
            visibility: Visibility::Public,
            types,
            max_size,
            upload_perm: Some("site.edit"),
            view_perm: None,
        };
        match self {
            Toy::Logo | Toy::Banner => public(IMAGES, 10 * MIB),
            Toy::Clip => public(VIDEOS, 100 * MIB),
            Toy::Passport => Rules {
                visibility: Visibility::Private,
                types: DOCUMENTS,
                max_size: 10 * MIB,
                upload_perm: None,
                view_perm: Some("kyc.review"),
            },
        }
    }

    fn is_site_asset(self) -> bool {
        matches!(self, Toy::Logo | Toy::Banner)
    }

    fn widths(self) -> &'static [u32] {
        match self {
            Toy::Logo => &[128, 256, 512, 1024],
            _ => crate::DEFAULT_WIDTHS,
        }
    }

    fn personal(self) -> bool {
        self == Toy::Passport
    }
}

#[test]
fn the_toy_catalog_passes_the_checks() {
    assert_eq!(crate::check_purposes::<Toy>(), Ok(()));
    assert_eq!(Toy::parse("passport"), Some(Toy::Passport));
    assert_eq!(Toy::parse("nope"), None);
}
