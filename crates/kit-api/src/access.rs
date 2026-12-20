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
}

/// The caller, inserted into request extensions by the auth layer (kit-auth).
#[derive(Debug, Clone, Default)]
pub struct Principal {
    pub user_id: Option<String>,
    pub permissions: BTreeSet<String>,
    /// The caller authenticated with an API token (`Authorization: Bearer`), not a session.
    /// A token carries its scopes (`permissions`) and nothing else: it is refused on
    /// [`Access::Authenticated`] routes and looks anonymous on [`Access::Public`] ones, so it can
    /// only reach routes that name a permission it holds. Default `false`.
    pub via_token: bool,
}

impl Principal {
    pub fn is_authenticated(&self) -> bool {
        self.user_id.is_some()
    }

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
    if let Access::Perm(perm) = access
        && !p.is_some_and(|p| p.has(perm))
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "permission_denied",
            "Not allowed",
        ));
    }
    Ok(next.run(req).await)
}
