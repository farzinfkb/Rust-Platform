//! Staff API tokens (personal access tokens).
//!
//! Security model, in one place:
//! - The token is `pat_` + 32 random bytes (base64url) from the same CSPRNG as session tokens.
//!   Only its SHA-256 is stored; the plain value exists in the create answer (`no-store`) and
//!   nowhere else. [`ApiTokenCreated`] has a hand-written `Debug` that redacts it.
//! - Creating, listing and revoking tokens needs a **staff cookie session** (password + TOTP):
//!   [`StaffSession`] refuses Bearer requests, so a token can never mint, list or revoke tokens.
//!   Creating one also needs a fresh authenticator code: a token outlives the session, so a stolen
//!   session alone must not get to one.
//! - A token authenticates as `scopes ∩ the owner's current staff permissions`, recomputed on
//!   every request ([`authenticate`]), so a role change shrinks the token at once. Scopes are
//!   validated at creation as a subset of the creator's own permissions (no escalation).
//! - A token stops working when revoked, expired, the owner is not `active`, or the owner has no
//!   staff credentials. Every one of those is the same single-query miss, so the 401 is identical
//!   for unknown, revoked and expired tokens.
//! - Ending a user's sessions ([`revoke_all`] from `end_sessions`) ends their tokens too.

use std::collections::BTreeSet;

use axum::{
    Json,
    extract::{FromRef, FromRequestParts, State},
    http::{HeaderValue, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Duration, Utc};
use kit_api::Principal;
use kit_db::Uuid;
use kit_db::sqlx::AssertSqlSafe;
use kit_http::{ApiError, JsonBody, Path};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::admin::{audit, escalation};
use crate::session::{ROLES_OF_USER, SessionInfo, db_err, joined_permissions};
use crate::{Auth, crypto};

/// Every API token starts with this; anything else in `Authorization: Bearer` is not ours.
pub(crate) const TOKEN_PREFIX: &str = "pat_";
const DEFAULT_DAYS: i64 = 90;
const MAX_DAYS: i64 = 365;
/// Most live (not revoked, not expired) tokens one account may hold.
const MAX_LIVE: i64 = 25;
const MAX_SCOPES: usize = 200;
/// Auth's own permissions a token never carries, because what they do outlives the token or acts as
/// the person:
/// - `admin.access`: staff self-service on the owner's own identity.
/// - `staff.manage` and `roles.manage`: a leaked token could make a staff account or widen a role,
///   and that access would stay after the token is revoked.
/// - `users.contact.manage`: it can move a customer's account to a contact of the caller's choice,
///   who then signs in with a code; revoking the token does not give the account back.
///
/// The app adds its own with
/// [`crate::Auth::with_not_delegable`] (for example a customer-facing area or personal
/// progress). A token never carries them: creation answers 422 `scope_not_delegable`, and
/// `authenticate` drops them from any stored row.
pub const AUTH_NOT_DELEGABLE: &[&str] = &[
    "admin.access",
    "staff.manage",
    "roles.manage",
    "users.contact.manage",
];
/// `last_used_at` is written at most this often per token.
const TOUCH_EVERY: Duration = Duration::minutes(1);

// ---- request context ------------------------------------------------------------------------

/// Set by the session layer next to [`Principal`] when a request authenticated with a token.
/// It carries ids only, never token material.
#[derive(Debug, Clone)]
pub struct TokenInfo {
    /// Id of the token's record; not secret and not derived from the token.
    pub id: Uuid,
    /// The account that owns the token and on whose behalf the request acts.
    pub user_id: Uuid,
}

/// The caller of a token-management endpoint: a signed-in staff **cookie session**. A request
/// authenticated by Bearer token (or by a non-staff session) is refused with 403
/// `session_required`; a request with no credentials is 401.
pub(crate) struct StaffSession {
    pub user: Uuid,
    /// Id of the cookie session (passkey ceremonies are bound to it).
    pub session: Uuid,
    pub perms: BTreeSet<String>,
}

impl<S: Send + Sync> FromRequestParts<S> for StaffSession {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let principal = parts.extensions.get::<Principal>();
        let user = principal
            .and_then(|p| p.user_id.as_deref())
            .and_then(|s| Uuid::parse_str(s).ok())
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::UNAUTHORIZED,
                    "not_authenticated",
                    "Sign in required",
                )
            })?;
        let session = parts.extensions.get::<SessionInfo>().cloned();
        // `SessionInfo` is only ever set from the session cookie; the token check is a second
        // lock in case a future layer sets both.
        let ok = parts.extensions.get::<TokenInfo>().is_none()
            && session
                .as_ref()
                .is_some_and(|s| s.kind == "staff" && s.user_id == user);
        let Some(session) = session.filter(|_| ok) else {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "session_required",
                "A signed-in staff session is required",
            ));
        };
        Ok(StaffSession {
            user,
            session: session.id,
            perms: principal.map(|p| p.permissions.clone()).unwrap_or_default(),
        })
    }
}

// ---- views ---------------------------------------------------------------------------------

/// A token as listed: never the secret, never its hash.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ApiToken {
    /// Id of the token, used to revoke it.
    pub id: Uuid,
    /// Label chosen when the token was created.
    pub name: String,
    /// First 8 characters of the token (`pat_` + 4), to recognise it in a list.
    pub prefix: String,
    /// Permissions the token was limited to when created; it can never exceed the owner's
    /// current permissions.
    pub scopes: Vec<String>,
    /// When the token was created.
    pub created_at: DateTime<Utc>,
    /// Last time the token authenticated a request, recorded at most once a minute; `null` if never
    /// used.
    pub last_used_at: Option<DateTime<Utc>>,
    /// From this instant on the token is refused.
    pub expires_at: DateTime<Utc>,
    /// When the token was revoked; `null` if it was not. A token can be expired without being
    /// revoked.
    pub revoked_at: Option<DateTime<Utc>>,
}

/// The API tokens of one account, including revoked and expired ones.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ApiTokenList {
    /// Newest first, at most 100.
    pub results: Vec<ApiToken>,
    /// Number of tokens the account has in total, which can be more than `results` holds.
    pub count: i64,
}

/// The create answer: the only time the token is ever shown. Sent with `Cache-Control: no-store`.
#[derive(Clone, Serialize, JsonSchema)]
pub struct ApiTokenCreated {
    /// Id of the token, used to revoke it.
    pub id: Uuid,
    /// The label given in the request, trimmed.
    pub name: String,
    /// First 8 characters of the token (`pat_` + 4), to recognise it in a list.
    pub prefix: String,
    /// Permissions the token is limited to, sorted and without duplicates.
    pub scopes: Vec<String>,
    /// When the token was created.
    pub created_at: DateTime<Utc>,
    /// From this instant on the token is refused.
    pub expires_at: DateTime<Utc>,
    /// The secret, `pat_...`. Shown once; store it now. Send it as `Authorization: Bearer <token>`.
    pub token: String,
}

impl std::fmt::Debug for ApiTokenCreated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiTokenCreated")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("prefix", &self.prefix)
            .field("scopes", &self.scopes)
            .field("created_at", &self.created_at)
            .field("expires_at", &self.expires_at)
            .field("token", &"[redacted]")
            .finish()
    }
}

/// Request to create an API token.
#[derive(Clone, Deserialize, JsonSchema)]
pub struct ApiTokenCreate {
    /// 1..=80 characters, to recognise the token later.
    pub name: String,
    /// Permission names; a non-empty subset of the caller's own permissions.
    pub scopes: Vec<String>,
    /// 1..=365, default 90.
    pub expires_in_days: Option<i64>,
    /// Current TOTP code; a code already used (for sign-in too) is refused, wait for the next one.
    pub code: String,
}

impl std::fmt::Debug for ApiTokenCreate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiTokenCreate")
            .field("scopes", &self.scopes)
            .field("expires_in_days", &self.expires_in_days)
            .finish_non_exhaustive()
    }
}

const UID: &str = "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a70";

fn token_example_fields() -> Value {
    json!({"id": UID, "name": "Reports bot", "prefix": "pat_AbCd",
           "scopes": ["orders.view"], "created_at": "2026-12-14T09:00:00Z",
           "last_used_at": null, "expires_at": "2027-03-14T09:00:00Z", "revoked_at": null})
}

pub(crate) fn list_example() -> Value {
    json!({"results": [token_example_fields()], "count": 1})
}

pub(crate) fn created_example() -> Value {
    json!({"id": UID, "name": "Reports bot", "prefix": "pat_AbCd", "scopes": ["orders.view"],
           "created_at": "2026-12-14T09:00:00Z", "expires_at": "2027-03-14T09:00:00Z",
           "token": "pat_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_AbCdE"})
}

// ---- authentication ------------------------------------------------------------------------

/// id, user id, scopes, last used, then the permissions of the owner as `authenticate` selects them.
type AuthRow = (
    Uuid,
    Uuid,
    Vec<String>,
    Option<DateTime<Utc>>,
    Option<bool>,
    Option<bool>,
    Option<Vec<String>>,
);

/// Resolves a `pat_` bearer token. `None` for every failure (unknown, revoked, expired, owner not
/// active, owner no longer staff, nothing left of the scopes): one query, one answer.
pub(crate) async fn authenticate(
    auth: &Auth,
    token: &str,
) -> Result<Option<(TokenInfo, Principal)>, ApiError> {
    // One row per role of the owner, or a single one.
    let rows: Vec<AuthRow> = kit_db::sqlx::query_as(AssertSqlSafe(format!(
        "SELECT t.id, t.user_id, t.scopes, t.last_used_at, r.staff, r.all_perms, r.perms
           FROM auth.api_tokens t JOIN auth.users u ON u.id = t.user_id {ROLES_OF_USER}
          WHERE t.token_hash = $1 AND t.revoked_at IS NULL AND t.expires_at > now()
            AND u.status = 'active'
            AND EXISTS (SELECT 1 FROM auth.staff_credentials c WHERE c.user_id = t.user_id)"
    )))
    .bind(crypto::sha256(token.as_bytes()))
    .fetch_all(auth.db().pool())
    .await
    .map_err(db_err)?;
    let Some((id, user_id, scopes, last_used, ..)) = rows.first().cloned() else {
        return Ok(None);
    };
    // The owner's permissions as of this request, as in a staff session.
    let roles = rows.into_iter().map(|r| (r.4, r.5, r.6));
    let current = joined_permissions(auth, "staff", roles);
    let permissions: BTreeSet<String> = scopes
        .into_iter()
        .filter(|s| current.contains(s) && !auth.not_delegable(s))
        .collect();
    if permissions.is_empty() {
        return Ok(None);
    }
    if last_used.is_none_or(|t| Utc::now() - t > TOUCH_EVERY) {
        // Conditional in SQL too, so concurrent requests write once per minute, not once each.
        kit_db::sqlx::query(
            "UPDATE auth.api_tokens SET last_used_at = now()
              WHERE id = $1 AND (last_used_at IS NULL OR last_used_at < now() - interval '1 minute')",
        )
        .bind(id)
        .execute(auth.db().pool())
        .await
        .map_err(db_err)?;
    }
    Ok(Some((
        TokenInfo { id, user_id },
        Principal {
            user_id: Some(user_id.to_string()),
            permissions,
            // Scopes are the only authority: see `kit_api::Principal::via_token`.
            via_token: true,
        },
    )))
}

/// Whether this token of `user` still works, the account's own state aside.
pub(crate) async fn is_live(
    conn: &mut kit_db::sqlx::PgConnection,
    user: Uuid,
    token: Uuid,
) -> Result<bool, ApiError> {
    kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.api_tokens t
           JOIN auth.staff_credentials c ON c.user_id = t.user_id
          WHERE t.id = $1 AND t.user_id = $2 AND t.revoked_at IS NULL AND t.expires_at > now())",
    )
    .bind(token)
    .bind(user)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_err)
}

/// Revokes every live token of `user` (called with the sessions: block, disable, TOTP reset,
/// "sign out everywhere"). Returns how many.
pub(crate) async fn revoke_all(
    conn: &mut kit_db::sqlx::PgConnection,
    user: Uuid,
) -> Result<u64, ApiError> {
    Ok(kit_db::sqlx::query(
        "UPDATE auth.api_tokens SET revoked_at = now() WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?
    .rows_affected())
}

/// Revokes one token of `user`. `None`: no such token for that user (404); `Some(true)`: revoked
/// now; `Some(false)`: it already was (idempotent).
pub(crate) async fn revoke_one(
    conn: &mut kit_db::sqlx::PgConnection,
    user: Uuid,
    token: Uuid,
) -> Result<Option<bool>, ApiError> {
    let now: Option<Uuid> = kit_db::sqlx::query_scalar(
        "UPDATE auth.api_tokens SET revoked_at = now()
          WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL RETURNING id",
    )
    .bind(token)
    .bind(user)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    if now.is_some() {
        return Ok(Some(true));
    }
    let exists: bool = kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.api_tokens WHERE id = $1 AND user_id = $2)",
    )
    .bind(token)
    .bind(user)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(exists.then_some(false))
}

type Row = (
    Uuid,
    String,
    String,
    Vec<String>,
    DateTime<Utc>,
    Option<DateTime<Utc>>,
    DateTime<Utc>,
    Option<DateTime<Utc>>,
);

/// Explicit columns: the hash can never end up in a response.
pub(crate) async fn list_for(
    conn: &mut kit_db::sqlx::PgConnection,
    user: Uuid,
) -> Result<ApiTokenList, ApiError> {
    let rows: Vec<Row> = kit_db::sqlx::query_as(
        "SELECT id, name, prefix, scopes, created_at, last_used_at, expires_at, revoked_at
           FROM auth.api_tokens WHERE user_id = $1 ORDER BY created_at DESC, id DESC LIMIT 100",
    )
    .bind(user)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let count: i64 =
        kit_db::sqlx::query_scalar("SELECT count(*) FROM auth.api_tokens WHERE user_id = $1")
            .bind(user)
            .fetch_one(&mut *conn)
            .await
            .map_err(db_err)?;
    Ok(ApiTokenList {
        results: rows
            .into_iter()
            .map(|r| ApiToken {
                id: r.0,
                name: r.1,
                prefix: r.2,
                scopes: r.3,
                created_at: r.4,
                last_used_at: r.5,
                expires_at: r.6,
                revoked_at: r.7,
            })
            .collect(),
        count,
    })
}

// ---- self-service handlers -----------------------------------------------------------------

pub(crate) fn bad_name(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        Some("field_required")
    } else if name.chars().count() > 80 {
        Some("field_too_long")
    } else if name.chars().any(char::is_control) {
        Some("field_invalid")
    } else {
        None
    }
}

pub(crate) async fn create<S>(
    State(s): State<S>,
    who: StaffSession,
    JsonBody(body): JsonBody<ApiTokenCreate>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let name = body.name.trim();
    if let Some(code) = bad_name(name) {
        return Err(ApiError::validation().field("name", code));
    }
    let days = body.expires_in_days.unwrap_or(DEFAULT_DAYS);
    if !(1..=MAX_DAYS).contains(&days) {
        return Err(ApiError::validation().field("expires_in_days", "field_invalid"));
    }
    if body.scopes.is_empty() {
        return Err(ApiError::validation().field("scopes", "field_required"));
    }
    if body.scopes.len() > MAX_SCOPES {
        return Err(ApiError::validation().field("scopes", "field_invalid"));
    }
    let scopes: BTreeSet<String> = body.scopes.into_iter().collect();
    let known = &auth.config().known_permissions;
    if scopes.iter().any(|p| !known.contains(p)) {
        return Err(ApiError::validation().field("scopes", "permission_unknown"));
    }
    if scopes.iter().any(|p| auth.not_delegable(p)) {
        return Err(ApiError::validation().field("scopes", "scope_not_delegable"));
    }
    // Anti-escalation: only what the caller holds right now (their session's permissions).
    if !scopes.is_subset(&who.perms) {
        return Err(escalation());
    }
    let scope_list: Vec<String> = scopes.into_iter().collect();

    crate::webauthn::step_up_limit(&auth, who.user).await?;
    let mut tx = auth.db().pool().begin().await.map_err(db_err)?;
    // Serializes creations per account so the cap below cannot be raced past, and refuses a session
    // that a block or "sign out everywhere" ended meanwhile: its token would outlive both.
    crate::session::lock_open(&auth, &mut tx, who.user, who.session).await?;
    crate::webauthn::step_up(&auth, &mut tx, who.user, &body.code).await?;
    let live: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM auth.api_tokens
          WHERE user_id = $1 AND revoked_at IS NULL AND expires_at > now()",
    )
    .bind(who.user)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_err)?;
    if live >= MAX_LIVE {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "token_limit_reached",
            "Too many active API tokens; revoke one first",
        ));
    }
    let token = format!("{TOKEN_PREFIX}{}", crypto::new_token());
    let prefix: String = token.chars().take(8).collect();
    let id = kit_db::new_id();
    // expires_at is computed by the database from the same `now()` as created_at, so the
    // 365-day CHECK can never trip on clock skew between app and database.
    let (created_at, expires_at): (DateTime<Utc>, DateTime<Utc>) = kit_db::sqlx::query_as(
        "INSERT INTO auth.api_tokens (id, user_id, name, token_hash, prefix, scopes, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, now() + make_interval(days => $7))
         RETURNING created_at, expires_at",
    )
    .bind(id)
    .bind(who.user)
    .bind(name)
    .bind(crypto::sha256(token.as_bytes()))
    .bind(&prefix)
    .bind(&scope_list)
    .bind(i32::try_from(days).unwrap_or(i32::MAX))
    .fetch_one(&mut *tx)
    .await
    .map_err(db_err)?;
    // The audit row holds the id and permission names, never the token or its name.
    audit(
        &mut tx,
        who.user,
        "api_token.create",
        "staff",
        who.user,
        json!({"token_id": id, "scopes": scope_list, "expires_in_days": days}),
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    let out = ApiTokenCreated {
        id,
        name: name.to_owned(),
        prefix,
        scopes: scope_list,
        created_at,
        expires_at,
        token,
    };
    Ok((
        StatusCode::CREATED,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(out),
    )
        .into_response())
}

pub(crate) async fn list<S>(
    State(s): State<S>,
    who: StaffSession,
) -> Result<Json<ApiTokenList>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let mut conn = auth.db().pool().acquire().await.map_err(db_err)?;
    Ok(Json(list_for(&mut conn, who.user).await?))
}

pub(crate) async fn revoke<S>(
    State(s): State<S>,
    who: StaffSession,
    Path(id): Path<String>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let id: Uuid = id.parse().map_err(|_| ApiError::not_found())?;
    let mut tx = auth.db().pool().begin().await.map_err(db_err)?;
    // Scoped to the caller's own tokens: someone else's id is a plain 404.
    match revoke_one(&mut tx, who.user, id).await? {
        None => return Err(ApiError::not_found()),
        Some(true) => {
            audit(
                &mut tx,
                who.user,
                "api_token.revoke",
                "staff",
                who.user,
                json!({"token_id": id}),
            )
            .await?;
        }
        Some(false) => {}
    }
    tx.commit().await.map_err(db_err)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn created_debug_redacts_the_token() {
        let c = ApiTokenCreated {
            id: kit_db::new_id(),
            name: "n".into(),
            prefix: "pat_AbCd".into(),
            scopes: vec!["orders.view".into()],
            created_at: Utc::now(),
            expires_at: Utc::now(),
            token: "pat_SECRETSECRETSECRET".into(),
        };
        let shown = format!("{c:?} {c:#?}");
        assert!(!shown.contains("SECRET"));
        assert!(shown.contains("[redacted]"));
    }

    #[test]
    fn names_are_checked() {
        assert_eq!(bad_name(""), Some("field_required"));
        assert_eq!(bad_name(&"x".repeat(81)), Some("field_too_long"));
        assert_eq!(bad_name("a\nb"), Some("field_invalid"));
        assert_eq!(bad_name(&"x".repeat(80)), None);
    }
}
