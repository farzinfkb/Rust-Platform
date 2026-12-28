//! A forgotten password, set again through the mailbox.

use axum::http::{HeaderMap, StatusCode};
use chrono::{DateTime, Utc};
use kit_db::{Uuid, sqlx};
use kit_http::ApiError;
use serde_json::json;

use super::{MemberAuth, MemberPassword, hash_of, password};
use crate::{crypto, ratelimit, session::db_err};

/// Outbox event kind: somebody asked for a new password of an active account. Payload `{user_id, requested_at}`,
/// the time in RFC 3339. Hand both to [`MemberAuth::password_reset_mail`] and send what it returns.
pub const MEMBER_PASSWORD_RESET_REQUESTED: &str = "auth.member_password_reset_requested";

/// Minutes a request and its token live.
const VALID_MINUTES: i32 = 60;
const WINDOW: i64 = 3600;
/// Requests for an address from one network in an hour.
const NET_LIMIT: i64 = 3;
/// Requests for an address in an hour over all networks, except those the account was used from before.
const EMAIL_LIMIT: i64 = 10;

/// What the host needs to write the mail. `Debug` hides the address and the token.
#[non_exhaustive]
pub struct MemberPasswordMail {
    /// Address of the account.
    pub to: String,
    /// The secret for [`MemberAuth::reset_password`]. Put it in the fragment of the link (`#`), which no server and no
    /// `Referer` sees; never log or store it.
    pub token: String,
    /// Language the person has chosen, if any.
    pub locale: Option<String>,
    /// When the token stops working.
    pub expires_at: DateTime<Utc>,
}

impl std::fmt::Debug for MemberPasswordMail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemberPasswordMail")
            .field("locale", &self.locale)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl MemberAuth {
    /// Queues [`MEMBER_PASSWORD_RESET_REQUESTED`] when `email` is the confirmed address of an active account. The
    /// answer is the same when it is not: tell the person that a mail is on its way if the account exists.
    ///
    /// Works for an account without a password too, which then gets its first one.
    ///
    /// # Errors
    /// 422 with the field code `email_invalid`; 429 `rate_limited` after 3 requests for an address from one network
    /// in an hour, or 10 from all; 500 when the database fails.
    pub async fn request_password_reset(
        &self,
        email: &str,
        headers: &HeaderMap,
    ) -> Result<(), ApiError> {
        let auth = &self.auth;
        let email = crate::normalize_email(email)
            .ok_or_else(|| ApiError::validation().field("email", "email_invalid"))?;
        ratelimit::hit_client(auth, headers, "member-forgot", WINDOW, 30).await?;
        let server_key = &auth.config().server_key;
        let tag = crypto::keyed_tag(server_key, &[b"rate-member-forgot", email.as_bytes()]);
        let key = format!("member-forgot:{tag}");
        let network = ratelimit::network_tag(auth, headers);
        ratelimit::hit(auth.db(), &format!("{key}:{network}"), WINDOW, NET_LIMIT).await?;
        let known = {
            let mut conn = auth.db().pool().acquire().await.map_err(db_err)?;
            ratelimit::known_network(auth, &mut conn, headers, "email", &email).await?
        };
        let limit = if known {
            i64::from(u32::MAX)
        } else {
            EMAIL_LIMIT
        };
        ratelimit::hit(auth.db(), &key, WINDOW, limit).await?;

        let mut tx = auth.db().pool().begin().await.map_err(db_err)?;
        // A token that is on its way to the mailbox goes on working, for its own time, until the new one is made.
        let request: Option<(Uuid, DateTime<Utc>)> = sqlx::query_as(
            "INSERT INTO auth.member_password_resets AS r (user_id, requested_at, expires_at)
             SELECT u.id, clock_timestamp(), now() + make_interval(mins => $2)
               FROM auth.identities i JOIN auth.users u ON u.id = i.user_id
              WHERE i.kind = 'email' AND i.value = $1 AND i.verified_at IS NOT NULL AND u.status = 'active'
             ON CONFLICT (user_id) DO UPDATE SET requested_at = EXCLUDED.requested_at,
               expires_at = EXCLUDED.expires_at
             RETURNING r.user_id, r.requested_at",
        )
        .bind(&email)
        .bind(VALID_MINUTES)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        match request {
            Some((user, at)) => {
                let payload = json!({"user_id": user, "requested_at": at.to_rfc3339()});
                let job = kit_jobs::Job::new(MEMBER_PASSWORD_RESET_REQUESTED, payload);
                kit_jobs::enqueue(&mut *tx, job).await.map_err(db_err)?;
            }
            // A write like the event, so the time does not tell.
            None => {
                let key = format!("{key}:unknown");
                ratelimit::count(&mut tx, &key, std::time::Duration::from_secs(3600), 1).await?;
            }
        }
        tx.commit().await.map_err(db_err)
    }

    /// Makes the token for a requested reset and what the mail needs. Call it from the handler of
    /// [`MEMBER_PASSWORD_RESET_REQUESTED`] with the values of its payload. A new token ends the one before it, so a
    /// handler that runs again after its mail sends a second one, whose link works.
    ///
    /// `None` when there is nothing to send: the request is more than an hour old or was followed by another, the
    /// sessions or the password of the account were ended or changed since, or the account is not active any more.
    ///
    /// # Errors
    /// 500 when the database fails.
    pub async fn password_reset_mail(
        &self,
        user: Uuid,
        requested_at: DateTime<Utc>,
    ) -> Result<Option<MemberPasswordMail>, ApiError> {
        let token = crypto::new_token();
        let row: Option<(String, Option<String>, DateTime<Utc>)> = sqlx::query_as(
            "UPDATE auth.member_password_resets r SET token_hash = $3, token_expires_at = r.expires_at
               FROM auth.users u JOIN auth.identities i ON i.user_id = u.id AND i.kind = 'email'
              WHERE r.user_id = $1 AND r.requested_at = $2 AND r.expires_at > now()
                AND u.id = r.user_id AND u.status = 'active' AND i.verified_at IS NOT NULL
             RETURNING i.value, u.locale, r.token_expires_at",
        )
        .bind(user)
        .bind(requested_at)
        .bind(hash_of(&token))
        .fetch_optional(self.auth.db().pool())
        .await
        .map_err(db_err)?;
        Ok(row.map(|(to, locale, expires_at)| MemberPasswordMail {
            to,
            token,
            locale,
            expires_at,
        }))
    }

    /// Sets the password that a mailed token allows, once, and ends what [`set_password`](Self::set_password) ends. The
    /// authenticator stays: whoever reads the mailbox still needs the code. Returns the account; the host tells its
    /// owner.
    ///
    /// # Errors
    /// 422 with the field code `password_length`; 422 `reset_token_invalid` for a token that is unknown, used or too
    /// old; 429 `rate_limited` after 30 tries from one client in an hour; 500 when the database fails.
    pub async fn reset_password(
        &self,
        token: &str,
        new: &str,
        headers: &HeaderMap,
    ) -> Result<Uuid, ApiError> {
        let auth = &self.auth;
        ratelimit::hit_client(auth, headers, "member-reset", WINDOW, 30).await?;
        password::check_length(new)?;
        let token = hash_of(token);
        // Before the password is hashed, which costs a core and memory.
        let user: Option<Uuid> = sqlx::query_scalar(
            "SELECT user_id FROM auth.member_password_resets WHERE token_hash = $1 AND token_expires_at > now()",
        )
        .bind(&token)
        .fetch_optional(auth.db().pool())
        .await
        .map_err(db_err)?;
        let user = user.ok_or_else(token_invalid)?;
        let new = MemberPassword::new(new).await?;

        let mut tx = auth.db().pool().begin().await.map_err(db_err)?;
        if crate::deletion::lock_user(&mut tx, user).await? != "active" {
            return Err(token_invalid());
        }
        let used = sqlx::query(
            "DELETE FROM auth.member_password_resets WHERE token_hash = $1 AND token_expires_at > now()",
        )
        .bind(&token)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected();
        if used == 0 {
            return Err(token_invalid());
        }
        self.set_password(&mut tx, user, &new, None).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(user)
    }
}

fn token_invalid() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "reset_token_invalid",
        "This link is not valid any more",
    )
}
