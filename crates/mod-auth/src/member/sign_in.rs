//! The password step.

use axum::http::HeaderMap;
use kit_db::{
    Uuid,
    sqlx::{self, PgConnection},
};
use kit_http::ApiError;

use super::{
    MEMBER_DEVICE_COOKIE, MemberAuth, MemberSession, hash_of,
    password::{self, Stored},
    second_step, throttle,
};
use crate::{
    Auth,
    session::{self, db_err},
    staff,
};

/// What a right password leads to.
#[must_use = "without its answer nobody gets in"]
pub enum MemberSignIn {
    /// The member is signed in.
    Session(MemberSession),
    /// The member uses an authenticator: finish with [`MemberAuth::second_step`].
    SecondStep {
        /// Secret that names this sign-in. It goes to the browser that sent the password and to nobody else.
        challenge: String,
        /// Seconds until it is too late for the code.
        expires_in: u32,
    },
}

/// Hides the secrets.
impl std::fmt::Debug for MemberSignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Session(session) => f.debug_tuple("Session").field(session).finish(),
            Self::SecondStep { expires_in, .. } => f
                .debug_struct("SecondStep")
                .field("expires_in", expires_in)
                .finish_non_exhaustive(),
        }
    }
}

/// The account behind an address, as it was before the password was checked.
struct Found {
    user: Uuid,
    version: i64,
    stored: Stored,
}

impl MemberAuth {
    /// Checks an e-mail address and a password. `headers` are those of the browser's request: they carry the client's
    /// address and the cookie of a trusted device.
    ///
    /// An unknown address, a wrong password, and an account that is blocked or has no password give the same answer
    /// after the same work. Do not hold a transaction open during this call: it takes connections of its own.
    ///
    /// # Errors
    /// 422 `credentials_invalid`; 429 `rate_limited` with `Retry-After` after too many wrong passwords and when
    /// the server is busy hashing; 500 when the database fails.
    pub async fn sign_in(
        &self,
        email: &str,
        password: &str,
        headers: &HeaderMap,
    ) -> Result<MemberSignIn, ApiError> {
        let auth = &self.auth;
        let email = crate::normalize_email(email).unwrap_or_default();
        let counted = throttle::reserve(auth, headers, &email).await?;
        let (found, any_imported) = find(auth, &email).await?;
        let stored = found.as_ref().map(|f| &f.stored);
        let right = match password::matches(stored, password, any_imported).await {
            Ok(right) => right,
            Err(busy) => {
                // Nobody looked at the password.
                let mut conn = auth.db().pool().acquire().await.map_err(db_err)?;
                throttle::give_back(&mut conn, &counted, None).await?;
                return Err(busy);
            }
        };
        let Some(found) = found.filter(|_| right) else {
            return Err(staff::invalid());
        };
        let signed_in = finish(auth, &found, &email, headers, &counted).await?;
        if found.stored.imported {
            password::renew(auth, found.user, found.version, password).await;
        }
        Ok(signed_in)
    }
}

/// The account of a confirmed address, and whether there are imported passwords at all.
async fn find(auth: &Auth, email: &str) -> Result<(Option<Found>, bool), ApiError> {
    type Row = (
        bool,
        Option<Uuid>,
        Option<i64>,
        Option<String>,
        Option<bool>,
    );
    let (any_imported, user, version, hash, imported): Row = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM auth.member_passwords WHERE imported),
                p.user_id, p.version, p.password_hash, p.imported
           FROM (SELECT 1) AS one
           LEFT JOIN (auth.identities i JOIN auth.member_passwords p ON p.user_id = i.user_id)
             ON i.kind = 'email' AND i.value = $1 AND i.verified_at IS NOT NULL",
    )
    .bind(email)
    .fetch_one(auth.db().pool())
    .await
    .map_err(db_err)?;
    let found = match (user, version, hash, imported) {
        (Some(user), Some(version), Some(hash), Some(imported)) => Some(Found {
            user,
            version,
            stored: Stored { hash, imported },
        }),
        _ => None,
    };
    Ok((found, any_imported))
}

/// Opens the session or the challenge after a right password.
async fn finish(
    auth: &Auth,
    found: &Found,
    email: &str,
    headers: &HeaderMap,
    counted: &[String],
) -> Result<MemberSignIn, ApiError> {
    let mut tx = auth.db().pool().begin().await.map_err(db_err)?;
    let user = found.user;
    if !lock_active(&mut tx, user).await? {
        return Err(staff::invalid());
    }
    // The check took a while: the password or the address may be another one by now. What changes them locks the
    // account, so this holds until the commit.
    let device = session::cookie(headers, MEMBER_DEVICE_COOKIE).map(hash_of);
    let current: Option<(bool, bool)> = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM auth.member_totp t
                         WHERE t.user_id = p.user_id AND t.confirmed_at IS NOT NULL),
                EXISTS (SELECT 1 FROM auth.member_devices d
                         WHERE d.token_hash = $4 AND d.user_id = p.user_id AND d.expires_at > now())
           FROM auth.member_passwords p JOIN auth.identities i ON i.user_id = p.user_id
          WHERE p.user_id = $1 AND p.version = $2
            AND i.kind = 'email' AND i.value = $3 AND i.verified_at IS NOT NULL",
    )
    .bind(user)
    .bind(found.version)
    .bind(email)
    .bind(device)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?;
    let (uses_codes, trusted) = current.ok_or_else(staff::invalid)?;
    let signed_in = if uses_codes && !trusted {
        second_step::open(&mut tx, user, counted).await?
    } else {
        throttle::give_back(&mut tx, counted, None).await?;
        MemberSignIn::Session(MemberSession::open(auth, &mut tx, user, None, headers).await?)
    };
    tx.commit().await.map_err(db_err)?;
    Ok(signed_in)
}

/// Locks the user row against a change of the account; whether it is active. Read what the lock guards in a later
/// statement: this one still sees the other tables as they were before it waited.
pub(super) async fn lock_active(conn: &mut PgConnection, user: Uuid) -> Result<bool, ApiError> {
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM auth.users WHERE id = $1 FOR SHARE")
            .bind(user)
            .fetch_optional(conn)
            .await
            .map_err(db_err)?;
    Ok(status.as_deref() == Some("active"))
}
