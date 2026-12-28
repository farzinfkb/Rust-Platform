//! Staff sign-in: e-mail + password (argon2id), then a mandatory second factor (TOTP here, a
//! passkey in `webauthn`). `staff_code` takes a code by e-mail in place of the password, and
//! `staff_first_factor` lets the host check something else, or open the session itself when it was
//! allowed to.
//!
//! What slows guessing down, and whom it can lock out:
//! - Passwords: [`EMAIL_NET_LIMIT`] tries per e-mail and network, and a far higher ceiling per
//!   e-mail over all networks ([`EMAIL_LIMIT`]). A wrong password needs no secret, so a tight
//!   limit on the e-mail alone would let anyone keep an account out; the ceiling takes many
//!   networks to reach. There is no other account lock for wrong passwords.
//! - Second factors: [`FACTOR_LIMIT`] failures per account over all sign-ins, networks and factors.
//!   Only somebody who passed the first step can add to that count.

use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_db::{
    Uuid,
    sqlx::{Connection, PgConnection},
};
use kit_http::{ApiError, JsonBody};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::{Arc, LazyLock};
use tokio::sync::Semaphore;

use crate::staff_first_factor::{OPEN_LIMIT, OPEN_WINDOW, open_key};
use crate::{Auth, StaffChallenge, StaffLogin, StaffTotp, crypto, me, ratelimit, session};

/// user_id, attempts, expires_at, sealed TOTP secret, last used step, account is active, method of the host.
type ChallengeRow = (Uuid, i32, DateTime<Utc>, Vec<u8>, i64, bool, Option<String>);

/// Window of the two password limits, seconds.
const EMAIL_WINDOW: i64 = 900;
/// Password tries per e-mail and network in a window.
const EMAIL_NET_LIMIT: i64 = 10;
/// Password tries per e-mail in a window, whatever the network.
const EMAIL_LIMIT: i64 = 100;
/// Window of the second-factor limit.
const FACTOR_WINDOW: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
/// Failed second factors of an account in a window. A code is one of a million and three are
/// accepted at a time, so even a year of trying stays near a 2 % chance. A sign-in that succeeds does
/// not clear the count: the owner's own sign-ins would hand out new tries.
const FACTOR_LIMIT: u32 = 20;
/// Outbox event kind enqueued when a staff account reaches its limit of failed second factors: its
/// sign-ins answer 429 for up to a day, and somebody may know the password. Payload `{user_id}`. Once per
/// lock, in the transaction that counts the failure; when the queue fails, the lock holds and only the
/// log tells of it. The host tells the owner of the account or the
/// administrators; `emergency::unlock_staff` or "Enable" in the panel lifts the lock.
pub const SECOND_FACTOR_LOCKED: &str = "auth.second_factor_locked";
const CHALLENGE_SECONDS: f64 = 300.0;
const CHALLENGE_ATTEMPTS: i32 = 5;

pub(crate) fn invalid() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "credentials_invalid",
        "Invalid credentials",
    )
}

pub(crate) fn hash_password(password: &str) -> Result<String, String> {
    // The salt is made inside: 16 random bytes of the operating system.
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|h| h.to_string())
        .map_err(|e| e.to_string())
}

/// Longest wait for a free hashing slot, seconds; also what the 429 tells the client to wait.
const HASH_WAIT: u64 = 5;

/// Checks or hashes one password on a blocking thread, as many at a time as there are processor cores. A
/// check takes 19 MiB, or 32 MiB for an imported hash, and a full core, and anyone may start one: without a limit a burst of sign-ins
/// takes the memory and the blocking threads of the whole process. 429 when no slot frees in time.
pub(crate) async fn hashing<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiError> {
    static SLOTS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
        let cores = std::thread::available_parallelism().map_or(2, usize::from);
        Arc::new(Semaphore::new(cores))
    });
    run_in_slot(&SLOTS, std::time::Duration::from_secs(HASH_WAIT), work).await
}

/// [`hash_password`] in one of the slots of [`hashing`]. Call it before opening a transaction.
pub(crate) async fn hash_in_slot(password: &str) -> Result<String, ApiError> {
    let password = password.to_owned();
    hashing(move || hash_password(&password))
        .await?
        .map_err(|e| {
            tracing::error!(error = %e, "password hashing failed");
            ApiError::internal()
        })
}

async fn run_in_slot<T: Send + 'static>(
    slots: &Arc<Semaphore>,
    wait: std::time::Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiError> {
    let slot = tokio::time::timeout(wait, slots.clone().acquire_owned())
        .await
        .map_err(|_| ratelimit::limited(HASH_WAIT))?
        .map_err(|_| ApiError::internal())?;
    // The slot moves along: a client that hangs up does not free it before the work is done.
    let done = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        work()
    });
    done.await.map_err(|_| ApiError::internal())
}

pub(crate) fn verify_password(hash: &str, password: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|h| {
        Argon2::default()
            .verify_password(password.as_bytes(), &h)
            .is_ok()
    })
}

/// Hash compared against when the e-mail is unknown, so timing does not reveal accounts.
pub(crate) fn dummy_hash() -> &'static str {
    static H: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    H.get_or_init(|| hash_password("not-a-real-password").unwrap_or_default())
}

/// Compares a password with the stored hash in one of the slots of [`hashing`].
pub(crate) async fn password_matches(hash: String, password: String) -> Result<bool, ApiError> {
    if password.len() > MAX_PASSWORD_BYTES {
        // No stored password is this long; do not spend a hash on it.
        return Ok(false);
    }
    hashing(move || {
        // Made on the first sign-in of the process whether or not the account exists, so that
        // request does not tell either.
        let _ = dummy_hash();
        verify_password(&hash, &password)
    })
    .await
}

/// Counts a wrong password of `user`, for operators. `locked_until` is no longer set here, only honoured and
/// cleared once it has passed.
pub(crate) async fn count_wrong_password(auth: &Auth, user: Uuid) -> Result<(), ApiError> {
    kit_db::sqlx::query(
        "UPDATE auth.staff_credentials SET
           failed_count = CASE WHEN locked_until <= now() THEN 1
                               ELSE LEAST(failed_count, 1000000) + 1 END,
           locked_until = CASE WHEN locked_until <= now() THEN NULL ELSE locked_until END,
           updated_at = now()
         WHERE user_id = $1",
    )
    .bind(user)
    .execute(auth.db().pool())
    .await
    .map_err(session::db_err)?;
    Ok(())
}

/// The sign-in throttle bucket of an e-mail; the one of a network adds `:` and the network's tag.
fn email_throttle_key(auth: &Auth, email: &str) -> String {
    let key = &auth.config().server_key;
    let tag = crypto::keyed_tag(key, &[b"rate-staff-email", email.as_bytes()]);
    format!("staff-email:{tag}")
}

fn factor_key(user: Uuid) -> String {
    format!("staff-2fa:{user}")
}

/// Refuses with 429 when the account has too many failed second factors.
pub(crate) async fn refuse_spent_factors(
    conn: &mut PgConnection,
    user: Uuid,
) -> Result<(), ApiError> {
    match ratelimit::spent(conn, &factor_key(user), FACTOR_WINDOW, FACTOR_LIMIT).await? {
        Some(left) => {
            tracing::warn!(user_id = %user, "too many failed second factors: the first may be known");
            Err(ratelimit::limited(left))
        }
        None => Ok(()),
    }
}

const CLEAR_THROTTLE: &str = "DELETE FROM auth.rate_limits
      WHERE key COLLATE \"C\" IN ($1, $2, $3)
         OR (key COLLATE \"C\" > $1 || ':' AND key COLLATE \"C\" < $1 || ';')";

/// Clears the password limits of an address that a staff account no longer has.
pub(crate) async fn clear_email_throttle(
    auth: &Auth,
    conn: &mut PgConnection,
    email: &str,
) -> Result<(), kit_db::sqlx::Error> {
    clear_keys(conn, &email_throttle_key(auth, email)).await
}

/// Deletes the counter `key` and those whose key goes on after it with `:`.
pub(crate) async fn clear_keys(
    conn: &mut PgConnection,
    key: &str,
) -> Result<(), kit_db::sqlx::Error> {
    kit_db::sqlx::query(CLEAR_THROTTLE)
        .bind(key)
        .bind(key)
        .bind(key)
        .execute(conn)
        .await
        .map(|_| ())
}

/// Clears every sign-in limit of a staff account (recovery by an operator); whether there was one.
pub(crate) async fn clear_throttle(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
    email: &str,
) -> Result<bool, kit_db::sqlx::Error> {
    // `;` follows `:`, so the range holds every key that starts with `$1:`, and an index serves it.
    kit_db::sqlx::query(CLEAR_THROTTLE)
        .bind(email_throttle_key(auth, email))
        .bind(factor_key(user))
        .bind(open_key(user))
        .execute(conn)
        .await
        .map(|r| r.rows_affected() > 0)
}

/// [`clear_throttle`] and the timed lock of older versions, for the panel; whether sign-in had
/// counted against the account.
pub(crate) async fn unlock(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
) -> Result<bool, ApiError> {
    let (email, locked): (String, bool) = kit_db::sqlx::query_as(
        "SELECT email, COALESCE(locked_until > now(), false) FROM auth.staff_credentials
          WHERE user_id = $1 FOR UPDATE",
    )
    .bind(user)
    .fetch_one(&mut *conn)
    .await
    .map_err(session::db_err)?;
    kit_db::sqlx::query(
        "UPDATE auth.staff_credentials SET failed_count = 0, locked_until = NULL WHERE user_id = $1",
    )
    .bind(user)
    .execute(&mut *conn)
    .await
    .map_err(session::db_err)?;
    let throttled = clear_throttle(auth, conn, user, &email)
        .await
        .map_err(session::db_err)?;
    Ok(locked || throttled)
}

/// The staff accounts among `staff` (id, e-mail) that a limit over all networks refuses now: too
/// many failed second factors, too many wrong passwords, or too many sign-ins opened by a code or the host.
pub(crate) async fn refused(
    auth: &Auth,
    staff: &[(Uuid, &str)],
) -> Result<HashSet<Uuid>, ApiError> {
    let emails: Vec<String> = staff
        .iter()
        .map(|(_, email)| email_throttle_key(auth, email))
        .collect();
    let factors: Vec<String> = staff.iter().map(|(id, _)| factor_key(*id)).collect();
    let opened: Vec<String> = staff.iter().map(|(id, _)| open_key(*id)).collect();
    let ids: Vec<Uuid> = kit_db::sqlx::query_scalar(
        "SELECT s.id FROM unnest($1::uuid[], $2::text[], $3::text[], $8::text[])
                AS s (id, email_key, factor_key, open_key)
          WHERE EXISTS (SELECT 1 FROM auth.rate_limits r WHERE r.key = s.email_key AND r.count >= $4
                           AND r.window_start > now() - $5 * interval '1 second')
             OR EXISTS (SELECT 1 FROM auth.rate_limits r WHERE r.key = s.factor_key AND r.count >= $6
                           AND r.window_start > now() - $7 * interval '1 second')
             OR EXISTS (SELECT 1 FROM auth.rate_limits r WHERE r.key = s.open_key AND r.count >= $9
                           AND r.window_start > now() - $10 * interval '1 second')",
    )
    .bind(staff.iter().map(|(id, _)| *id).collect::<Vec<_>>())
    .bind(emails)
    .bind(factors)
    .bind(EMAIL_LIMIT)
    .bind(EMAIL_WINDOW)
    .bind(i64::from(FACTOR_LIMIT))
    .bind(i64::try_from(FACTOR_WINDOW.as_secs()).unwrap_or(i64::MAX))
    .bind(opened)
    .bind(i64::from(OPEN_LIMIT))
    .bind(i64::try_from(OPEN_WINDOW.as_secs()).unwrap_or(i64::MAX))
    .fetch_all(auth.db().pool())
    .await
    .map_err(session::db_err)?;
    Ok(ids.into_iter().collect())
}

/// A sign-in that passed the first step and waits for its second factor.
pub(crate) struct PendingSignIn {
    pub user: Uuid,
    pub sealed: Vec<u8>,
    pub last_step: i64,
    challenge_hash: Vec<u8>,
    /// How the host checked the first factor; `None` after a password or a code by e-mail.
    method: Option<String>,
}

/// Finds the sign-in behind `challenge` and locks it: the user row first (as blocking does, so the
/// two cannot deadlock), then the challenge and the credentials. The credentials' lock makes the
/// attempts on one account queue, so the failure count cannot be raced past.
///
/// 422 `challenge_expired` for an unknown, used up or expired challenge and for an account that was
/// blocked meanwhile; 429 when the account has too many failed second factors.
pub(crate) async fn lock_sign_in(
    conn: &mut PgConnection,
    challenge: &str,
) -> Result<PendingSignIn, ApiError> {
    let challenge_hash = crypto::sha256(challenge.as_bytes());
    let row: Option<ChallengeRow> = kit_db::sqlx::query_as(
        "SELECT ch.user_id, ch.attempts, ch.expires_at, c.totp_sealed, c.totp_last_step,
                u.status = 'active', ch.method
         FROM auth.staff_challenges ch JOIN auth.staff_credentials c ON c.user_id = ch.user_id
         JOIN auth.users u ON u.id = ch.user_id
         WHERE ch.token_hash = $1 FOR SHARE OF u FOR UPDATE OF ch, c",
    )
    .bind(&challenge_hash)
    .fetch_optional(&mut *conn)
    .await
    .map_err(session::db_err)?;
    let Some((user, attempts, expires_at, sealed, last_step, active, method)) = row else {
        return Err(challenge_expired());
    };
    if !active || expires_at <= Utc::now() || attempts >= CHALLENGE_ATTEMPTS {
        return Err(challenge_expired());
    }
    refuse_spent_factors(conn, user).await?;
    Ok(PendingSignIn {
        user,
        sealed,
        last_step,
        challenge_hash,
        method,
    })
}

/// Stores a sign-in of `user` that waits for its second factor. The caller has checked the first one and
/// holds the locks on the user and the credentials.
pub(crate) async fn open_challenge(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
    method: Option<&str>,
) -> Result<StaffChallenge, ApiError> {
    let token = crypto::new_token();
    kit_db::sqlx::query(
        "INSERT INTO auth.staff_challenges (token_hash, user_id, expires_at, method)
         VALUES ($1, $2, now() + make_interval(secs => $3), $4)",
    )
    .bind(crypto::sha256(token.as_bytes()))
    .bind(user)
    .bind(CHALLENGE_SECONDS)
    .bind(method)
    .execute(&mut *conn)
    .await
    .map_err(session::db_err)?;
    Ok(StaffChallenge {
        totp_required: true,
        challenge: token,
        webauthn_available: crate::webauthn::has_passkeys(auth, conn, user).await?,
    })
}

fn challenge_expired() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "challenge_expired",
        "Challenge expired",
    )
}

impl PendingSignIn {
    /// Counts a failed second factor against this sign-in and against the account. The caller
    /// commits, then refuses.
    pub(crate) async fn failed(&self, conn: &mut PgConnection) -> Result<(), ApiError> {
        kit_db::sqlx::query(
            "UPDATE auth.staff_challenges SET attempts = attempts + 1 WHERE token_hash = $1",
        )
        .bind(&self.challenge_hash)
        .execute(&mut *conn)
        .await
        .map_err(session::db_err)?;
        let hit = kit_db::ratelimit::hit(
            conn,
            ratelimit::TABLE,
            &factor_key(self.user),
            FACTOR_WINDOW,
            FACTOR_LIMIT,
        )
        .await
        .map_err(session::db_err)?;
        // `lock_sign_in` lets nobody past the limit, so exactly one failure reaches it.
        if hit.count == FACTOR_LIMIT {
            queue_aside(conn, SECOND_FACTOR_LOCKED, self.user).await;
        }
        Ok(())
    }

    /// Spends the sign-in and opens the staff session on the same transaction; returns the raw
    /// session token.
    pub(crate) async fn succeed(
        self,
        conn: &mut PgConnection,
        auth: &Auth,
        headers: &HeaderMap,
    ) -> Result<String, ApiError> {
        kit_db::sqlx::query("DELETE FROM auth.staff_challenges WHERE token_hash = $1")
            .bind(&self.challenge_hash)
            .execute(&mut *conn)
            .await
            .map_err(session::db_err)?;
        let method = self.method.as_deref();
        session::create_by(conn, auth, self.user, "staff", method, headers).await
    }
}

/// Queues the event `kind` about an account, payload `{user_id}`. In a savepoint: a queue that fails must
/// take back neither a counted failure, or its limit would never be reached, nor the recovery of an account.
pub(crate) async fn queue_aside(conn: &mut PgConnection, kind: &'static str, user: Uuid) {
    let queued = async {
        let mut savepoint = conn.begin().await?;
        let job = kit_jobs::Job::new(kind, json!({"user_id": user}));
        kit_jobs::enqueue(&mut *savepoint, job).await?;
        savepoint.commit().await
    };
    if let Err(e) = queued.await {
        tracing::error!(error = %kit_db::Redacted(&e), user_id = %user, kind, "cannot queue an event of an account");
    }
}

/// Checks a TOTP code against the locked credentials of `user` and marks its step used. `false`
/// for a wrong or already used code. A secret in the older sealed form is sealed again on success.
pub(crate) async fn check_totp(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
    sealed: &[u8],
    last_step: i64,
    code: &str,
) -> Result<bool, ApiError> {
    let key = &auth.config().server_key;
    let totp = crypto::open_totp(key, user, sealed).ok_or_else(|| {
        tracing::error!(user_id = %user, "cannot unseal a TOTP secret (server key changed?)");
        ApiError::internal()
    })?;
    let unix = u64::try_from(Utc::now().timestamp()).unwrap_or(0);
    let last_step = u64::try_from(last_step).unwrap_or(0);
    let code = crate::otp::normalize_digits(code);
    let Some(step) = crypto::totp_verify(&totp.secret, &code, unix, last_step) else {
        return Ok(false);
    };
    let resealed = if totp.outdated {
        Some(crypto::seal_totp(key, user, &totp.secret).map_err(|e| {
            tracing::error!(error = %e, "cannot seal a TOTP secret");
            ApiError::internal()
        })?)
    } else {
        None
    };
    kit_db::sqlx::query(
        "UPDATE auth.staff_credentials
            SET totp_last_step = $2, totp_sealed = COALESCE($3, totp_sealed) WHERE user_id = $1",
    )
    .bind(user)
    .bind(i64::try_from(step).unwrap_or(i64::MAX))
    .bind(resealed)
    .execute(&mut *conn)
    .await
    .map_err(session::db_err)?;
    Ok(true)
}

pub(crate) fn totp_invalid() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "totp_invalid",
        "Invalid code",
    )
    .field("code", "totp_invalid")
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
    // Whatever the e-mail: every try costs a password hash.
    ratelimit::hit_client(&auth, &headers, "staff", 3600, 30).await?;
    let by_email = email_throttle_key(&auth, &email);
    let network = ratelimit::network_tag(&auth, &headers);
    // The narrow bucket first: what it refuses does not count towards the ceiling.
    ratelimit::hit(
        auth.db(),
        &format!("{by_email}:{network}"),
        EMAIL_WINDOW,
        EMAIL_NET_LIMIT,
    )
    .await?;
    let known = {
        let mut conn = auth.db().pool().acquire().await.map_err(session::db_err)?;
        ratelimit::known_network(&auth, &mut conn, &headers, "email", &email).await?
    };
    if !known {
        ratelimit::hit(auth.db(), &by_email, EMAIL_WINDOW, EMAIL_LIMIT).await?;
    }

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
        return Err(invalid());
    }
    let Some((user_id, hash, locked_until, status)) = row else {
        hashing(move || verify_password(dummy_hash(), &password)).await?;
        // As much writing as a wrong password of a real account costs, so the time does not tell.
        ratelimit::hit(
            auth.db(),
            &format!("{by_email}:unknown"),
            EMAIL_WINDOW,
            i64::from(u32::MAX),
        )
        .await?;
        return Err(invalid());
    };
    let ok = password_matches(hash.clone(), password).await?;
    let locked = locked_until.is_some_and(|t| t > Utc::now());
    if !ok || locked || status != "active" {
        if !ok {
            count_wrong_password(&auth, user_id).await?;
        }
        return Err(invalid());
    }
    // The hash took a while: the password or the e-mail may have been replaced or the account blocked
    // since, and each ends the open sign-ins. Checked again under the lock, so this one is among them.
    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    let current: Option<bool> = kit_db::sqlx::query_scalar(
        "SELECT u.status = 'active' AND c.password_hash = $2 AND c.email = $3
           FROM auth.users u JOIN auth.staff_credentials c ON c.user_id = u.id
          WHERE u.id = $1 FOR SHARE OF u FOR UPDATE OF c",
    )
    .bind(user_id)
    .bind(&hash)
    .bind(&email)
    .fetch_optional(&mut *tx)
    .await
    .map_err(session::db_err)?;
    if current != Some(true) {
        return Err(invalid());
    }
    kit_db::sqlx::query(
        "UPDATE auth.staff_credentials SET failed_count = 0, locked_until = NULL WHERE user_id = $1",
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await
    .map_err(session::db_err)?;
    let challenge = open_challenge(&auth, &mut tx, user_id, None).await?;
    tx.commit().await.map_err(session::db_err)?;
    Ok(Json(challenge))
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
    ratelimit::hit_client(&auth, &headers, "staff-totp", 3600, 60).await?;
    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    let pending = lock_sign_in(&mut tx, &body.challenge).await?;
    let user_id = pending.user;
    let good = check_totp(
        &auth,
        &mut tx,
        user_id,
        &pending.sealed,
        pending.last_step,
        &body.code,
    )
    .await?;
    if !good {
        pending.failed(&mut tx).await?;
        tx.commit().await.map_err(session::db_err)?;
        return Err(totp_invalid());
    }
    let token = pending.succeed(&mut tx, &auth, &headers).await?;
    let me = me::read(&auth, &mut tx, user_id, "staff").await?;
    tx.commit().await.map_err(session::db_err)?;
    let me = me.with_avatar(&auth).await;
    Ok((session::session_cookies(&auth, &token, "staff"), Json(me)).into_response())
}

/// Result of [`create_staff`]: show `otpauth_uri` once (QR) to the new staff member. `Debug`
/// hides it (it holds the TOTP secret).
pub struct StaffCreated {
    /// Id of the new account.
    pub user_id: Uuid,
    /// Authenticator enrolment URI. It contains the TOTP secret: never log or store it.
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
pub(crate) const MAX_PASSWORD_BYTES: usize = 1024;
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
    pub(crate) fn text(self) -> String {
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
    if kit_db::is_unique_violation(&e) {
        CreateError::EmailTaken
    } else {
        CreateError::Db(kit_db::Redacted(&e).to_string())
    }
}

/// A fresh TOTP secret for `user`: the sealed form to store and the `otpauth://` URI to show once.
pub(crate) fn new_totp(
    auth: &Auth,
    user: Uuid,
    email: &str,
) -> Result<(Vec<u8>, String), kit_crypto::CryptoError> {
    let secret = crypto::random_bytes::<20>();
    let sealed = crypto::seal_totp(&auth.config().server_key, user, &secret)?;
    let uri = otpauth_uri(&auth.config().branding.name, email, &secret);
    Ok((sealed, uri))
}

/// The address an authenticator app reads from a QR code.
pub(crate) fn otpauth_uri(issuer: &str, account: &str, secret: &[u8]) -> String {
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
    let issuer = enc(issuer);
    format!(
        "otpauth://totp/{issuer}:{}?secret={}&issuer={issuer}&algorithm=SHA1&digits=6&period=30",
        enc(account),
        crypto::base32(secret)
    )
}

/// Inserts user + e-mail identity + credentials + roles inside the caller's transaction.
/// The caller commits, and has checked the password ([`password_acceptable`]) and hashed it before
/// the transaction. Roles are looked up by name; an unknown one fails the whole insert.
pub(crate) async fn insert_staff(
    auth: &Auth,
    conn: &mut kit_db::sqlx::PgConnection,
    email: &str,
    display_name: Option<&str>,
    password_hash: &str,
    roles: &[&str],
) -> Result<StaffCreated, CreateError> {
    let email = crate::normalize_email(email).ok_or(CreateError::Email)?;
    let user_id = kit_db::new_id();
    let (sealed, otpauth_uri) =
        new_totp(auth, user_id, &email).map_err(|e| CreateError::Db(e.to_string()))?;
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
    .bind(password_hash)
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
/// `cli`; the admin API goes through `insert_staff` in its own transaction so it can audit and check
/// permissions).
///
/// # Errors
/// An invalid or taken e-mail, a password that is too short or too long, an unknown role, or a
/// database error; no account is created then.
pub async fn create_staff(
    auth: &Auth,
    email: &str,
    password: &str,
    roles: &[&str],
) -> Result<StaffCreated, String> {
    if !password_acceptable(password) {
        return Err(CreateError::Password.text());
    }
    let hash = hash_in_slot(password).await.map_err(|e| e.message)?;
    let mut tx = auth
        .db()
        .pool()
        .begin()
        .await
        .map_err(|e| kit_db::Redacted(&e).to_string())?;
    // First, as in every admin write: the panel may be creating the same account.
    crate::admin::lock_owner_roles(&mut tx)
        .await
        .map_err(|e| e.message)?;
    let created = insert_staff(auth, &mut tx, email, None, &hash, roles)
        .await
        .map_err(CreateError::text)?;
    crate::emergency::audit_cli(
        &mut tx,
        "staff.create",
        created.user_id,
        json!({"roles": roles}),
    )
    .await?;
    tx.commit()
        .await
        .map_err(|e| kit_db::Redacted(&e).to_string())?;
    Ok(created)
}

pub(crate) fn challenge_example() -> Value {
    json!({"totp_required": true, "challenge": "q3Xv0b2m9L0kH7wQ4yJ8cZpR1sT6uV5nE2aD3fG4hI0", "webauthn_available": false})
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, reason = "a failed test should panic")]
    use super::*;

    /// Made by argon2 0.5.3: the passwords stored before an upgrade of the library must go on working,
    /// and a new hash must be as expensive as an old one.
    #[test]
    fn hashes_of_earlier_versions_still_verify() {
        const OLD: &str = "$argon2id$v=19$m=19456,t=2,p=1$MDEyMzQ1Njc4OWFiY2RlZg$mu7ZUDTFP24a06NPM09UlxkAYgHj+/vb3XsggC+bZ/s";
        assert!(verify_password(OLD, "correct horse رمز"));
        assert!(!verify_password(OLD, "correct horse"));
        let new = hash_password("correct horse رمز").expect("hash");
        let cost = |hash: &str| hash.split('$').take(4).collect::<Vec<_>>().join("$");
        assert_eq!(cost(&new), cost(OLD));
        assert_ne!(
            new,
            hash_password("correct horse رمز").expect("hash"),
            "a salt of its own"
        );
        assert!(verify_password(&new, "correct horse رمز"));
    }

    #[tokio::test]
    async fn password_checks_wait_for_a_slot_and_give_up() {
        let slots = Arc::new(Semaphore::new(1));
        let wait = std::time::Duration::from_millis(50);
        let (release, held) = std::sync::mpsc::channel::<()>();
        let first = tokio::spawn({
            let slots = slots.clone();
            async move { run_in_slot(&slots, wait, move || held.recv().is_ok()).await }
        });
        while slots.available_permits() > 0 {
            tokio::task::yield_now().await;
        }
        let refused = run_in_slot(&slots, wait, || true).await.expect_err("full");
        assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
        // A caller that hangs up does not free the slot while its check still runs.
        first.abort();
        let _ = first.await;
        assert_eq!(slots.available_permits(), 0);
        release.send(()).expect("still running");
        let long = std::time::Duration::from_secs(20);
        assert!(run_in_slot(&slots, long, || true).await.expect("free"));
    }

    #[tokio::test]
    async fn lifting_the_limits_reads_only_the_keys_of_the_account() {
        let t = kit_db::testing::TestDb::new(&[&crate::MIGRATIONS]).await;
        let pool = t.db().pool();
        for sql in [
            "INSERT INTO auth.rate_limits (key, window_start, count)
             SELECT 'staff-email:' || md5(n::text) || ':' || n % 7, now(), 1
               FROM generate_series(1, 20000) n",
            "INSERT INTO auth.rate_limits (key, window_start, count) VALUES
               ('a', now(), 1), ('a:', now(), 1), ('a:net', now(), 1), ('a:\u{e9}', now(), 1),
               ('ab', now(), 1), ('a;', now(), 1), ('f', now(), 1), ('o', now(), 1)",
            "ANALYZE auth.rate_limits",
        ] {
            kit_db::sqlx::query(sql).execute(pool).await.expect("rows");
        }
        let mut tx = pool.begin().await.expect("tx");
        kit_db::sqlx::query("SET LOCAL plan_cache_mode = force_generic_plan")
            .execute(&mut *tx)
            .await
            .expect("setting");
        let explain = format!("EXPLAIN {CLEAR_THROTTLE}");
        let plan: Vec<String> = kit_db::sqlx::query_scalar(kit_db::sqlx::AssertSqlSafe(explain))
            .bind("a")
            .bind("f")
            .bind("o")
            .fetch_all(&mut *tx)
            .await
            .expect("plan");
        let plan = plan.join("\n");
        assert!(plan.contains("rate_limits_prefix"), "{plan}");
        assert!(!plan.contains("Seq Scan"), "{plan}");
        kit_db::sqlx::query(CLEAR_THROTTLE)
            .bind("a")
            .bind("f")
            .bind("o")
            .execute(&mut *tx)
            .await
            .expect("delete");
        let left: Vec<String> = kit_db::sqlx::query_scalar(
            "SELECT key FROM auth.rate_limits WHERE length(key) < 9 ORDER BY key COLLATE \"C\"",
        )
        .fetch_all(&mut *tx)
        .await
        .expect("left");
        // `a:` alone is no key of ours.
        assert_eq!(left, ["a:", "a;", "ab"]);
        drop(tx);
        t.cleanup().await;
    }
}
