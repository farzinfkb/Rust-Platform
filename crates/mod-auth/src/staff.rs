//! Staff sign-in: e-mail + password (argon2id), then mandatory TOTP.

use argon2::{
    Argon2, PasswordHash, PasswordHasher, PasswordVerifier,
    password_hash::{SaltString, rand_core::OsRng},
};
use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody};
use serde_json::{Value, json};

use crate::{Auth, StaffChallenge, StaffLogin, StaffTotp, crypto, me, ratelimit, session};

/// user_id, attempts, expires_at, sealed TOTP secret, last used step, account is active.
type ChallengeRow = (Uuid, i32, DateTime<Utc>, Vec<u8>, i64, bool);

const MAX_FAILED: i32 = 10;
const LOCK_MINUTES: i32 = 15;
const CHALLENGE_SECONDS: f64 = 300.0;
pub(crate) const CHALLENGE_ATTEMPTS: i32 = 5;

fn invalid() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "credentials_invalid",
        "Invalid credentials",
    )
}

pub(crate) fn hash_password(password: &str) -> Result<String, String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| e.to_string())
}

fn verify_password(hash: &str, password: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|h| {
        Argon2::default()
            .verify_password(password.as_bytes(), &h)
            .is_ok()
    })
}

/// Hash compared against when the e-mail is unknown, so timing does not reveal accounts.
fn dummy_hash() -> &'static str {
    static H: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    H.get_or_init(|| hash_password("not-a-real-password").unwrap_or_default())
}

/// The per-address sign-in throttle bucket (the emergency CLI clears it by e-mail).
pub(crate) fn email_throttle_key(email: &str) -> String {
    let sub: String = crypto::sha256(email.as_bytes())
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("staff-email:{sub}")
}

pub(crate) async fn login<S>(
    State(state): State<S>,
    headers: HeaderMap,
    JsonBody(body): JsonBody<StaffLogin>,
) -> Result<Json<StaffChallenge>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let email = crate::normalize_email(&body.email).unwrap_or_default();
    let ip = session::client_ip(&auth, &headers);
    ratelimit::hit(auth.db(), &format!("staff-ip:{ip}"), 3600, 30).await?;
    ratelimit::hit(auth.db(), &email_throttle_key(&email), 900, 10).await?;

    let row: Option<(Uuid, String, Option<DateTime<Utc>>, String)> = kit_db::sqlx::query_as(
        "SELECT c.user_id, c.password_hash, c.locked_until, u.status FROM auth.staff_credentials c
         JOIN auth.users u ON u.id = c.user_id WHERE c.email = $1",
    )
    .bind(&email)
    .fetch_optional(auth.db().pool())
    .await
    .map_err(session::db_err)?;

    let password = body.password;
    if password.len() > MAX_PASSWORD_BYTES {
        // No stored password is this long; do not spend a hash on it.
        return Err(invalid());
    }
    let Some((user_id, hash, locked_until, status)) = row else {
        let _ = tokio::task::spawn_blocking(move || verify_password(dummy_hash(), &password)).await;
        return Err(invalid());
    };
    let ok = tokio::task::spawn_blocking(move || verify_password(&hash, &password))
        .await
        .unwrap_or(false);
    let locked = locked_until.is_some_and(|t| t > Utc::now());
    if !ok || locked || status != "active" {
        if !ok {
            kit_db::sqlx::query(
                // An expired lock starts a fresh count: one typo must not lock the account again.
                "UPDATE auth.staff_credentials SET
                   failed_count = CASE WHEN locked_until <= now() THEN 1 ELSE failed_count + 1 END,
                   locked_until = CASE WHEN locked_until <= now() THEN NULL
                                       WHEN failed_count + 1 >= $2 THEN now() + make_interval(mins => $3)
                                       ELSE locked_until END,
                   updated_at = now()
                 WHERE user_id = $1",
            )
            .bind(user_id)
            .bind(MAX_FAILED)
            .bind(LOCK_MINUTES)
            .execute(auth.db().pool())
            .await
            .map_err(session::db_err)?;
        }
        return Err(invalid());
    }
    kit_db::sqlx::query("UPDATE auth.staff_credentials SET failed_count = 0, locked_until = NULL WHERE user_id = $1")
        .bind(user_id)
        .execute(auth.db().pool())
        .await
        .map_err(session::db_err)?;
    let token = crypto::new_token();
    kit_db::sqlx::query(
        "INSERT INTO auth.staff_challenges (token_hash, user_id, expires_at)
         VALUES ($1, $2, now() + make_interval(secs => $3))",
    )
    .bind(crypto::sha256(token.as_bytes()))
    .bind(user_id)
    .bind(CHALLENGE_SECONDS)
    .execute(auth.db().pool())
    .await
    .map_err(session::db_err)?;
    Ok(Json(StaffChallenge {
        totp_required: true,
        challenge: token,
        webauthn_available: crate::webauthn::has_passkeys(&auth, user_id).await?,
    }))
}

pub(crate) async fn totp<S>(
    State(state): State<S>,
    headers: HeaderMap,
    JsonBody(body): JsonBody<StaffTotp>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let ip = session::client_ip(&auth, &headers);
    ratelimit::hit(auth.db(), &format!("staff-totp-ip:{ip}"), 3600, 60).await?;
    let expired = || {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "challenge_expired",
            "Challenge expired",
        )
    };
    let challenge_hash = crypto::sha256(body.challenge.as_bytes());

    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    let row: Option<ChallengeRow> = kit_db::sqlx::query_as(
        "SELECT ch.user_id, ch.attempts, ch.expires_at, c.totp_sealed, c.totp_last_step,
                u.status = 'active'
         FROM auth.staff_challenges ch JOIN auth.staff_credentials c ON c.user_id = ch.user_id
         JOIN auth.users u ON u.id = ch.user_id
         WHERE ch.token_hash = $1 FOR UPDATE OF ch, c",
    )
    .bind(&challenge_hash)
    .fetch_optional(&mut *tx)
    .await
    .map_err(session::db_err)?;
    let Some((user_id, attempts, expires_at, sealed, last_step, active)) = row else {
        return Err(expired());
    };
    // The account may have been blocked since the password step.
    if !active || expires_at <= Utc::now() || attempts >= CHALLENGE_ATTEMPTS {
        return Err(expired());
    }
    let secret = crypto::unseal(&auth.config().server_key, &sealed).ok_or_else(|| {
        tracing::error!("cannot unseal a TOTP secret (server key changed?)");
        ApiError::internal()
    })?;
    let unix = u64::try_from(Utc::now().timestamp()).unwrap_or(0);
    let code: String = body.code.chars().filter(char::is_ascii_digit).collect();
    let Some(step) =
        crypto::totp_verify(&secret, &code, unix, u64::try_from(last_step).unwrap_or(0))
    else {
        kit_db::sqlx::query(
            "UPDATE auth.staff_challenges SET attempts = attempts + 1 WHERE token_hash = $1",
        )
        .bind(&challenge_hash)
        .execute(&mut *tx)
        .await
        .map_err(session::db_err)?;
        tx.commit().await.map_err(session::db_err)?;
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "totp_invalid",
            "Invalid code",
        )
        .field("code", "totp_invalid"));
    };
    kit_db::sqlx::query("UPDATE auth.staff_credentials SET totp_last_step = $2 WHERE user_id = $1")
        .bind(user_id)
        .bind(i64::try_from(step).unwrap_or(i64::MAX))
        .execute(&mut *tx)
        .await
        .map_err(session::db_err)?;
    kit_db::sqlx::query("DELETE FROM auth.staff_challenges WHERE token_hash = $1")
        .bind(&challenge_hash)
        .execute(&mut *tx)
        .await
        .map_err(session::db_err)?;
    tx.commit().await.map_err(session::db_err)?;

    let token = session::create(&auth, user_id, "staff", &headers).await?;
    let me = me::build_me(&auth, user_id, "staff").await?;
    Ok((session::session_cookies(&auth, &token), Json(me)).into_response())
}

/// Result of [`create_staff`]: show `otpauth_uri` once (QR) to the new staff member. `Debug`
/// hides it (it holds the TOTP secret).
pub struct StaffCreated {
    pub user_id: Uuid,
    pub otpauth_uri: String,
}

impl std::fmt::Debug for StaffCreated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaffCreated")
            .field("user_id", &self.user_id)
            .finish_non_exhaustive()
    }
}

/// Longest accepted password: bounds the work one sign-in request can cause.
const MAX_PASSWORD_BYTES: usize = 1024;
/// The one password rule for staff accounts (CLI and admin API).
pub(crate) const MIN_PASSWORD_CHARS: usize = 12;

pub(crate) fn password_acceptable(password: &str) -> bool {
    password.len() <= MAX_PASSWORD_BYTES && password.chars().count() >= MIN_PASSWORD_CHARS
}

/// Why [`insert_staff`] refused.
#[derive(Debug)]
pub(crate) enum CreateError {
    Email,
    Password,
    UnknownRole(String),
    EmailTaken,
    Db(String),
}

impl CreateError {
    fn text(self) -> String {
        match self {
            CreateError::Email => "invalid e-mail".into(),
            CreateError::Password => {
                format!(
                    "password must have at least {MIN_PASSWORD_CHARS} characters and at most \
                     {MAX_PASSWORD_BYTES} bytes"
                )
            }
            CreateError::UnknownRole(r) => format!("unknown role {r}"),
            CreateError::EmailTaken => "e-mail is already in use".into(),
            CreateError::Db(e) => e,
        }
    }
}

fn db_text(e: kit_db::sqlx::Error) -> CreateError {
    match e.as_database_error().and_then(|d| d.code()).as_deref() {
        Some("23505") => CreateError::EmailTaken,
        _ => CreateError::Db(e.to_string()),
    }
}

/// A fresh TOTP secret: the sealed form to store and the `otpauth://` URI to show once.
pub(crate) fn new_totp(auth: &Auth, email: &str) -> (Vec<u8>, String) {
    let secret = crypto::random_bytes::<20>();
    let sealed = crypto::seal(&auth.config().server_key, &secret);
    let enc = |s: &str| -> String {
        s.bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b"-._~@".contains(&b) {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect()
    };
    let issuer = enc(&auth.config().branding.name);
    let uri = format!(
        "otpauth://totp/{issuer}:{}?secret={}&issuer={issuer}&algorithm=SHA1&digits=6&period=30",
        enc(email),
        crypto::base32(&secret)
    );
    (sealed, uri)
}

/// Inserts user + e-mail identity + credentials + roles inside the caller's transaction.
/// The caller commits. Roles are looked up by name; an unknown one fails the whole insert.
pub(crate) async fn insert_staff(
    auth: &Auth,
    conn: &mut kit_db::sqlx::PgConnection,
    email: &str,
    display_name: Option<&str>,
    password: &str,
    roles: &[&str],
) -> Result<StaffCreated, CreateError> {
    let email = crate::normalize_email(email).ok_or(CreateError::Email)?;
    if !password_acceptable(password) {
        return Err(CreateError::Password);
    }
    let hash = {
        let p = password.to_string();
        tokio::task::spawn_blocking(move || hash_password(&p))
            .await
            .map_err(|e| CreateError::Db(e.to_string()))?
            .map_err(CreateError::Db)?
    };
    let (sealed, otpauth_uri) = new_totp(auth, &email);
    let user_id = kit_db::new_id();
    kit_db::sqlx::query("INSERT INTO auth.users (id, display_name) VALUES ($1, $2)")
        .bind(user_id)
        .bind(display_name)
        .execute(&mut *conn)
        .await
        .map_err(db_text)?;
    kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value, verified_at) VALUES ($1, $2, 'email', $3, now())",
    )
    .bind(kit_db::new_id())
    .bind(user_id)
    .bind(&email)
    .execute(&mut *conn)
    .await
    .map_err(db_text)?;
    kit_db::sqlx::query(
        "INSERT INTO auth.staff_credentials (user_id, email, password_hash, totp_sealed) VALUES ($1, $2, $3, $4)",
    )
    .bind(user_id)
    .bind(&email)
    .bind(hash)
    .bind(sealed)
    .execute(&mut *conn)
    .await
    .map_err(db_text)?;
    for role in roles {
        let n = kit_db::sqlx::query(
            "INSERT INTO auth.user_roles (user_id, role_id) SELECT $1, id FROM auth.roles WHERE name = $2",
        )
        .bind(user_id)
        .bind(*role)
        .execute(&mut *conn)
        .await
        .map_err(db_text)?;
        if n.rows_affected() == 0 {
            return Err(CreateError::UnknownRole((*role).to_string()));
        }
    }
    Ok(StaffCreated {
        user_id,
        otpauth_uri,
    })
}

/// Creates a staff account with password + TOTP and the given roles (CLI use, audited with actor
/// `cli`; the admin API
/// goes through `insert_staff` in its own transaction so it can audit and check permissions).
pub async fn create_staff(
    auth: &Auth,
    email: &str,
    password: &str,
    roles: &[&str],
) -> Result<StaffCreated, String> {
    let mut tx = auth.db().pool().begin().await.map_err(|e| e.to_string())?;
    let created = insert_staff(auth, &mut tx, email, None, password, roles)
        .await
        .map_err(CreateError::text)?;
    crate::emergency::audit_cli(
        &mut tx,
        "staff.create",
        created.user_id,
        json!({"roles": roles}),
    )
    .await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(created)
}

pub(crate) fn challenge_example() -> Value {
    json!({"totp_required": true, "challenge": "q3Xv0b2m9L0kH7wQ4yJ8cZpR1sT6uV5nE2aD3fG4hI0", "webauthn_available": false})
}
