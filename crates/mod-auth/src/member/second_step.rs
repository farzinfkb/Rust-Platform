//! The code after a right password.

use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use chrono::{DateTime, Utc};
use kit_db::{
    Uuid,
    sqlx::{self, PgConnection},
};
use kit_http::ApiError;

use super::{
    MemberAuth, MemberSession, MemberSignIn, hash_of, sign_in::lock_active, throttle, totp,
};
use crate::{crypto, ratelimit, session::db_err, staff};

/// Outbox event kind: a member has reached 20 wrong codes in a day, and signs in nowhere with a code for the rest of
/// it. Somebody else may know the password. Payload `{user_id}`, once per lock. The host tells the owner of the
/// account; [`MemberAuth::reset_second_step`] lifts the lock. When the queue fails, the lock holds and only the log
/// tells of it.
pub const MEMBER_SECOND_STEP_LOCKED: &str = "auth.member_second_step_locked";

/// Seconds between the password and the code.
const CHALLENGE_SECONDS: u32 = 600;
/// Days a browser is not asked for a code.
pub(super) const DEVICE_DAYS: i32 = 30;
/// Requests from one client in an hour.
const REQUESTS: i64 = 120;

/// Wrong codes of one account: in 15 minutes, and in a day. A code is one of a million and three are accepted at a
/// time. A sign-in that succeeds clears neither: the owner's own would hand out new tries.
const LIMITS: [(&str, Duration, u32); 2] = [
    ("member-2fa", Duration::from_secs(900), 5),
    ("member-2fa-day", Duration::from_secs(86_400), 20),
];

/// What the member shows after the password.
#[derive(Clone)]
pub enum SecondProof {
    /// The six digits of the authenticator app.
    Totp(String),
    /// One of the backup codes, with or without its dash. It works once.
    BackupCode(String),
}

/// Hides the code.
impl std::fmt::Debug for SecondProof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Totp(_) => "Totp",
            Self::BackupCode(_) => "BackupCode",
        })
    }
}

/// A sign-in that waits for its code, locked together with the authenticator.
struct Waiting {
    user: Uuid,
    created_at: DateTime<Utc>,
    counted: Vec<String>,
    sealed: Vec<u8>,
    last_step: i64,
}

impl MemberAuth {
    /// Finishes a sign-in that [`sign_in`](MemberAuth::sign_in) left waiting. With `trust_device` the browser is not
    /// asked for a code for 30 days; the password is asked for as always.
    ///
    /// # Errors
    /// 422 `challenge_expired` for a challenge that is unknown, used, or older than 10 minutes, and for an account
    /// whose access changed since; 422 `totp_invalid` for a wrong or used code; 429 `rate_limited` with `Retry-After`
    /// after too many of them, for a right one too; 500 when the database fails.
    pub async fn second_step(
        &self,
        challenge: &str,
        proof: &SecondProof,
        trust_device: bool,
        headers: &HeaderMap,
    ) -> Result<MemberSession, ApiError> {
        let auth = &self.auth;
        ratelimit::hit_client(auth, headers, "member-code", 3600, REQUESTS).await?;
        let challenge = hash_of(challenge);
        let mut tx = auth.db().pool().begin().await.map_err(db_err)?;
        let waiting = lock(&mut tx, &challenge).await?;
        let user = waiting.user;
        for (name, window, limit) in LIMITS {
            let key = format!("{name}:{user}");
            if let Some(left) = ratelimit::spent(&mut tx, &key, window, limit).await? {
                return Err(ratelimit::limited(left));
            }
        }
        let right = match proof {
            SecondProof::Totp(code) => {
                totp::check(
                    auth,
                    &mut tx,
                    user,
                    &waiting.sealed,
                    waiting.last_step,
                    code,
                )
                .await?
            }
            SecondProof::BackupCode(code) => {
                totp::use_backup_code(auth, &mut tx, user, code).await?
            }
        };
        if !right {
            count_wrong(&mut tx, user).await?;
            tx.commit().await.map_err(db_err)?;
            return Err(staff::totp_invalid());
        }
        sqlx::query("DELETE FROM auth.member_challenges WHERE token_hash = $1")
            .bind(&challenge)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        let device = if trust_device {
            Some(trust(&mut tx, user).await?)
        } else {
            None
        };
        let session = MemberSession::open(auth, &mut tx, user, device, headers).await?;
        throttle::give_back(&mut tx, &waiting.counted, Some(waiting.created_at)).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(session)
    }

    /// Turns the authenticator of `user` off and lifts the limits on wrong codes, for support when somebody has
    /// lost the app and the backup codes. The password alone opens the account then: the caller makes sure who is
    /// asking. Ends the unfinished sign-ins and the trust in every browser. Whether there was an authenticator.
    ///
    /// # Errors
    /// 404 for an unknown account; 500 when the database fails.
    pub async fn reset_second_step(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<bool, ApiError> {
        crate::deletion::lock_user(conn, user).await?;
        let keys = LIMITS.map(|(name, ..)| format!("{name}:{user}"));
        sqlx::query("DELETE FROM auth.rate_limits WHERE key = ANY($1)")
            .bind(&keys[..])
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
        totp::remove(conn, user).await
    }
}

/// Stores a sign-in that waits for its code. It stays counted as a wrong password until the code is right:
/// whoever guessed the password must not get the counter back for it.
pub(super) async fn open(
    conn: &mut PgConnection,
    user: Uuid,
    counted: &[String],
) -> Result<MemberSignIn, ApiError> {
    let challenge = crypto::new_token();
    sqlx::query(
        "INSERT INTO auth.member_challenges (token_hash, user_id, expires_at, throttle_keys)
         VALUES ($1, $2, now() + $3 * interval '1 second', $4)",
    )
    .bind(hash_of(&challenge))
    .bind(user)
    .bind(i64::from(CHALLENGE_SECONDS))
    .bind(counted)
    .execute(conn)
    .await
    .map_err(db_err)?;
    Ok(MemberSignIn::SecondStep {
        challenge,
        expires_in: CHALLENGE_SECONDS,
    })
}

/// When the password was right, what counted it, the sealed secret and the step of the last code.
type WaitingRow = (DateTime<Utc>, Vec<String>, Vec<u8>, i64);

/// Locks the account, as blocking it does first, then the sign-in and the authenticator. The last lock makes the
/// attempts on one account queue, so the limit cannot be raced past.
async fn lock(conn: &mut PgConnection, challenge: &[u8]) -> Result<Waiting, ApiError> {
    let user: Option<Uuid> = sqlx::query_scalar(
        "SELECT user_id FROM auth.member_challenges WHERE token_hash = $1 AND expires_at > now()",
    )
    .bind(challenge)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    let user = user.ok_or_else(expired)?;
    if !lock_active(conn, user).await? {
        return Err(expired());
    }
    let row: Option<WaitingRow> = sqlx::query_as(
        "SELECT c.created_at, c.throttle_keys, t.secret_sealed, t.last_step
           FROM auth.member_challenges c JOIN auth.member_totp t ON t.user_id = c.user_id
          WHERE c.token_hash = $1 AND t.confirmed_at IS NOT NULL
            FOR UPDATE OF c, t",
    )
    .bind(challenge)
    .fetch_optional(conn)
    .await
    .map_err(db_err)?;
    let (created_at, counted, sealed, last_step) = row.ok_or_else(expired)?;
    Ok(Waiting {
        user,
        created_at,
        counted,
        sealed,
        last_step,
    })
}

fn expired() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "challenge_expired",
        "Challenge expired",
    )
}

async fn count_wrong(conn: &mut PgConnection, user: Uuid) -> Result<(), ApiError> {
    for (name, window, limit) in LIMITS {
        let key = format!("{name}:{user}");
        let hit = kit_db::ratelimit::hit(conn, ratelimit::TABLE, &key, window, limit)
            .await
            .map_err(db_err)?;
        // Nobody gets here past a limit, so exactly one wrong code reaches it.
        if window.as_secs() == 86_400 && hit.count == limit {
            tracing::warn!(user_id = %user, "too many wrong codes: the password may be known");
            staff::queue_aside(conn, MEMBER_SECOND_STEP_LOCKED, user).await;
        }
    }
    Ok(())
}

/// Stores the browser as one that is not asked for a code; returns the token for its cookie.
async fn trust(conn: &mut PgConnection, user: Uuid) -> Result<String, ApiError> {
    let token = crypto::new_token();
    sqlx::query(
        "INSERT INTO auth.member_devices (token_hash, user_id, expires_at)
         VALUES ($1, $2, now() + make_interval(days => $3))",
    )
    .bind(hash_of(&token))
    .bind(user)
    .bind(DEVICE_DAYS)
    .execute(conn)
    .await
    .map_err(db_err)?;
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proof_hides_its_code() {
        assert_eq!(format!("{:?}", SecondProof::Totp("123456".into())), "Totp");
        let code = SecondProof::BackupCode("abcde-fghij".into());
        assert_eq!(format!("{code:?}"), "BackupCode");
    }
}
