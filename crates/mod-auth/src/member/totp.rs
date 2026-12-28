//! The authenticator of a member and its backup codes.

use axum::http::StatusCode;
use chrono::Utc;
use kit_db::{
    Uuid,
    sqlx::{self, PgConnection},
};
use kit_http::ApiError;

use super::{MemberAuth, customer, end_open, forget_devices};
use crate::{
    Auth, SessionInfo, crypto, ratelimit,
    session::{self, db_err},
    staff,
};

/// Backup codes a member gets at a time.
const CODES: usize = 10;
/// Letters and digits of one of them.
const CODE_LENGTH: usize = 10;
/// Longest TOTP secret that is taken over from another system, bytes.
const MAX_SECRET: usize = 128;
/// First codes of a new authenticator, right or wrong: in 15 minutes, and in a day.
const CONFIRM_LIMITS: [(&str, i64, i64); 2] = [
    ("member-totp-confirm", 900, 10),
    ("member-totp-confirm-day", 86_400, 30),
];

/// An authenticator that waits for its first code. Show it once; it is the secret.
pub struct MemberTotpEnrolment {
    /// `otpauth://` address for the QR code.
    pub otpauth_uri: String,
    /// The secret in Base32, for typing it into the app.
    pub secret: String,
}

/// Hides the secret.
impl std::fmt::Debug for MemberTotpEnrolment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemberTotpEnrolment")
            .finish_non_exhaustive()
    }
}

/// New backup codes, `xxxxx-xxxxx` each. Show them once: only their hashes are kept.
pub struct BackupCodes(Vec<String>);

impl BackupCodes {
    /// The codes, to be shown to the member.
    pub fn into_codes(self) -> Vec<String> {
        self.0
    }
}

/// Hides the codes.
impl std::fmt::Debug for BackupCodes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("BackupCodes").finish_non_exhaustive()
    }
}

/// Whether a member uses an authenticator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct MemberTotpStatus {
    /// The password step is followed by a code.
    pub enabled: bool,
    /// Backup codes that are not used yet.
    pub backup_codes_left: i64,
}

impl MemberAuth {
    /// Makes a new authenticator secret for the member behind `session`. Nothing asks for it before
    /// [`confirm_totp`](Self::confirm_totp); calling this again before that replaces it.
    ///
    /// Do not hold a transaction open during this call: it takes connections of its own.
    ///
    /// # Errors
    /// Those of [`confirm_password`](Self::confirm_password); 409 `totp_enabled` when there is a confirmed one, which
    /// has to be turned off first; 500 when the database fails.
    pub async fn begin_totp(
        &self,
        session: &SessionInfo,
        password: &str,
    ) -> Result<MemberTotpEnrolment, ApiError> {
        self.confirm_password(session, password).await?;
        let user = session.user_id;
        let secret = crypto::random_bytes::<20>();
        let sealed = seal(&self.auth, user, &secret)?;
        let mut tx = self.auth.db().pool().begin().await.map_err(db_err)?;
        session::lock_open(&self.auth, &mut tx, user, session.id).await?;
        let stored = sqlx::query(
            "INSERT INTO auth.member_totp AS t (user_id, secret_sealed) VALUES ($1, $2)
             ON CONFLICT (user_id) DO UPDATE SET secret_sealed = EXCLUDED.secret_sealed, last_step = 0,
               created_at = now() WHERE t.confirmed_at IS NULL",
        )
        .bind(user)
        .bind(sealed)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected();
        if stored == 0 {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "totp_enabled",
                "Two-factor sign-in is already on",
            ));
        }
        let email: Option<String> = sqlx::query_scalar(
            "SELECT value FROM auth.identities WHERE user_id = $1 AND kind = 'email' LIMIT 1",
        )
        .bind(user)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        let issuer = &self.auth.config().branding.name;
        Ok(MemberTotpEnrolment {
            otpauth_uri: staff::otpauth_uri(issuer, email.as_deref().unwrap_or("account"), &secret),
            secret: crypto::base32(&secret),
        })
    }

    /// Turns the authenticator on once the member has typed its first code, and returns the backup codes.
    ///
    /// # Errors
    /// 422 `totp_invalid` for a wrong code and when no secret waits for one, 401 `not_authenticated` for a session that
    /// has ended, 403 `customer_session_required` for one of a staff account, 429 after 10 tries in 15 minutes or 30 in
    /// a day, 500 when the database fails.
    pub async fn confirm_totp(
        &self,
        session: &SessionInfo,
        code: &str,
    ) -> Result<BackupCodes, ApiError> {
        customer(session)?;
        let user = session.user_id;
        for (name, window, limit) in CONFIRM_LIMITS {
            ratelimit::hit(self.auth.db(), &format!("{name}:{user}"), window, limit).await?;
        }
        let mut tx = self.auth.db().pool().begin().await.map_err(db_err)?;
        session::lock_open(&self.auth, &mut tx, user, session.id).await?;
        let sealed: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT secret_sealed FROM auth.member_totp WHERE user_id = $1 AND confirmed_at IS NULL",
        )
        .bind(user)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let sealed = sealed.ok_or_else(staff::totp_invalid)?;
        if !check(&self.auth, &mut tx, user, &sealed, 0, code).await? {
            return Err(staff::totp_invalid());
        }
        sqlx::query("UPDATE auth.member_totp SET confirmed_at = now() WHERE user_id = $1")
            .bind(user)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        let codes = replace_codes(&self.auth, &mut tx, user).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(codes)
    }

    /// Turns the authenticator of the member behind `session` off, with its backup codes and trusted devices. Whether
    /// there was one.
    ///
    /// Do not hold a transaction open during this call: it takes connections of its own.
    ///
    /// # Errors
    /// Those of [`confirm_password`](Self::confirm_password).
    pub async fn disable_totp(
        &self,
        session: &SessionInfo,
        password: &str,
    ) -> Result<bool, ApiError> {
        self.confirm_password(session, password).await?;
        let user = session.user_id;
        let mut tx = self.auth.db().pool().begin().await.map_err(db_err)?;
        session::lock_open(&self.auth, &mut tx, user, session.id).await?;
        let removed = remove(&mut tx, user).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(removed)
    }

    /// Replaces the backup codes of the member behind `session`; the old ones stop working.
    ///
    /// Do not hold a transaction open during this call: it takes connections of its own.
    ///
    /// # Errors
    /// Those of [`confirm_password`](Self::confirm_password), and 404 when the member uses no authenticator.
    pub async fn new_backup_codes(
        &self,
        session: &SessionInfo,
        password: &str,
    ) -> Result<BackupCodes, ApiError> {
        self.confirm_password(session, password).await?;
        let user = session.user_id;
        let mut tx = self.auth.db().pool().begin().await.map_err(db_err)?;
        session::lock_open(&self.auth, &mut tx, user, session.id).await?;
        if !self.totp_status(&mut tx, user).await?.enabled {
            return Err(ApiError::not_found());
        }
        let codes = replace_codes(&self.auth, &mut tx, user).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(codes)
    }

    /// Whether `user` has an authenticator, for the settings page.
    ///
    /// # Errors
    /// 500 when the database fails.
    pub async fn totp_status(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<MemberTotpStatus, ApiError> {
        let (enabled, backup_codes_left): (bool, i64) = sqlx::query_as(
            "SELECT EXISTS (SELECT 1 FROM auth.member_totp WHERE user_id = $1 AND confirmed_at IS NOT NULL),
                    (SELECT count(*) FROM auth.member_backup_codes WHERE user_id = $1)",
        )
        .bind(user)
        .fetch_one(conn)
        .await
        .map_err(db_err)?;
        Ok(MemberTotpStatus {
            enabled,
            backup_codes_left,
        })
    }

    /// Takes over the confirmed authenticator of an account that comes from another system: the raw secret and
    /// the backup codes in clear, which are hashed here. It replaces what the account has.
    ///
    /// # Errors
    /// 422 for a secret below 10 or above 128 bytes, and for a backup code with fewer than 8 letters and digits; 404
    /// for an account that does not exist or is not active; 500 when the database fails.
    pub async fn import_totp(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        secret: &[u8],
        backup_codes: &[String],
    ) -> Result<(), ApiError> {
        if !(10..=MAX_SECRET).contains(&secret.len()) {
            return Err(ApiError::validation().field("secret", "totp_invalid"));
        }
        if backup_codes.iter().any(|c| significant(c).len() < 8) {
            return Err(ApiError::validation().field("backup_codes", "backup_code_invalid"));
        }
        if crate::deletion::lock_user(conn, user).await? != "active" {
            return Err(ApiError::not_found());
        }
        remove(conn, user).await?;
        sqlx::query(
            "INSERT INTO auth.member_totp (user_id, secret_sealed, confirmed_at) VALUES ($1, $2, now())",
        )
        .bind(user)
        .bind(seal(&self.auth, user, secret)?)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
        store_codes(&self.auth, conn, user, backup_codes).await
    }
}

/// Checks a code against the locked authenticator of `user` and marks its step used. `false` for a wrong or
/// used one.
pub(super) async fn check(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
    sealed: &[u8],
    last_step: i64,
    code: &str,
) -> Result<bool, ApiError> {
    let secret =
        crypto::open_member_totp(&auth.config().server_key, user, sealed).ok_or_else(|| {
            tracing::error!(user_id = %user, "cannot unseal a TOTP secret (server key changed?)");
            ApiError::internal()
        })?;
    let unix = u64::try_from(Utc::now().timestamp()).unwrap_or(0);
    let last_step = u64::try_from(last_step).unwrap_or(0);
    let code = crate::otp::normalize_digits(code);
    let Some(step) = crypto::totp_verify(&secret, &code, unix, last_step) else {
        return Ok(false);
    };
    sqlx::query("UPDATE auth.member_totp SET last_step = $2 WHERE user_id = $1")
        .bind(user)
        .bind(i64::try_from(step).unwrap_or(i64::MAX))
        .execute(conn)
        .await
        .map_err(db_err)?;
    Ok(true)
}

/// Spends one of the backup codes of `user`; whether there was such a one.
pub(super) async fn use_backup_code(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
    code: &str,
) -> Result<bool, ApiError> {
    let spent =
        sqlx::query("DELETE FROM auth.member_backup_codes WHERE user_id = $1 AND code_hash = $2")
            .bind(user)
            .bind(code_hash(auth, user, code))
            .execute(conn)
            .await
            .map_err(db_err)?
            .rows_affected();
    Ok(spent > 0)
}

/// Removes the authenticator, the backup codes and what they opened. The caller holds the lock on the user row.
pub(super) async fn remove(conn: &mut PgConnection, user: Uuid) -> Result<bool, ApiError> {
    let removed: bool = sqlx::query_scalar(
        "WITH codes AS (DELETE FROM auth.member_backup_codes WHERE user_id = $1),
              gone AS (DELETE FROM auth.member_totp WHERE user_id = $1 RETURNING confirmed_at)
         SELECT EXISTS (SELECT 1 FROM gone WHERE confirmed_at IS NOT NULL)",
    )
    .bind(user)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_err)?;
    forget_devices(conn, user).await?;
    end_open(conn, user).await?;
    Ok(removed)
}

fn seal(auth: &Auth, user: Uuid, secret: &[u8]) -> Result<Vec<u8>, ApiError> {
    crypto::seal_member_totp(&auth.config().server_key, user, secret).map_err(|e| {
        tracing::error!(error = %e, "cannot seal a TOTP secret");
        ApiError::internal()
    })
}

async fn replace_codes(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
) -> Result<BackupCodes, ApiError> {
    sqlx::query("DELETE FROM auth.member_backup_codes WHERE user_id = $1")
        .bind(user)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    let codes: Vec<String> = std::iter::repeat_with(new_code).take(CODES).collect();
    store_codes(auth, conn, user, &codes).await?;
    Ok(BackupCodes(codes))
}

async fn store_codes(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
    codes: &[String],
) -> Result<(), ApiError> {
    let hashes: Vec<Vec<u8>> = codes.iter().map(|c| code_hash(auth, user, c)).collect();
    sqlx::query(
        "INSERT INTO auth.member_backup_codes (user_id, code_hash)
         SELECT $1, h FROM unnest($2::bytea[]) AS h ON CONFLICT DO NOTHING",
    )
    .bind(user)
    .bind(hashes)
    .execute(conn)
    .await
    .map(|_| ())
    .map_err(db_err)
}

/// What counts of a backup code: not the dash, and no spaces.
fn significant(code: &str) -> String {
    code.chars().filter(char::is_ascii_alphanumeric).collect()
}

/// Keyed, so the database alone reveals nothing.
fn code_hash(auth: &Auth, user: Uuid, code: &str) -> Vec<u8> {
    let code = significant(code);
    let parts: [&[u8]; 3] = [b"member-backup-code", user.as_bytes(), code.as_bytes()];
    crypto::keyed_hash(&auth.config().server_key, &parts)
}

/// A random code of 59 bits.
fn new_code() -> String {
    const LETTERS: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut code = String::with_capacity(CODE_LENGTH + 1);
    while code.len() < CODE_LENGTH + 1 {
        if code.len() == CODE_LENGTH / 2 {
            code.push('-');
        }
        // Above the last multiple of 62 some letters would come more often.
        let byte = usize::from(crypto::random_bytes::<1>()[0]);
        if byte < 248 {
            code.push(char::from(LETTERS[byte % 62]));
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backup_code_is_two_groups_of_five() {
        let code = new_code();
        let (a, b) = code.split_once('-').expect("a dash");
        for part in [a, b] {
            assert!(part.len() == 5 && part.bytes().all(|c| c.is_ascii_alphanumeric()));
        }
        assert_ne!(code, new_code());
    }
}
