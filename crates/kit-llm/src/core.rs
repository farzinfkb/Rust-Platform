//! Rules about model names and text, without I/O.

mod catalog;
mod redact;
mod route;
mod served;

pub use catalog::{catalog_id_of, normal_model_id};
pub use redact::{EMAIL_MARK, LINK_MARK, NUMBER_MARK, redact_contact_details};
pub use route::{Asked, MAX_ROUTE_CHARS, ModelRoute, ProviderId, requests_for};
pub use served::{model_scope_matches, served_model_of};
