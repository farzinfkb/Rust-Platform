use std::{collections::BTreeSet, convert::Infallible};

use axum::{
    extract::{FromRequestParts, Request},
    http::{StatusCode, request::Parts},
    middleware::Next,
    response::Response,
};
use kit_http::ApiError;
use uuid::Uuid;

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

/// The caller of a request, as an extractor: who it is and what they may do, without the text id of
/// [`Principal`]. It never refuses a request by itself; the route's [`Access`] did that before.
///
/// ```
/// use kit_api::Caller;
/// use kit_http::ApiError;
///
/// async fn mine(caller: Caller) -> Result<String, ApiError> {
///     Ok(format!("{} edits: {}", caller.user()?, caller.has("orders.edit")))
/// }
/// # let _: axum::Router = axum::Router::new().route("/", axum::routing::get(mine));
/// ```
#[derive(Debug, Clone, Default)]
pub struct Caller {
    user: Option<Uuid>,
    permissions: BTreeSet<String>,
}

impl Caller {
    /// The user's id.
    ///
    /// # Errors
    ///
    /// 401 `not_authenticated` for an anonymous caller, which only [`Access::Public`] routes let in, and when
    /// the auth layer set a [`Principal::user_id`] that is no UUID.
    pub fn user(&self) -> Result<Uuid, ApiError> {
        self.user.ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "not_authenticated",
                "Sign in required",
            )
        })
    }

    /// Whether the caller holds exactly `perm`.
    pub fn has(&self, perm: &str) -> bool {
        self.permissions.contains(perm)
    }

    /// Refuses a caller who does not hold exactly `perm`: for a permission that depends on the input,
    /// beyond the route's [`Access`].
    ///
    /// # Errors
    ///
    /// 403 `permission_denied`, the same answer as the route's own check.
    pub fn require(&self, perm: &str) -> Result<(), ApiError> {
        if self.has(perm) {
            Ok(())
        } else {
            Err(permission_denied())
        }
    }

    /// Every permission the caller holds.
    pub fn permissions(&self) -> &BTreeSet<String> {
        &self.permissions
    }
}

impl From<&Principal> for Caller {
    fn from(p: &Principal) -> Self {
        Self {
            user: p.user_id.as_deref().and_then(|id| id.parse().ok()),
            permissions: p.permissions.clone(),
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let principal = parts.extensions.get::<Principal>();
        Ok(principal.map(Self::from).unwrap_or_default())
    }
}

fn permission_denied() -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, "permission_denied", "Not allowed")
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
            #[cfg(feature = "operations")]
            req.extensions_mut().remove::<kit_idempotency::Owner>();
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
        return Err(permission_denied());
    }
    Ok(next.run(req).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn caller(principal: Option<Principal>) -> Caller {
        let (mut parts, ()) = Request::new(()).into_parts();
        parts.extensions.extend(
            principal
                .map(|p| {
                    let mut e = axum::http::Extensions::new();
                    e.insert(p);
                    e
                })
                .unwrap_or_default(),
        );
        let Ok(caller) = Caller::from_request_parts(&mut parts, &()).await;
        caller
    }

    #[tokio::test]
    async fn the_caller_is_the_principal_or_nobody() {
        let id = Uuid::from_u128(7);
        let signed_in = caller(Some(Principal {
            user_id: Some(id.to_string()),
            permissions: BTreeSet::from(["orders.edit".to_owned()]),
            via_token: false,
        }))
        .await;
        assert_eq!(signed_in.user().expect("signed in"), id);
        assert!(signed_in.has("orders.edit") && !signed_in.has("orders"));
        assert_eq!(signed_in.permissions().len(), 1);
        signed_in.require("orders.edit").expect("held");
        let e = signed_in.require("orders").expect_err("not held");
        assert_eq!(
            (e.status, e.code),
            (StatusCode::FORBIDDEN, "permission_denied")
        );
        let no_uuid = Principal {
            user_id: Some("7".to_owned()),
            ..Principal::default()
        };
        for nobody in [None, Some(Principal::default()), Some(no_uuid)] {
            let e = caller(nobody).await.user().expect_err("anonymous");
            assert_eq!(
                (e.status, e.code),
                (StatusCode::UNAUTHORIZED, "not_authenticated")
            );
        }
    }
}
