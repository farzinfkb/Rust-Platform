//! Members who sign in with an e-mail and a password, and with a code when they want one.

mod password;
mod reset;
mod second_step;
mod sign_in;
mod throttle;
mod totp;

use axum::{
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::AppendHeaders,
};
use kit_db::{
    Uuid,
    sqlx::{self, PgConnection},
};
use kit_http::ApiError;

pub use password::MemberPassword;
pub use reset::{MEMBER_PASSWORD_RESET_REQUESTED, MemberPasswordMail};
pub use second_step::{MEMBER_SECOND_STEP_LOCKED, SecondProof};
pub use sign_in::MemberSignIn;
pub use totp::{BackupCodes, MemberTotpEnrolment, MemberTotpStatus};

use crate::{
    Auth, SessionInfo, crypto, ratelimit,
    session::{self, db_err},
};

/// Cookie of a browser that is not asked for a code at the next sign-in. `HttpOnly`, for 30 days.
pub const MEMBER_DEVICE_COOKIE: &str = "trusted_device";

/// Sign-in with an e-mail address and a password for people without a staff account, with an optional
/// authenticator app. It has functions and no routes: the application writes its own, in the shape its clients
/// know. Nothing of it can be reached before that.
///
/// The sessions are customer sessions like those of a one-time code, and
/// [`session_layer`](crate::session_layer) and [`csrf_layer`](crate::csrf_layer) serve them alike. An account is
/// found by its confirmed e-mail identity.
///
/// What slows guessing down:
/// - Passwords: 10 wrong ones for an address from one client in 15 minutes, and 100 from all clients together. A
///   network the account was used from before has a limit of 100 of its own and is not held up by the others. An
///   attempt counts before the password is looked at, and is taken back once the sign-in is complete.
/// - Codes: 5 wrong ones for an account in 15 minutes and 20 in a day, over all its sign-ins.
///
/// The code guards the password only. Whoever can open the mailbox of a member also gets in with a one-time code
/// or a Google account where the application offers those.
#[derive(Clone)]
pub struct MemberAuth {
    auth: Auth,
}

impl MemberAuth {
    /// Works on the state `auth`, with its server key, session limits and client address header.
    pub fn new(auth: Auth) -> Self {
        Self { auth }
    }

    /// Creates an account with a password, in the caller's transaction. `None` when the address belongs to
    /// an account already.
    ///
    /// The address counts as confirmed: call this only after the person has shown that it is theirs, such as by an
    /// invitation or a code that was sent there. Otherwise a stranger could take the address of somebody who has not
    /// signed up yet. Queues [`CUSTOMER_REGISTERED`](crate::CUSTOMER_REGISTERED), except with a password of another
    /// system, whose owner is no new customer.
    ///
    /// # Errors
    /// 422 with the field code `email_invalid`; 500 when the database fails.
    pub async fn register(
        &self,
        conn: &mut PgConnection,
        email: &str,
        display_name: Option<&str>,
        password: &MemberPassword,
    ) -> Result<Option<Uuid>, ApiError> {
        let email = crate::normalize_email(email)
            .ok_or_else(|| ApiError::validation().field("email", "email_invalid"))?;
        let created = crate::account::create_customer(
            conn,
            "email",
            &email,
            display_name,
            !password.imported(),
        )
        .await?;
        if let Some(user) = created {
            password.store(conn, user).await?;
        }
        Ok(created)
    }

    /// Gives `user` a new password, or a first one, in the caller's transaction. It ends the sessions of the
    /// account except `keep`, its unfinished sign-ins, trusted devices and open resets, and forgets the wrong
    /// passwords counted so far. The authenticator stays. Returns how many sessions ended.
    ///
    /// The caller answers for who may do this. For members themselves there are
    /// [`change_password`](Self::change_password) and [`reset_password`](Self::reset_password).
    ///
    /// # Errors
    /// 404 for an account that does not exist or is not active; 500 when the database fails.
    pub async fn set_password(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        password: &MemberPassword,
        keep: Option<Uuid>,
    ) -> Result<u64, ApiError> {
        if crate::deletion::lock_user(conn, user).await? != "active" {
            return Err(ApiError::not_found());
        }
        password.store(conn, user).await?;
        let ended = session::end(&self.auth, conn, user, keep).await?;
        let emails: Vec<String> = sqlx::query_scalar(
            "SELECT value FROM auth.identities WHERE user_id = $1 AND kind = 'email'",
        )
        .bind(user)
        .fetch_all(&mut *conn)
        .await
        .map_err(db_err)?;
        // One address in practice: an account has at most one identity of a kind.
        for email in &emails {
            throttle::clear(&self.auth, conn, email).await?;
        }
        Ok(ended)
    }

    /// Replaces the password of the member behind `session` after checking the current one, and ends what
    /// [`set_password`](Self::set_password) ends, except this session. Returns how many sessions ended.
    ///
    /// Do not hold a transaction open during this call: it takes connections of its own.
    ///
    /// # Errors
    /// 422 with the field code `password_length` for `new`, 422 `password_invalid` for a wrong `current`, 401
    /// `not_authenticated` for a session that has ended, 403 `customer_session_required` for one of a staff account,
    /// 429 after 10 checks in 15 minutes or 30 in a day, and 500 when the database fails.
    pub async fn change_password(
        &self,
        session: &SessionInfo,
        current: &str,
        new: &str,
    ) -> Result<u64, ApiError> {
        password::check_length(new)?;
        self.confirm_password(session, current).await?;
        let new = MemberPassword::new(new).await?;
        let mut tx = self.auth.db().pool().begin().await.map_err(db_err)?;
        session::lock_open(&self.auth, &mut tx, session.user_id, session.id).await?;
        let ended = self
            .set_password(&mut tx, session.user_id, &new, Some(session.id))
            .await?;
        tx.commit().await.map_err(db_err)?;
        Ok(ended)
    }

    /// Checks the password of the member behind `session`, before something a taken-over session must not do
    /// alone. Right or wrong, it counts. It proves nothing about later: a change made afterwards checks under the
    /// lock on the account that the session is still open.
    ///
    /// Do not hold a transaction open during this call: it takes connections of its own.
    ///
    /// # Errors
    /// Those of [`change_password`](Self::change_password). An account without a password answers
    /// `password_invalid`.
    pub async fn confirm_password(
        &self,
        session: &SessionInfo,
        password: &str,
    ) -> Result<(), ApiError> {
        customer(session)?;
        let auth = &self.auth;
        for (name, window, limit) in CONFIRM_LIMITS {
            let key = format!("{name}:{}", session.user_id);
            ratelimit::hit(auth.db(), &key, window, limit).await?;
        }
        let stored = password::of_user(auth, session.user_id).await?;
        let right = password::matches(stored.as_ref(), password, false).await?;
        if right {
            Ok(())
        } else {
            Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "password_invalid",
                "The password is not correct",
            ))
        }
    }

    /// Ends the trust in every browser of `user`: the next sign-in asks for a code everywhere. Returns how many
    /// there were.
    ///
    /// # Errors
    /// 500 when the database fails.
    pub async fn forget_devices(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<u64, ApiError> {
        forget_devices(conn, user).await
    }
}

/// A session of a staff account changes nothing here: it has a password and an authenticator of its own.
fn customer(session: &SessionInfo) -> Result<(), ApiError> {
    if session.kind == "customer" {
        Ok(())
    } else {
        Err(session::customer_required())
    }
}

/// Password checks inside a session: in 15 minutes, and in a day.
const CONFIRM_LIMITS: [(&str, i64, i64); 2] = [
    ("member-confirm", 900, 10),
    ("member-confirm-day", 86_400, 30),
];

/// A session that has just been opened. Its cookies go into the answer to the browser that signs in.
#[must_use = "without its cookies nobody can use the session"]
pub struct MemberSession {
    user: Uuid,
    cookies: Vec<(HeaderName, HeaderValue)>,
}

impl MemberSession {
    /// Opens the session on the caller's transaction, which holds a lock on the user row.
    async fn open(
        auth: &Auth,
        conn: &mut PgConnection,
        user: Uuid,
        device: Option<String>,
        headers: &HeaderMap,
    ) -> Result<Self, ApiError> {
        let token = session::create(conn, auth, user, "customer", headers).await?;
        let AppendHeaders(own) = session::session_cookies(auth, &token, "customer");
        let mut cookies = Vec::from(own);
        if let Some(token) = device {
            let age = i64::from(second_step::DEVICE_DAYS) * 86_400;
            let cookie = session::set_cookie(auth, MEMBER_DEVICE_COOKIE, &token, age, true);
            cookies.push((header::SET_COOKIE, cookie));
        }
        Ok(Self { user, cookies })
    }

    /// Whose session it is.
    pub fn user(&self) -> Uuid {
        self.user
    }

    /// The cookies of the session, a new CSRF token and, when asked for, the trusted device, as a part of the response.
    pub fn into_cookies(self) -> AppendHeaders<Vec<(HeaderName, HeaderValue)>> {
        AppendHeaders(self.cookies)
    }
}

/// Hides the cookies: they hold the session token.
impl std::fmt::Debug for MemberSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemberSession")
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

/// Ends the sign-ins of `user` that wait for a code, and the open reset of the password.
pub(crate) async fn end_open(conn: &mut PgConnection, user: Uuid) -> Result<(), ApiError> {
    sqlx::query(
        "WITH waiting AS (DELETE FROM auth.member_challenges WHERE user_id = $1)
         DELETE FROM auth.member_password_resets WHERE user_id = $1",
    )
    .bind(user)
    .execute(conn)
    .await
    .map(|_| ())
    .map_err(db_err)
}

pub(crate) async fn forget_devices(conn: &mut PgConnection, user: Uuid) -> Result<u64, ApiError> {
    sqlx::query("DELETE FROM auth.member_devices WHERE user_id = $1")
        .bind(user)
        .execute(conn)
        .await
        .map(|r| r.rows_affected())
        .map_err(db_err)
}

/// Statements that erase what this module keeps of a user.
pub(crate) const ERASE: [&str; 6] = [
    "DELETE FROM auth.member_challenges WHERE user_id = $1",
    "DELETE FROM auth.member_password_resets WHERE user_id = $1",
    "DELETE FROM auth.member_devices WHERE user_id = $1",
    "DELETE FROM auth.member_backup_codes WHERE user_id = $1",
    "DELETE FROM auth.member_totp WHERE user_id = $1",
    "DELETE FROM auth.member_passwords WHERE user_id = $1",
];

/// SHA-256 of a token as the tables keep it.
fn hash_of(token: &str) -> Vec<u8> {
    crypto::sha256(token.as_bytes())
}
