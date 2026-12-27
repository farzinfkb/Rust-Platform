//! Staff endpoints for authors, banners and redirects (`cms.view` reads, `cms.edit` writes).
//! What visitors see at once also needs `cms.publish`: a banner that is or becomes active, and
//! every redirect, and an author of live entries. Every write leaves a trail row ([`crate::audit_source::record`]). Every
//! update carries the `version` the client read; another value is 409 `version_conflict`.

use kit_api::PageQuery;

use crate::model::PageOnly;

pub(crate) mod authors;
pub(crate) mod banners;
pub(crate) mod redirects;

fn page_of(q: &PageOnly) -> PageQuery {
    PageQuery {
        page: q.page,
        page_size: q.page_size,
    }
}
