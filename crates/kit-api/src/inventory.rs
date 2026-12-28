//! What an [`Api`] mounts, for checks.

use crate::access::Access;
use crate::route::Api;

/// A route of an [`Api`], and who may use it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RouteEntry {
    /// Its operation id.
    pub operation_id: &'static str,
    /// Such as `GET`.
    pub method: &'static str,
    /// In axum syntax, with `{param}` segments.
    pub path: &'static str,
    /// The permission. `public`, `authenticated` or `any of a, b` where it is not one.
    pub access: String,
}

impl<S> Api<S> {
    /// Every route, in the order in which they were added.
    pub fn inventory(&self) -> Vec<RouteEntry> {
        let routes = self.routes.iter();
        routes
            .map(|r| RouteEntry {
                operation_id: r.operation_id,
                method: r.method.upper(),
                path: r.path,
                access: match r.access {
                    Access::Public => "public".into(),
                    Access::Authenticated => "authenticated".into(),
                    Access::Perm(permission) => permission.into(),
                    Access::AnyOf(all) => format!("any of {}", all.join(", ")),
                },
            })
            .collect()
    }
}
