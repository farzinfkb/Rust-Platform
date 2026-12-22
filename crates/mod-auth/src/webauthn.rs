//! Staff passkeys and security keys as an alternative second factor (AUTH-30, decisions §99).
//!
//! All cryptography is `webauthn-rs`; this file only stores state, binds ceremonies and decides
//! who may do what. Security model, in one place:
//! - A passkey is a **second factor after the password**, never a passwordless login, and only an
//!   alternative to TOTP: TOTP stays mandatory and cannot be removed, so the account always keeps
//!   one factor ([`delete`] still checks it under a row lock).
//! - User verification is required (PIN or biometrics on the authenticator).
//! - Every ceremony state is stored server-side in `auth.webauthn_challenges`: random 256-bit id
//!   (only its SHA-256 is stored), 5 minutes, **deleted when read** whether or not the answer is
//!   good, and bound to who may finish it: a registration to the signed-in staff **session**, a
//!   login to the password-step challenge of that sign-in.
//! - Adding or removing a passkey needs a fresh TOTP code (the step-up; a code step already used
//!   is refused) on top of the staff session, so a hijacked session cannot plant a second factor.
//! - A failed passkey login counts against the same 5 attempts as TOTP on the sign-in challenge,
//!   and every route has a per-IP limit.
//! - Resetting TOTP (panel or CLI) also removes every passkey: the reset is the recovery from a
//!   lost or suspected account, so nothing the old holder registered survives it.
//! - Responses and audit rows carry ids and flags only, never a credential id, a public key or
//!   a nickname.

use axum::{
    Json,
    extract::{FromRef, Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use webauthn_rs::prelude::{
    Passkey, PasskeyAuthentication, PasskeyRegistration, PublicKeyCredential,
    RegisterPublicKeyCredential, Url, Webauthn, WebauthnBuilder,
};

use crate::admin::audit;
use crate::api_tokens::{StaffSession, bad_name};
use crate::staff::CHALLENGE_ATTEMPTS;
use crate::{Auth, crypto, me, ratelimit, session};

const TTL_SECONDS: f64 = 300.0;
const MAX_PASSKEYS: i64 = 10;
type Conn = kit_db::sqlx::PgConnection;

// ---- configuration ----------------------------------------------------------------------------

/// Relying party settings. `origin` is the exact origin of the panel in the browser
/// (`https://host[:port]`, no path); `rp_id` is its registrable domain or the host itself. A
/// credential only works for this pair, so changing either one invalidates every passkey.
#[derive(Debug, Clone)]
pub struct WebauthnConfig {
    pub rp_id: String,
    pub origin: String,
    pub rp_name: String,
}

impl WebauthnConfig {
    pub fn new(rp_id: &str, origin: &str, rp_name: &str) -> Self {
        Self {
            rp_id: rp_id.trim().to_owned(),
            origin: origin.trim().trim_end_matches('/').to_owned(),
            rp_name: rp_name.to_owned(),
        }
    }

    /// Checks the settings without keeping the result (startup validation).
    pub fn validate(&self, production: bool) -> Result<(), String> {
        self.build(production).map(|_| ())
    }

    /// https only; plain http only for localhost and never in production/staging.
    pub(crate) fn build(&self, production: bool) -> Result<Webauthn, String> {
        let url = Url::parse(&self.origin).map_err(|_| "WebAuthn origin is not a URL")?;
        let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1"));
        let scheme_ok = url.scheme() == "https" || (url.scheme() == "http" && local && !production);
        if !scheme_ok || url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
            return Err("WebAuthn origin must be https://host[:port] without a path".into());
        }
        WebauthnBuilder::new(&self.rp_id, &url)
            .map_err(|e| format!("WebAuthn settings are invalid: {e}"))?
            .rp_name(&self.rp_name)
            .build()
            .map_err(|e| format!("WebAuthn settings are invalid: {e}"))
    }
}

fn engine(auth: &Auth) -> Result<&Webauthn, ApiError> {
    auth.0.webauthn.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "webauthn_unavailable",
            "Passkeys are not available",
        )
    })
}

// ---- bodies and views ---------------------------------------------------------------------------

/// A fresh authenticator code: the step-up for adding or removing a passkey.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct PasskeyStepUp {
    /// Current TOTP code; a code already used (for sign-in too) is refused, wait for the next one.
    pub code: String,
}

/// The browser options of a ceremony and the id to send back with its answer.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PasskeyOptions {
    /// Single use, valid 5 minutes.
    pub challenge_id: String,
    /// `PublicKeyCredentialCreationOptions` (registration) or `PublicKeyCredentialRequestOptions`
    /// (login) as `{publicKey: ...}`, in the JSON form of `navigator.credentials.create/get`
    /// (binary fields base64url). Pass it to the browser as is.
    pub options: Value,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct PasskeyRegisterFinish {
    pub challenge_id: String,
    /// Shown in the list; 1 to 80 characters. Free text: never logged or audited.
    pub nickname: String,
    /// The browser's `PublicKeyCredential` from `navigator.credentials.create`, JSON-encoded.
    pub credential: Value,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct PasskeyRename {
    pub nickname: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct StaffPasskeyBegin {
    /// The `challenge` of the password step (`POST /auth/staff/login`).
    pub challenge: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct StaffPasskeyFinish {
    /// The `challenge` of the password step.
    pub challenge: String,
    pub challenge_id: String,
    /// The browser's `PublicKeyCredential` from `navigator.credentials.get`, JSON-encoded.
    pub credential: Value,
}

/// A registered passkey as listed: no credential id, no key material.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PasskeyView {
    pub id: Uuid,
    pub nickname: String,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    /// The authenticator may be synced or backed up (a platform or cloud passkey).
    pub backup_eligible: bool,
    /// It currently is.
    pub backup_state: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PasskeyList {
    pub results: Vec<PasskeyView>,
    pub count: i64,
}

type ViewRow = (
    Uuid,
    String,
    DateTime<Utc>,
    Option<DateTime<Utc>>,
    bool,
    bool,
);

const VIEW_COLUMNS: &str = "id, nickname, created_at, last_used_at, backup_eligible, backup_state";

fn view(
    (id, nickname, created_at, last_used_at, backup_eligible, backup_state): ViewRow,
) -> PasskeyView {
    PasskeyView {
        id,
        nickname,
        created_at,
        last_used_at,
        backup_eligible,
        backup_state,
    }
}

pub(crate) fn view_example() -> Value {
    json!({"id": "0190c0de-0000-7000-8000-000000000001", "nickname": "YubiKey", "created_at": "2026-12-15T09:00:00Z",
           "last_used_at": null, "backup_eligible": false, "backup_state": false})
}

pub(crate) fn list_example() -> Value {
    json!({"results": [view_example()], "count": 1})
}

pub(crate) fn options_example() -> Value {
    json!({"challenge_id": "q3Xv0b2m9L0kH7wQ4yJ8cZpR1sT6uV5nE2aD3fG4hI0", "options": {"publicKey": {}}})
}

// ---- small helpers --------------------------------------------------------------------------------

fn invalid() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "webauthn_invalid",
        "The passkey could not be verified",
    )
}

fn expired() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "webauthn_challenge_expired",
        "The passkey request expired",
    )
}

fn conflict(code: &'static str, message: &'static str) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, code, message)
}

/// Whether the account has a passkey and passkeys are on (shown after the password step).
pub(crate) async fn has_passkeys(auth: &Auth, user: Uuid) -> Result<bool, ApiError> {
    if auth.0.webauthn.is_none() {
        return Ok(false);
    }
    kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.webauthn_credentials WHERE user_id = $1)",
    )
    .bind(user)
    .fetch_one(auth.db().pool())
    .await
    .map_err(session::db_err)
}

/// Removes every passkey and open ceremony of `user` (TOTP reset); returns how many passkeys.
pub(crate) async fn remove_all(conn: &mut Conn, user: Uuid) -> Result<u64, ApiError> {
    let n = kit_db::sqlx::query("DELETE FROM auth.webauthn_credentials WHERE user_id = $1")
        .bind(user)
        .execute(&mut *conn)
        .await
        .map_err(session::db_err)?
        .rows_affected();
    kit_db::sqlx::query("DELETE FROM auth.webauthn_challenges WHERE user_id = $1")
        .bind(user)
        .execute(&mut *conn)
        .await
        .map_err(session::db_err)?;
    Ok(n)
}

/// Counter and backup flags of a credential (the library keeps them private; its serde form is
/// the documented way to persist it). A missing field reads as zero/false, display only.
fn flags(p: &Passkey) -> (i64, bool, bool) {
    let v = serde_json::to_value(p).unwrap_or_default();
    let c = &v["cred"];
    (
        c["counter"].as_i64().unwrap_or(0),
        c["backup_eligible"].as_bool().unwrap_or(false),
        c["backup_state"].as_bool().unwrap_or(false),
    )
}

fn from_json<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, ApiError> {
    serde_json::from_value(v).map_err(|e| {
        tracing::error!(error = %e, "cannot read stored passkey data");
        ApiError::internal()
    })
}

fn to_json<T: Serialize>(v: &T) -> Result<Value, ApiError> {
    serde_json::to_value(v).map_err(|e| {
        tracing::error!(error = %e, "cannot encode passkey data");
        ApiError::internal()
    })
}

/// Stores a ceremony state; returns the id for the client. Replaces an open ceremony of the same
/// binding, so a user holds at most one per purpose and session or sign-in.
async fn store_challenge(
    conn: &mut Conn,
    user: Uuid,
    purpose: &str,
    session_id: Option<Uuid>,
    staff_challenge_hash: Option<Vec<u8>>,
    state: Value,
) -> Result<String, ApiError> {
    let db = session::db_err;
    kit_db::sqlx::query(
        "DELETE FROM auth.webauthn_challenges WHERE expires_at < now()
            OR (user_id = $1 AND purpose = $2)",
    )
    .bind(user)
    .bind(purpose)
    .execute(&mut *conn)
    .await
    .map_err(db)?;
    let token = crypto::new_token();
    kit_db::sqlx::query(
        "INSERT INTO auth.webauthn_challenges
           (token_hash, user_id, purpose, session_id, staff_challenge_hash, state, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, now() + make_interval(secs => $7))",
    )
    .bind(crypto::sha256(token.as_bytes()))
    .bind(user)
    .bind(purpose)
    .bind(session_id)
    .bind(staff_challenge_hash)
    .bind(state)
    .bind(TTL_SECONDS)
    .execute(&mut *conn)
    .await
    .map_err(db)?;
    Ok(token)
}

/// Reads and **deletes** a ceremony state in the caller's transaction. Absent, expired, for
/// another user, another session or another sign-in: all the same 422. `IS NOT DISTINCT FROM`
/// makes the binding exact, null included.
async fn take_challenge(
    conn: &mut Conn,
    id: &str,
    user: Uuid,
    purpose: &str,
    session_id: Option<Uuid>,
    staff_challenge_hash: Option<Vec<u8>>,
) -> Result<Value, ApiError> {
    let row: Option<(Value, DateTime<Utc>)> = kit_db::sqlx::query_as(
        "DELETE FROM auth.webauthn_challenges
          WHERE token_hash = $1 AND user_id = $2 AND purpose = $3
            AND session_id IS NOT DISTINCT FROM $4
            AND staff_challenge_hash IS NOT DISTINCT FROM $5
          RETURNING state, expires_at",
    )
    .bind(crypto::sha256(id.as_bytes()))
    .bind(user)
    .bind(purpose)
    .bind(session_id)
    .bind(staff_challenge_hash)
    .fetch_optional(&mut *conn)
    .await
    .map_err(session::db_err)?;
    match row {
        Some((state, expires_at)) if expires_at > Utc::now() => Ok(state),
        _ => Err(expired()),
    }
}

/// Locks the account's credential row (serializes step-ups, deletes and counter updates) and
/// returns the sealed TOTP secret and the last used step.
async fn lock_credentials(conn: &mut Conn, user: Uuid) -> Result<(Vec<u8>, i64), ApiError> {
    kit_db::sqlx::query_as(
        "SELECT totp_sealed, totp_last_step FROM auth.staff_credentials WHERE user_id = $1 FOR UPDATE",
    )
    .bind(user)
    .fetch_one(&mut *conn)
    .await
    .map_err(session::db_err)
}

/// The step-up: a fresh TOTP code, checked against the locked credential row and marked used.
/// Limited to 10 tries per 15 minutes and account, right or wrong.
async fn verify_code(
    auth: &Auth,
    conn: &mut Conn,
    user: Uuid,
    sealed: &[u8],
    last_step: i64,
    code: &str,
) -> Result<(), ApiError> {
    let secret = crypto::unseal(&auth.config().server_key, sealed).ok_or_else(|| {
        tracing::error!("cannot unseal a TOTP secret (server key changed?)");
        ApiError::internal()
    })?;
    let unix = u64::try_from(Utc::now().timestamp()).unwrap_or(0);
    let code: String = code.chars().filter(char::is_ascii_digit).collect();
    let Some(step) =
        crypto::totp_verify(&secret, &code, unix, u64::try_from(last_step).unwrap_or(0))
    else {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "totp_invalid",
            "Invalid code",
        )
        .field("code", "totp_invalid"));
    };
    kit_db::sqlx::query("UPDATE auth.staff_credentials SET totp_last_step = $2 WHERE user_id = $1")
        .bind(user)
        .bind(i64::try_from(step).unwrap_or(i64::MAX))
        .execute(&mut *conn)
        .await
        .map_err(session::db_err)?;
    Ok(())
}

async fn step_up_limit(auth: &Auth, user: Uuid) -> Result<(), ApiError> {
    ratelimit::hit(auth.db(), &format!("staff-stepup:{user}"), 900, 10).await
}

// ---- registration -------------------------------------------------------------------------------

pub(crate) async fn register_begin<S>(
    State(state): State<S>,
    who: StaffSession,
    JsonBody(body): JsonBody<PasskeyStepUp>,
) -> Result<Json<PasskeyOptions>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let wa = engine(&auth)?;
    step_up_limit(&auth, who.user).await?;
    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    let (sealed, last_step) = lock_credentials(&mut tx, who.user).await?;
    verify_code(&auth, &mut tx, who.user, &sealed, last_step, &body.code).await?;
    let email: String =
        kit_db::sqlx::query_scalar("SELECT email FROM auth.staff_credentials WHERE user_id = $1")
            .bind(who.user)
            .fetch_one(&mut *tx)
            .await
            .map_err(session::db_err)?;
    let existing: Vec<(Vec<u8>,)> = kit_db::sqlx::query_as(
        "SELECT credential_id FROM auth.webauthn_credentials WHERE user_id = $1",
    )
    .bind(who.user)
    .fetch_all(&mut *tx)
    .await
    .map_err(session::db_err)?;
    if i64::try_from(existing.len()).unwrap_or(i64::MAX) >= MAX_PASSKEYS {
        return Err(conflict(
            "passkey_limit",
            "Too many passkeys; remove one first",
        ));
    }
    // Already registered authenticators are excluded so the browser refuses a duplicate.
    let exclude = existing.into_iter().map(|(c,)| c).collect();
    let (ccr, reg) = wa
        .start_passkey_registration(who.user, &email, &email, Some(exclude))
        .map_err(|e| {
            tracing::error!(error = %e, "cannot start a passkey registration");
            ApiError::internal()
        })?;
    let challenge_id = store_challenge(
        &mut tx,
        who.user,
        "register",
        Some(who.session),
        None,
        to_json(&reg)?,
    )
    .await?;
    tx.commit().await.map_err(session::db_err)?;
    Ok(Json(PasskeyOptions {
        challenge_id,
        options: to_json(&ccr)?,
    }))
}

pub(crate) async fn register_finish<S>(
    State(state): State<S>,
    who: StaffSession,
    JsonBody(body): JsonBody<PasskeyRegisterFinish>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let wa = engine(&auth)?;
    let nickname = body.nickname.trim();
    if let Some(code) = bad_name(nickname) {
        return Err(ApiError::validation().field("nickname", code));
    }
    let credential: RegisterPublicKeyCredential =
        serde_json::from_value(body.credential).map_err(|_| invalid())?;
    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    let stored = take_challenge(
        &mut tx,
        &body.challenge_id,
        who.user,
        "register",
        Some(who.session),
        None,
    )
    .await?;
    let reg: PasskeyRegistration = from_json(stored)?;
    let passkey = match wa.finish_passkey_registration(&credential, &reg) {
        Ok(p) => p,
        Err(e) => {
            tracing::debug!(error = %e, "passkey registration refused");
            // The challenge is spent: commit its deletion, then refuse.
            tx.commit().await.map_err(session::db_err)?;
            return Err(invalid());
        }
    };
    // Serializes registrations of one account so the cap cannot be raced past.
    lock_credentials(&mut tx, who.user).await?;
    let count: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM auth.webauthn_credentials WHERE user_id = $1",
    )
    .bind(who.user)
    .fetch_one(&mut *tx)
    .await
    .map_err(session::db_err)?;
    if count >= MAX_PASSKEYS {
        return Err(conflict(
            "passkey_limit",
            "Too many passkeys; remove one first",
        ));
    }
    let (counter, eligible, backed_up) = flags(&passkey);
    let id = kit_db::new_id();
    let inserted: Result<ViewRow, _> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(format!(
        "INSERT INTO auth.webauthn_credentials
           (id, user_id, credential_id, nickname, passkey, sign_count, backup_eligible, backup_state)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING {VIEW_COLUMNS}"
    )))
    .bind(id)
    .bind(who.user)
    .bind(passkey.cred_id().as_ref() as &[u8])
    .bind(nickname)
    .bind(to_json(&passkey)?)
    .bind(counter)
    .bind(eligible)
    .bind(backed_up)
    .fetch_one(&mut *tx)
    .await;
    let row = match inserted {
        Ok(r) => r,
        Err(e) if crate::admin::is_unique_violation(&e) => {
            return Err(conflict(
                "passkey_exists",
                "This authenticator is already registered",
            ));
        }
        Err(e) => return Err(session::db_err(e)),
    };
    audit(
        &mut tx,
        who.user,
        "staff.passkey_register",
        "staff",
        who.user,
        json!({"passkey_id": id}),
    )
    .await?;
    tx.commit().await.map_err(session::db_err)?;
    Ok((StatusCode::CREATED, Json(view(row))).into_response())
}

// ---- own passkeys ---------------------------------------------------------------------------------

pub(crate) async fn list<S>(
    State(state): State<S>,
    who: StaffSession,
) -> Result<Json<PasskeyList>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let rows: Vec<ViewRow> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(format!(
        "SELECT {VIEW_COLUMNS} FROM auth.webauthn_credentials WHERE user_id = $1 ORDER BY created_at, id"
    )))
    .bind(who.user)
    .fetch_all(auth.db().pool())
    .await
    .map_err(session::db_err)?;
    let results: Vec<PasskeyView> = rows.into_iter().map(view).collect();
    Ok(Json(PasskeyList {
        count: i64::try_from(results.len()).unwrap_or(i64::MAX),
        results,
    }))
}

pub(crate) async fn rename<S>(
    State(state): State<S>,
    who: StaffSession,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<PasskeyRename>,
) -> Result<Json<PasskeyView>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let id: Uuid = id.parse().map_err(|_| ApiError::not_found())?;
    let nickname = body.nickname.trim();
    if let Some(code) = bad_name(nickname) {
        return Err(ApiError::validation().field("nickname", code));
    }
    // Scoped to the caller: someone else's id is a plain 404.
    let row: Option<ViewRow> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(format!(
        "UPDATE auth.webauthn_credentials SET nickname = $3 WHERE id = $1 AND user_id = $2
         RETURNING {VIEW_COLUMNS}"
    )))
    .bind(id)
    .bind(who.user)
    .bind(nickname)
    .fetch_optional(auth.db().pool())
    .await
    .map_err(session::db_err)?;
    row.map(|r| Json(view(r))).ok_or_else(ApiError::not_found)
}

pub(crate) async fn delete<S>(
    State(state): State<S>,
    who: StaffSession,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<PasskeyStepUp>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let id: Uuid = id.parse().map_err(|_| ApiError::not_found())?;
    step_up_limit(&auth, who.user).await?;
    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    let (sealed, last_step) = lock_credentials(&mut tx, who.user).await?;
    let own: Option<(Uuid,)> = kit_db::sqlx::query_as(
        "SELECT id FROM auth.webauthn_credentials WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(who.user)
    .fetch_optional(&mut *tx)
    .await
    .map_err(session::db_err)?;
    if own.is_none() {
        return Err(ApiError::not_found());
    }
    // Staff two-factor is mandatory (decisions §8): never remove the last second factor. TOTP
    // counts while its secret exists; the other passkeys count one each.
    let others: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM auth.webauthn_credentials WHERE user_id = $1 AND id <> $2",
    )
    .bind(who.user)
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(session::db_err)?;
    if others + i64::from(!sealed.is_empty()) == 0 {
        return Err(conflict(
            "last_second_factor",
            "This is the last second factor of the account",
        ));
    }
    verify_code(&auth, &mut tx, who.user, &sealed, last_step, &body.code).await?;
    kit_db::sqlx::query("DELETE FROM auth.webauthn_credentials WHERE id = $1 AND user_id = $2")
        .bind(id)
        .bind(who.user)
        .execute(&mut *tx)
        .await
        .map_err(session::db_err)?;
    audit(
        &mut tx,
        who.user,
        "staff.passkey_delete",
        "staff",
        who.user,
        json!({"passkey_id": id}),
    )
    .await?;
    tx.commit().await.map_err(session::db_err)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// ---- sign-in as the second factor ------------------------------------------------------------------

type StaffChallengeRow = (Uuid, i32, DateTime<Utc>);

pub(crate) async fn login_begin<S>(
    State(state): State<S>,
    headers: HeaderMap,
    JsonBody(body): JsonBody<StaffPasskeyBegin>,
) -> Result<Json<PasskeyOptions>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let wa = engine(&auth)?;
    let ip = session::client_ip(&auth, &headers);
    ratelimit::hit(auth.db(), &format!("staff-wa-begin-ip:{ip}"), 3600, 60).await?;
    let challenge_hash = crypto::sha256(body.challenge.as_bytes());
    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    let row: Option<StaffChallengeRow> = kit_db::sqlx::query_as(
        "SELECT user_id, attempts, expires_at FROM auth.staff_challenges WHERE token_hash = $1",
    )
    .bind(&challenge_hash)
    .fetch_optional(&mut *tx)
    .await
    .map_err(session::db_err)?;
    let Some((user, attempts, expires_at)) = row else {
        return Err(sign_in_expired());
    };
    if expires_at <= Utc::now() || attempts >= CHALLENGE_ATTEMPTS {
        return Err(sign_in_expired());
    }
    let stored: Vec<(Value,)> = kit_db::sqlx::query_as(
        "SELECT passkey FROM auth.webauthn_credentials WHERE user_id = $1 ORDER BY created_at, id",
    )
    .bind(user)
    .fetch_all(&mut *tx)
    .await
    .map_err(session::db_err)?;
    if stored.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "passkey_none",
            "This account has no passkey",
        ));
    }
    let passkeys = stored
        .into_iter()
        .map(|(v,)| from_json::<Passkey>(v))
        .collect::<Result<Vec<_>, _>>()?;
    let (rcr, auth_state) = wa.start_passkey_authentication(&passkeys).map_err(|e| {
        tracing::error!(error = %e, "cannot start a passkey sign-in");
        ApiError::internal()
    })?;
    let challenge_id = store_challenge(
        &mut tx,
        user,
        "login",
        None,
        Some(challenge_hash),
        to_json(&auth_state)?,
    )
    .await?;
    tx.commit().await.map_err(session::db_err)?;
    Ok(Json(PasskeyOptions {
        challenge_id,
        options: to_json(&rcr)?,
    }))
}

fn sign_in_expired() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "challenge_expired",
        "Challenge expired",
    )
}

pub(crate) async fn login_finish<S>(
    State(state): State<S>,
    headers: HeaderMap,
    JsonBody(body): JsonBody<StaffPasskeyFinish>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let wa = engine(&auth)?;
    let ip = session::client_ip(&auth, &headers);
    ratelimit::hit(auth.db(), &format!("staff-wa-ip:{ip}"), 3600, 60).await?;
    let credential: PublicKeyCredential =
        serde_json::from_value(body.credential).map_err(|_| invalid())?;
    let challenge_hash = crypto::sha256(body.challenge.as_bytes());

    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    // The password-step challenge is locked first: concurrent answers for one sign-in queue here.
    let row: Option<StaffChallengeRow> = kit_db::sqlx::query_as(
        "SELECT ch.user_id, ch.attempts, ch.expires_at
           FROM auth.staff_challenges ch
           JOIN auth.users u ON u.id = ch.user_id AND u.status = 'active'
          WHERE ch.token_hash = $1 FOR UPDATE OF ch",
    )
    .bind(&challenge_hash)
    .fetch_optional(&mut *tx)
    .await
    .map_err(session::db_err)?;
    let Some((user, attempts, expires_at)) = row else {
        return Err(sign_in_expired());
    };
    if expires_at <= Utc::now() || attempts >= CHALLENGE_ATTEMPTS {
        return Err(sign_in_expired());
    }
    let stored = take_challenge(
        &mut tx,
        &body.challenge_id,
        user,
        "login",
        None,
        Some(challenge_hash.clone()),
    )
    .await?;
    let ceremony: PasskeyAuthentication = from_json(stored)?;

    // Everything from here that is not a server fault is one failure: it spends an attempt of the
    // sign-in (shared with TOTP) and the ceremony is already gone.
    let verified = match wa.finish_passkey_authentication(&credential, &ceremony) {
        Ok(result) => use_credential(&mut tx, user, &result).await?,
        Err(e) => {
            tracing::debug!(error = %e, "passkey sign-in refused");
            None
        }
    };
    let Some(passkey_id) = verified else {
        kit_db::sqlx::query(
            "UPDATE auth.staff_challenges SET attempts = attempts + 1 WHERE token_hash = $1",
        )
        .bind(&challenge_hash)
        .execute(&mut *tx)
        .await
        .map_err(session::db_err)?;
        tx.commit().await.map_err(session::db_err)?;
        return Err(invalid());
    };
    kit_db::sqlx::query("DELETE FROM auth.staff_challenges WHERE token_hash = $1")
        .bind(&challenge_hash)
        .execute(&mut *tx)
        .await
        .map_err(session::db_err)?;
    audit(
        &mut tx,
        user,
        "staff.passkey_use",
        "staff",
        user,
        json!({"passkey_id": passkey_id}),
    )
    .await?;
    tx.commit().await.map_err(session::db_err)?;

    let token = session::create(&auth, user, "staff", &headers).await?;
    let me = me::build_me(&auth, user, "staff").await?;
    Ok((session::session_cookies(&auth, &token), Json(me)).into_response())
}

/// Applies a verified assertion to the stored credential (counter, backup flags, last use) and
/// returns its id; `None` when the credential is no longer this account's (removed meanwhile).
async fn use_credential(
    conn: &mut Conn,
    user: Uuid,
    result: &webauthn_rs::prelude::AuthenticationResult,
) -> Result<Option<Uuid>, ApiError> {
    let row: Option<(Uuid, Value)> = kit_db::sqlx::query_as(
        "SELECT id, passkey FROM auth.webauthn_credentials
          WHERE user_id = $1 AND credential_id = $2 FOR UPDATE",
    )
    .bind(user)
    .bind(result.cred_id().as_ref() as &[u8])
    .fetch_optional(&mut *conn)
    .await
    .map_err(session::db_err)?;
    let Some((id, stored)) = row else {
        return Ok(None);
    };
    let mut passkey: Passkey = from_json(stored)?;
    passkey.update_credential(result);
    let (counter, eligible, backed_up) = flags(&passkey);
    kit_db::sqlx::query(
        "UPDATE auth.webauthn_credentials
            SET passkey = $2, sign_count = $3, backup_eligible = $4, backup_state = $5,
                last_used_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(to_json(&passkey)?)
    .bind(counter)
    .bind(eligible)
    .bind(backed_up)
    .execute(&mut *conn)
    .await
    .map_err(session::db_err)?;
    Ok(Some(id))
}
