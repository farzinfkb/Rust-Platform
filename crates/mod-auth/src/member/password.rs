//! The hash of a member's password.

use std::fmt::Write as _;

use kit_db::{
    Uuid,
    sqlx::{self, PgConnection},
};
use kit_http::ApiError;
use unicode_normalization::UnicodeNormalization;

use crate::{
    Auth, crypto,
    session::db_err,
    staff::{self, MAX_PASSWORD_BYTES},
};

/// Characters of a password after normalisation.
const LENGTH: std::ops::RangeInclusive<usize> = 8..=128;

/// Hash of a member's password, made before the transaction that stores it.
#[derive(Clone)]
pub struct MemberPassword {
    hash: String,
    imported: bool,
}

/// Hides the hash.
impl std::fmt::Debug for MemberPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemberPassword")
            .field("imported", &self.imported)
            .finish_non_exhaustive()
    }
}

impl MemberPassword {
    /// Whether it is a hash of another system.
    pub(super) fn imported(&self) -> bool {
        self.imported
    }

    /// Hashes `password` with argon2id. Unicode is normalised first (NFKC), so the same characters typed on another
    /// keyboard are the same password. Do not hold a transaction open during this call: it may wait for a free core.
    ///
    /// # Errors
    /// 422 with the field code `password_length` below 8 or above 128 characters; 429 when the server is busy
    /// hashing; 500 when hashing fails.
    pub async fn new(password: &str) -> Result<Self, ApiError> {
        check_length(password)?;
        let hash = staff::hash_in_slot(&normalized(password)).await?;
        Ok(Self {
            hash,
            imported: false,
        })
    }

    /// Takes over a hash of another system: `<salt>:<key>`, the salt as 32 and the key as 128 hexadecimal digits. The
    /// key is scrypt with N = 16384, r = 16, p = 1 over the password in NFKC; the salt is the text of its digits and
    /// not the bytes they stand for. `None` for anything else. The next sign-in replaces it with an argon2id hash.
    pub fn from_scrypt_hex(stored: &str) -> Option<Self> {
        let (salt, key) = stored.split_once(':')?;
        let hex =
            |text: &str, len| text.len() == len && text.bytes().all(|b| b.is_ascii_hexdigit());
        (hex(salt, 32) && hex(key, 128)).then(|| Self {
            // The digits of the salt are part of the hash as they are; those of the key are compared.
            hash: format!("{salt}:{}", key.to_ascii_lowercase()),
            imported: true,
        })
    }

    pub(super) async fn store(&self, conn: &mut PgConnection, user: Uuid) -> Result<(), ApiError> {
        sqlx::query(
            "INSERT INTO auth.member_passwords (user_id, password_hash, imported) VALUES ($1, $2, $3)
             ON CONFLICT (user_id) DO UPDATE SET password_hash = EXCLUDED.password_hash,
               imported = EXCLUDED.imported, version = member_passwords.version + 1, updated_at = now()",
        )
        .bind(user)
        .bind(&self.hash)
        .bind(self.imported)
        .execute(conn)
        .await
        .map(|_| ())
        .map_err(db_err)
    }
}

/// Refuses a new password that is too short or too long.
pub(super) fn check_length(password: &str) -> Result<(), ApiError> {
    if password.len() <= MAX_PASSWORD_BYTES && LENGTH.contains(&password.nfkc().count()) {
        Ok(())
    } else {
        Err(ApiError::validation().field("password", "password_length"))
    }
}

fn normalized(password: &str) -> String {
    password.nfkc().collect()
}

/// A stored password.
pub(super) struct Stored {
    pub hash: String,
    pub imported: bool,
}

pub(super) async fn of_user(auth: &Auth, user: Uuid) -> Result<Option<Stored>, ApiError> {
    let row: Option<(String, bool)> = sqlx::query_as(
        "SELECT p.password_hash, p.imported FROM auth.member_passwords p WHERE p.user_id = $1",
    )
    .bind(user)
    .fetch_optional(auth.db().pool())
    .await
    .map_err(db_err)?;
    Ok(row.map(|(hash, imported)| Stored { hash, imported }))
}

/// Whether `password` is the stored one; `false` without one, after the same work.
///
/// While some hashes are `imported`, `both` has every check do the work of either kind. Otherwise the time would
/// tell an address with an imported hash from one that nobody has.
pub(super) async fn matches(
    stored: Option<&Stored>,
    password: &str,
    both: bool,
) -> Result<bool, ApiError> {
    if password.len() > MAX_PASSWORD_BYTES {
        return Ok(false);
    }
    let password = normalized(password);
    let (own, imported) = match stored {
        Some(s) if s.imported => (None, Some(s.hash.clone())),
        Some(s) => (Some(s.hash.clone()), None),
        None => (None, None),
    };
    staff::hashing(move || {
        let mut right = false;
        if imported.is_none() || both {
            let hash = own.as_deref().unwrap_or(staff::dummy_hash());
            right |= staff::verify_password(hash, &password) && own.is_some();
        }
        if imported.is_some() || both {
            let hash = imported.as_deref().unwrap_or(NOBODY);
            right |= scrypt_matches(hash, &password) && imported.is_some();
        }
        right
    })
    .await
}

/// Stands in for a missing hash. No password has it.
const NOBODY: &str = "00000000000000000000000000000000:";

/// Compares with a hash as [`MemberPassword::from_scrypt_hex`] describes it.
fn scrypt_matches(stored: &str, password: &str) -> bool {
    let Some((salt, key)) = stored.split_once(':') else {
        return false;
    };
    let mut made = [0u8; 64];
    let done = scrypt::Params::new(14, 16, 1)
        .is_ok_and(|p| scrypt::scrypt(password.as_bytes(), salt.as_bytes(), &p, &mut made).is_ok());
    let mut hex = String::with_capacity(128);
    for b in made {
        // Writing to a String cannot fail.
        let _ = write!(hex, "{b:02x}");
    }
    done && crypto::ct_eq(hex.as_bytes(), key.as_bytes())
}

/// Puts an argon2id hash in the place of an imported one, unless the password has changed since. A failure is
/// only logged: the sign-in it belongs to is complete, and the next one tries again.
pub(super) async fn renew(auth: &Auth, user: Uuid, version: i64, password: &str) {
    let hash = match staff::hash_in_slot(&normalized(password)).await {
        Ok(hash) => hash,
        Err(e) => {
            tracing::warn!(user_id = %user, code = e.code, "an imported password hash was not replaced");
            return;
        }
    };
    let stored = sqlx::query(
        "UPDATE auth.member_passwords SET password_hash = $3, imported = false, updated_at = now()
          WHERE user_id = $1 AND version = $2 AND imported",
    )
    .bind(user)
    .bind(version)
    .bind(hash)
    .execute(auth.db().pool())
    .await;
    if let Err(e) = stored {
        tracing::warn!(user_id = %user, error = %kit_db::Redacted(&e), "an imported password hash was not replaced");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_imported_hash_has_one_shape() {
        let (salt, key) = ("ab".repeat(16), "cd".repeat(64));
        assert!(MemberPassword::from_scrypt_hex(&format!("{salt}:{key}")).is_some());
        for bad in [
            String::new(),
            salt.clone(),
            format!("{salt}:"),
            format!("{salt}:{key}0"),
            format!("{salt}0:{key}"),
            format!("{salt}:{}", "xy".repeat(64)),
            format!("{salt}:{key}:{key}"),
        ] {
            assert!(MemberPassword::from_scrypt_hex(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_password_has_8_to_128_characters_after_normalisation() {
        for good in ["12345678", &"x".repeat(128), "رمز عبور", &"é".repeat(128)] {
            assert!(check_length(good).is_ok(), "{good}");
        }
        // One character that becomes eighteen.
        assert!(check_length("\u{fdfa}").is_ok());
        for bad in ["", "1234567", &"x".repeat(129), &"\u{fdfa}".repeat(8)] {
            assert!(check_length(bad).is_err(), "{bad}");
        }
        // Eight code points, seven characters.
        assert!(check_length("123456e\u{301}").is_err());
    }
}
