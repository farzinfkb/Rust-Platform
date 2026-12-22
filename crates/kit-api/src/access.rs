use std::collections::BTreeSet;

use axum::{extract::Request, http::StatusCode, middleware::Next, response::Response};
use kit_http::ApiError;

/// Who may call a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Anyone, including anonymous visitors.
    Public,
    /// Any signed-in principal.
    Authenticated,
    /// A principal holding this permission (dot form, e.g. `orders.edit`).
    Perm(&'static str),
    /// A principal holding at least one of these permissions. An empty list lets nobody in.
    /// Such a route is not an MCP tool ([`McpTool::permission`](crate::McpTool::permission) is one
    /// name).
    AnyOf(&'static [&'static str]),
}

impl Access {
    /// The permissions the route names; empty for public and signed-in-only routes.
    pub(crate) fn permissions(&self) -> &[&'static str] {
        match self {
            Self::Public | Self::Authenticated => &[],
            Self::Perm(p) => std::slice::from_ref(p),
            Self::AnyOf(all) => all,
        }
    }
}

/// The caller, inserted into request extensions by the auth layer in front of the router
/// ([`Api::router`](crate::Api::router)).
#[derive(Debug, Clone, Default)]
pub struct Principal {
    /// Stable id of the signed-in user (modules here parse it as a UUID); `None` for an anonymous
    /// caller.
    pub user_id: Option<String>,
    /// Permissions the caller holds, in dot form (`orders.edit`). For an API token these are its
    /// scopes.
    pub permissions: BTreeSet<String>,
    /// The caller authenticated with an API token (`Authorization: Bearer`), not a session.
    /// A token carries its scopes (`permissions`) and nothing else: it is refused on
    /// [`Access::Authenticated`] routes and looks anonymous on [`Access::Public`] ones, so it can
    /// only reach routes that name a permission it holds. Default `false`.
    pub via_token: bool,
}

impl Principal {
    /// Whether there is a user behind the request, by session or by token.
    pub fn is_authenticated(&self) -> bool {
        self.user_id.is_some()
    }

    /// Whether `permissions` holds exactly `perm` (no wildcards or hierarchy).
    pub fn has(&self, perm: &str) -> bool {
        self.permissions.contains(perm)
    }
}

pub(crate) async fn check(
    access: Access,
    mut req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let via_token = req
        .extensions()
        .get::<Principal>()
        .is_some_and(|p| p.via_token);
    if access == Access::Public {
        if via_token {
            // Handlers that optionally read the caller (cart, checkout, ...) must not see a
            // token's owner: replace the principal with the anonymous one.
            req.extensions_mut().insert(Principal::default());
        }
        return Ok(next.run(req).await);
    }
    if via_token && access == Access::Authenticated {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "session_required",
            "A signed-in session is required, not an API token",
        ));
    }
    let p = req.extensions().get::<Principal>();
    let authed = p.is_some_and(Principal::is_authenticated);
    if !authed {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "not_authenticated",
            "Sign in required",
        ));
    }
    if access != Access::Authenticated
        && !p.is_some_and(|p| access.permissions().iter().any(|perm| p.has(perm)))
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "permission_denied",
            "Not allowed",
        ));
    }
    Ok(next.run(req).await)
}
