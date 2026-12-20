//! Cookie sessions, CSRF (double submit) and the principal lookup.

use std::collections::BTreeSet;

use axum::{
    extract::{FromRef, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Duration, Utc};
use kit_api::Principal;
use kit_db::Uuid;
use kit_http::ApiError;

use crate::{Auth, api_tokens, crypto};

pub const SESSION_COOKIE: &str = "sessionid";
pub const CSRF_COOKIE: &str = "csrftoken";
pub const CSRF_HEADER: &str = "x-csrftoken";
/// Longer bearer values are refused before hashing (real tokens are 47 characters).
const MAX_TOKEN_LEN: usize = 128;

/// The current session, in request extensions next to [`Principal`].
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub id: Uuid,
    pub user_id: Uuid,
    pub kind: String,
}

pub(crate) fn db_err(e: kit_db::sqlx::Error) -> ApiError {
    tracing::error!(error = %e, "auth database error");
    ApiError::internal()
}

pub(crate) fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty())
}

pub(crate) fn set_cookie(
    auth: &Auth,
    name: &str,
    value: &str,
    max_age: i64,
    http_only: bool,
) -> HeaderValue {
    let mut c = format!("{name}={value}; Path=/; Max-Age={max_age}; SameSite=Lax");
    if http_only {
        c.push_str("; HttpOnly");
    }
    if auth.config().secure_cookies {
        c.push_str("; Secure");
    }
    HeaderValue::from_str(&c).expect("cookie value is ASCII")
}

/// Cookies for a new session: session token + rotated CSRF token.
pub(crate) fn session_cookies(
    auth: &Auth,
    token: &str,
) -> axum::response::AppendHeaders<[(header::HeaderName, HeaderValue); 2]> {
    let age = auth.config().session_days * 86_400;
    axum::response::AppendHeaders([
        (
            header::SET_COOKIE,
            set_cookie(auth, SESSION_COOKIE, token, age, true),
        ),
        (
            header::SET_COOKIE,
            set_cookie(auth, CSRF_COOKIE, &crypto::new_token(), 365 * 86_400, false),
        ),
    ])
}

/// Opens a session; returns the raw token for the cookie.
pub(crate) async fn create(
    auth: &Auth,
    user_id: Uuid,
    kind: &str,
    headers: &HeaderMap,
) -> Result<String, ApiError> {
    let token = crypto::new_token();
    let ua: Option<String> = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.chars().take(300).collect());
    let ip_prefix = crate::devices::mask_ip(&client_ip(auth, headers));
    let expires = Utc::now() + Duration::days(auth.config().session_days);
    kit_db::sqlx::query(
        "INSERT INTO auth.sessions (id, token_hash, user_id, kind, user_agent, ip_prefix, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(kit_db::new_id())
    .bind(crypto::sha256(token.as_bytes()))
    .bind(user_id)
    .bind(kind)
    .bind(ua)
    .bind(ip_prefix)
    .bind(expires)
    .execute(auth.db().pool())
    .await
    .map_err(db_err)?;
    Ok(token)
}

/// Permissions of a user for a session kind. Customer sessions never get staff-role permissions.
pub(crate) async fn permissions(
    auth: &Auth,
    user_id: Uuid,
    kind: &str,
) -> Result<(Vec<String>, BTreeSet<String>), ApiError> {
    let rows: Vec<(String, bool, bool, Vec<String>)> = kit_db::sqlx::query_as(
        "SELECT r.name, r.staff, r.all_perms, r.perms FROM auth.user_roles ur
         JOIN auth.roles r ON r.id = ur.role_id WHERE ur.user_id = $1 ORDER BY r.name",
    )
    .bind(user_id)
    .fetch_all(auth.db().pool())
    .await
    .map_err(db_err)?;
    let mut roles = Vec::new();
    let mut perms = BTreeSet::new();
    for (name, staff, all, list) in rows {
        if staff && kind != "staff" {
            continue;
        }
        roles.push(name);
        if all {
            perms.extend(auth.config().known_permissions.iter().cloned());
        }
        perms.extend(list);
    }
    Ok((roles, perms))
}

pub(crate) async fn lookup(
    auth: &Auth,
    token: &str,
    headers: &HeaderMap,
) -> Result<Option<(SessionInfo, Principal)>, ApiError> {
    let row: Option<(Uuid, Uuid, String, DateTime<Utc>)> = kit_db::sqlx::query_as(
        "SELECT s.id, s.user_id, s.kind, s.last_seen_at FROM auth.sessions s
         JOIN auth.users u ON u.id = s.user_id
         WHERE s.token_hash = $1 AND s.revoked_at IS NULL AND s.expires_at > now() AND u.status = 'active'",
    )
    .bind(crypto::sha256(token.as_bytes()))
    .fetch_optional(auth.db().pool())
    .await
    .map_err(db_err)?;
    let Some((id, user_id, kind, last_seen)) = row else {
        return Ok(None);
    };
    if Utc::now() - last_seen > Duration::minutes(5) {
        // Sliding expiry and the masked network, written together at most every 5 minutes.
        kit_db::sqlx::query(
            "UPDATE auth.sessions SET last_seen_at = now(), expires_at = now() + make_interval(days => $2),
                    ip_prefix = COALESCE($3, ip_prefix)
             WHERE id = $1",
        )
        .bind(id)
        .bind(i32::try_from(auth.config().session_days).unwrap_or(30))
        .bind(crate::devices::mask_ip(&client_ip(auth, headers)))
        .execute(auth.db().pool())
        .await
        .map_err(db_err)?;
    }
    let (_, permissions) = permissions(auth, user_id, &kind).await?;
    Ok(Some((
        SessionInfo { id, user_id, kind },
        Principal {
            user_id: Some(user_id.to_string()),
            permissions,
            ..Default::default()
        },
    )))
}

/// The bearer token of a request. `Ok(None)` when there is no `Authorization: Bearer` header
/// (other schemes are not ours); 400 `ambiguous_credentials` when the header is repeated.
pub(crate) fn bearer(headers: &HeaderMap) -> Result<Option<&str>, ApiError> {
    let mut all = headers.get_all(header::AUTHORIZATION).iter();
    let Some(first) = all.next() else {
        return Ok(None);
    };
    if all.next().is_some() {
        return Err(ambiguous());
    }
    let Ok(v) = first.to_str() else {
        return Ok(None);
    };
    Ok(v.split_once(' ')
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, t)| t.trim()))
}

fn ambiguous() -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "ambiguous_credentials",
        "Send either a session cookie or a bearer token, not both",
    )
}

/// The one 401 for every bad token (unknown, revoked, expired, owner blocked or no longer staff).
fn token_rejected() -> Response {
    let mut r = ApiError::new(
        StatusCode::UNAUTHORIZED,
        "not_authenticated",
        "Sign in required",
    )
    .into_response();
    r.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    r
}

/// Middleware: resolves the session cookie, or an API token (`Authorization: Bearer pat_...`),
/// into [`Principal`]. A cookie session also sets [`SessionInfo`]; a token sets
/// [`crate::TokenInfo`] and never `SessionInfo`.
///
/// - Cookie and Bearer together: 400 (which one is the caller?). This also keeps the CSRF
///   exemption below honest: a Bearer request is exempt only because it carries no session cookie.
/// - A `pat_` token that does not resolve is 401 at once, with the same body whatever the reason.
/// - A request that carries a Bearer header never gets `Set-Cookie`: API clients hold no cookies.
pub async fn session_layer(State(auth): State<Auth>, mut req: Request, next: Next) -> Response {
    let bearer_token = match bearer(req.headers()) {
        Ok(b) => b.map(str::to_owned),
        Err(e) => return e.into_response(),
    };
    let cookie_token = cookie(req.headers(), SESSION_COOKIE).map(str::to_owned);
    if let Some(token) = bearer_token {
        if cookie_token.is_some() {
            return ambiguous().into_response();
        }
        if token.starts_with(api_tokens::TOKEN_PREFIX) && token.len() <= MAX_TOKEN_LEN {
            match api_tokens::authenticate(&auth, &token).await {
                Ok(Some((info, principal))) => {
                    req.extensions_mut().insert(info);
                    req.extensions_mut().insert(principal);
                }
                Ok(None) => return token_rejected(),
                Err(e) => return e.into_response(),
            }
        } else if token.starts_with(api_tokens::TOKEN_PREFIX) {
            return token_rejected();
        }
        let mut resp = next.run(req).await;
        resp.headers_mut().remove(header::SET_COOKIE);
        return resp;
    }
    if let Some(token) = cookie_token {
        match lookup(&auth, &token, req.headers()).await {
            Ok(Some((info, principal))) => {
                req.extensions_mut().insert(info);
                req.extensions_mut().insert(principal);
            }
            Ok(None) => {}
            Err(e) => return e.into_response(),
        }
    }
    next.run(req).await
}

/// Middleware: unsafe methods from cookie clients must echo the `csrftoken` cookie in
/// `X-CSRFToken`. Bearer clients are exempt **only when the request has no session cookie**
/// (nothing ambient for a third site to ride on; cookie + Bearer is refused by the session layer).
pub async fn csrf_layer(req: Request, next: Next) -> Result<Response, ApiError> {
    let safe = matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    let bearer =
        bearer(req.headers())?.is_some() && cookie(req.headers(), SESSION_COOKIE).is_none();
    // Webhooks authenticate themselves (signature or secret header) and never use cookies.
    // The external order manager's webhook (decisions §109) is signed the same way; it lives
    // outside `/webhooks/` (exact path match only).
    let webhook = req.uri().path().starts_with("/api/v1/webhooks/")
        || req.uri().path() == "/api/v1/fulfillment/webhook";
    if !safe && !bearer && !webhook {
        let c = cookie(req.headers(), CSRF_COOKIE);
        let h = req.headers().get(CSRF_HEADER).and_then(|v| v.to_str().ok());
        let ok = matches!((c, h), (Some(c), Some(h)) if crypto::ct_eq(c.as_bytes(), h.as_bytes()));
        if !ok {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "csrf_failed",
                "CSRF check failed",
            ));
        }
    }
    Ok(next.run(req).await)
}

pub(crate) async fn logout<S>(State(state): State<S>, req: Request) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    if let Some(info) = req.extensions().get::<SessionInfo>() {
        kit_db::sqlx::query("UPDATE auth.sessions SET revoked_at = now() WHERE id = $1")
            .bind(info.id)
            .execute(auth.db().pool())
            .await
            .map_err(db_err)?;
    }
    let clear = set_cookie(&auth, SESSION_COOKIE, "", 0, true);
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, clear)]).into_response())
}

pub(crate) fn client_ip(auth: &Auth, headers: &HeaderMap) -> String {
    headers
        .get(auth.config().client_ip_header.as_str())
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}
