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
use kit_db::sqlx::AssertSqlSafe;
use kit_db::{Uuid, sqlx::PgConnection};
use kit_http::ApiError;

use crate::{Auth, api_tokens, crypto};

/// Cookie that carries the raw session token (`HttpOnly`, `SameSite=Lax`, `Secure` when
/// [`AuthConfig::secure_cookies`](crate::AuthConfig::secure_cookies) is on). The server stores only
/// a SHA-256 of the token.
pub const SESSION_COOKIE: &str = "sessionid";
/// Cookie holding the CSRF token. It is readable by scripts on purpose: unsafe requests must echo
/// it in the `X-CSRFToken` header (see [`csrf_layer`]). A new one is set at each sign-in.
pub const CSRF_COOKIE: &str = "csrftoken";
pub(crate) const CSRF_HEADER: &str = "x-csrftoken";
/// Longer bearer values are refused before hashing (real tokens are 47 characters).
const MAX_TOKEN_LEN: usize = 128;

/// The current session, in request extensions next to [`Principal`].
#[derive(Debug, Clone)]
pub struct SessionInfo {
    /// Id of the session record; not the cookie token.
    pub id: Uuid,
    /// The signed-in user.
    pub user_id: Uuid,
    /// `customer` or `staff`. A staff session was opened with a password and a second factor,
    /// or by the host ([`open_staff_session`](crate::open_staff_session)).
    pub kind: String,
}

pub(crate) fn db_err(e: kit_db::sqlx::Error) -> ApiError {
    ApiError::logged("auth database error", kit_db::Redacted(&e))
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

#[allow(clippy::expect_used, reason = "name, token and attributes are ASCII")]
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

/// Cookies for a new session: session token + rotated CSRF token. The session cookie lasts as long as the
/// session ever can: the server ends one that is not used, and the browser must not forget one that is.
pub(crate) fn session_cookies(
    auth: &Auth,
    token: &str,
    kind: &str,
) -> axum::response::AppendHeaders<[(header::HeaderName, HeaderValue); 2]> {
    let age = i64::from(days_i32(auth.0.session_limits.max_days(kind))) * 86_400;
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

/// Opens a session on the caller's transaction, so it exists exactly when the sign-in that earned
/// it is committed; returns the raw token for the cookie. The caller holds a lock on the user row
/// (at least `FOR SHARE`): a block or an erasure that runs at the same time then also ends it.
pub(crate) async fn create(
    conn: &mut PgConnection,
    auth: &Auth,
    user_id: Uuid,
    kind: &str,
    headers: &HeaderMap,
) -> Result<String, ApiError> {
    create_by(conn, auth, user_id, kind, None, headers).await
}

/// [`create`] for a sign-in whose first factor the host checked by `method`.
pub(crate) async fn create_by(
    conn: &mut PgConnection,
    auth: &Auth,
    user_id: Uuid,
    kind: &str,
    method: Option<&str>,
    headers: &HeaderMap,
) -> Result<String, ApiError> {
    let token = crypto::new_token();
    let ua: Option<String> = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.chars().take(300).collect());
    let ip_prefix = crate::devices::mask_ip(&client_ip(auth, headers));
    let days = auth
        .config()
        .session_days
        .min(auth.0.session_limits.max_days(kind));
    let expires = Utc::now() + Duration::days(days);
    kit_db::sqlx::query(
        "INSERT INTO auth.sessions (id, token_hash, user_id, kind, user_agent, ip_prefix, expires_at, method)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(kit_db::new_id())
    .bind(crypto::sha256(token.as_bytes()))
    .bind(user_id)
    .bind(kind)
    .bind(ua)
    .bind(ip_prefix)
    .bind(expires)
    .bind(method)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(token)
}

/// 401: no open session.
pub(crate) fn signed_out() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "not_authenticated",
        "Sign in required",
    )
}

/// 403: the route is for customers, not for staff accounts or API tokens.
pub(crate) fn customer_required() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "customer_session_required",
        "Customer session required",
    )
}

/// The caller's customer session.
pub(crate) fn customer(req: &Request) -> Result<SessionInfo, ApiError> {
    let s = req
        .extensions()
        .get::<SessionInfo>()
        .cloned()
        .ok_or_else(signed_out)?;
    if s.kind == "customer" {
        Ok(s)
    } else {
        Err(customer_required())
    }
}

/// Locks the caller's user row and checks that the account is active and this session still open.
/// Another request may have ended it since the session layer looked: the answer is the one the
/// caller's next request would get. Every change that adds a way into the account starts here.
pub(crate) async fn lock_open(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
    session: Uuid,
) -> Result<(), ApiError> {
    if crate::deletion::lock_user(conn, user).await? != "active" {
        return Err(signed_out());
    }
    match open_kind(auth, conn, user, session).await? {
        Some(_) => Ok(()),
        None => Err(signed_out()),
    }
}

/// The kind of this session of `user`; `None` once it has ended.
pub(crate) async fn open_kind(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
    session: Uuid,
) -> Result<Option<String>, ApiError> {
    kit_db::sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT s.kind FROM auth.sessions s WHERE s.id = $1 AND s.user_id = $2 AND {}",
        live(auth)
    )))
    .bind(session)
    .bind(user)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)
}

/// The SQL condition for a session `s` that still signs its user in: not ended, not expired and
/// not older than [`crate::SessionLimits`] allow.
pub(crate) fn live(auth: &Auth) -> String {
    let limits = auth.0.session_limits;
    format!(
        "s.revoked_at IS NULL AND s.expires_at > now()
         AND s.created_at > now() - make_interval(days => CASE s.kind WHEN 'staff' THEN {} ELSE {} END)",
        days_i32(limits.staff_max_days),
        days_i32(limits.customer_max_days)
    )
}

/// Ends the sessions of `user`, all but `except`, and returns how many of them were live: the others
/// signed nobody in any more, so nobody is told about them. Telegram sign-ins on their way go too:
/// one confirmed in the bot becomes a session as soon as the browser asks. So do the unfinished sign-ins of a member,
/// an open reset of the password and the trust in browsers. The caller holds the user row's lock, so a sign-in at the same moment is either seen here or finds nothing to finish.
pub(crate) async fn end(
    auth: &Auth,
    conn: &mut kit_db::sqlx::PgConnection,
    user: Uuid,
    except: Option<Uuid>,
) -> Result<u64, ApiError> {
    kit_db::sqlx::query(crate::telegram::FORGET_LOGINS)
        .bind(user)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    crate::member::end_open(&mut *conn, user).await?;
    crate::member::forget_devices(&mut *conn, user).await?;
    let sql = format!(
        "WITH live AS (SELECT s.id FROM auth.sessions s WHERE s.user_id = $1 AND {}),
              ended AS (UPDATE auth.sessions SET revoked_at = now()
                         WHERE user_id = $1 AND id IS DISTINCT FROM $2 AND revoked_at IS NULL
                        RETURNING id)
         SELECT count(*) FROM ended JOIN live USING (id)",
        live(auth)
    );
    let ended: i64 = kit_db::sqlx::query_scalar(kit_db::sqlx::AssertSqlSafe(sql))
        .bind(user)
        .bind(except)
        .fetch_one(conn)
        .await
        .map_err(db_err)?;
    Ok(ended.unsigned_abs())
}

/// Permissions of a user for a session kind. Customer sessions never get staff-role permissions.
pub(crate) async fn permissions_in(
    auth: &Auth,
    conn: &mut PgConnection,
    user_id: Uuid,
    kind: &str,
) -> Result<(Vec<String>, BTreeSet<String>), ApiError> {
    let rows: Vec<(String, bool, bool, Vec<String>)> = kit_db::sqlx::query_as(
        "SELECT r.name, r.staff, r.all_perms, r.perms FROM auth.user_roles ur
         JOIN auth.roles r ON r.id = ur.role_id WHERE ur.user_id = $1 ORDER BY r.name",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let mut roles = Vec::new();
    let mut perms = BTreeSet::new();
    for (name, staff, all, list) in rows {
        if add_role(auth, &mut perms, kind, (staff, all, list)) {
            roles.push(name);
        }
    }
    Ok((roles, perms))
}

/// `staff`, `all_perms` and `perms` of a role.
type Role = (bool, bool, Vec<String>);

/// Adds what the role gives a session of `kind`, or says that it gives nothing.
fn add_role(
    auth: &Auth,
    perms: &mut BTreeSet<String>,
    kind: &str,
    (staff, all, list): Role,
) -> bool {
    if staff && kind != "staff" {
        return false;
    }
    if all {
        perms.extend(auth.config().known_permissions.iter().cloned());
    }
    perms.extend(list);
    true
}

/// Joins the roles of the user `u` as `r`. A user without one stays, with NULL in every column of `r`.
pub(crate) const ROLES_OF_USER: &str = "LEFT JOIN (auth.user_roles ur
              JOIN auth.roles r ON r.id = ur.role_id) ON ur.user_id = u.id";

/// The role columns of a row joined with [`ROLES_OF_USER`].
pub(crate) type JoinedRole = (Option<bool>, Option<bool>, Option<Vec<String>>);

/// The permissions of a session of `kind` from its rows joined with [`ROLES_OF_USER`].
pub(crate) fn joined_permissions(
    auth: &Auth,
    kind: &str,
    roles: impl Iterator<Item = JoinedRole>,
) -> BTreeSet<String> {
    let mut perms = BTreeSet::new();
    for role in roles {
        if let (Some(staff), Some(all), Some(list)) = role {
            add_role(auth, &mut perms, kind, (staff, all, list));
        }
    }
    perms
}

/// Days for `make_interval`; a value past its range is as good as "never".
fn days_i32(days: i64) -> i32 {
    // 100 years: further back or ahead would leave the range of dates that make sense here.
    i32::try_from(days.clamp(0, 36_500)).unwrap_or(36_500)
}

pub(crate) async fn lookup(
    auth: &Auth,
    token: &str,
    headers: &HeaderMap,
) -> Result<Option<(SessionInfo, Principal)>, ApiError> {
    let limits = auth.0.session_limits;
    // One row per role, or a single one: every signed-in request runs this, so it is one round trip.
    type Row = (
        Uuid,
        Uuid,
        String,
        DateTime<Utc>,
        Option<bool>,
        Option<bool>,
        Option<Vec<String>>,
    );
    let rows: Vec<Row> = kit_db::sqlx::query_as(AssertSqlSafe(format!(
        "SELECT s.id, s.user_id, s.kind, s.last_seen_at, r.staff, r.all_perms, r.perms
           FROM auth.sessions s JOIN auth.users u ON u.id = s.user_id {ROLES_OF_USER}
          WHERE s.token_hash = $1 AND u.status = 'active' AND {}",
        live(auth)
    )))
    .bind(crypto::sha256(token.as_bytes()))
    .fetch_all(auth.db().pool())
    .await
    .map_err(db_err)?;
    let Some((id, user_id, kind, last_seen, ..)) = rows.first().cloned() else {
        return Ok(None);
    };
    let roles = rows.into_iter().map(|r| (r.4, r.5, r.6));
    let permissions = joined_permissions(auth, &kind, roles);
    if Utc::now() - last_seen > Duration::minutes(5) {
        // Sliding expiry (never past the maximum age) and the masked network, written together at
        // most every 5 minutes.
        kit_db::sqlx::query(
            "UPDATE auth.sessions SET last_seen_at = now(),
                    expires_at = LEAST(now() + make_interval(days => $2),
                                       created_at + make_interval(days => $4)),
                    ip_prefix = COALESCE($3, ip_prefix)
             WHERE id = $1 AND last_seen_at < now() - interval '5 minutes'",
        )
        .bind(id)
        .bind(days_i32(auth.config().session_days))
        .bind(crate::devices::mask_ip(&client_ip(auth, headers)))
        .bind(days_i32(limits.max_days(&kind)))
        .execute(auth.db().pool())
        .await
        .map_err(db_err)?;
    }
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
/// Webhooks (`/api/v1/webhooks/...` and exactly `/api/v1/fulfillment/webhook`) and unsubscribe links
/// (`/api/v1/public/unsubscribe/...`) prove themselves and are exempt too: serve no route there that
/// trusts the session cookie.
pub async fn csrf_layer(req: Request, next: Next) -> Result<Response, ApiError> {
    let safe = matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    let bearer =
        bearer(req.headers())?.is_some() && cookie(req.headers(), SESSION_COOKIE).is_none();
    // Webhooks authenticate themselves (signature or secret header) and never use cookies.
    // The external order manager's webhook is signed the same way; it lives
    // outside `/webhooks/` (exact path match only).
    let path = req.uri().path();
    let webhook = path.starts_with("/api/v1/webhooks/") || path == "/api/v1/fulfillment/webhook";
    // The signed token in the path is the permission; mail programs post here without any cookie
    // (RFC 8058), and the page behind the link is a plain form, which cannot send a header.
    let unsubscribe = path.starts_with("/api/v1/public/unsubscribe/");
    if !safe && !bearer && !webhook && !unsubscribe {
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
    kit_http::client_ip(headers, &auth.config().client_ip_header)
}
