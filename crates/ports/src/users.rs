//! Read-only user facts other modules need (implemented by auth).

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::{PgConnection, PortError, Uuid};

/// What other modules may know about a user. `Debug` leaves out the contact data and the name.
#[derive(Clone, PartialEq, Eq)]
pub struct UserSummary {
    /// The user's id.
    pub id: Uuid,
    /// When the account was created.
    pub created_at: DateTime<Utc>,
    /// `active`, `blocked` or `deleted`.
    pub status: String,
    /// The user's verified phone number in E.164 (`+989121234567`), if any.
    pub verified_phone: Option<String>,
    /// Name the user chose (may be absent).
    pub display_name: Option<String>,
    /// The user's verified e-mail (lower case), if any.
    pub verified_email: Option<String>,
}

impl std::fmt::Debug for UserSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserSummary")
            .field("id", &self.id)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// Who owns a verified Telegram identity. Ids only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelegramOwner {
    /// The user the identity belongs to.
    pub user_id: Uuid,
    /// The account is `active` (not blocked, not erased).
    pub active: bool,
}

/// An active staff member, as shown in pickers. `Debug` leaves out the name, which can be an e-mail.
#[derive(Clone, PartialEq, Eq)]
pub struct StaffMember {
    /// The staff member's user id.
    pub id: Uuid,
    /// Display name, else the staff sign-in e-mail.
    pub name: String,
}

impl std::fmt::Debug for StaffMember {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaffMember")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl UserSummary {
    /// Whether `status` is `active`, i.e. the account is neither blocked nor deleted.
    pub fn is_active(&self) -> bool {
        self.status == "active"
    }
}

/// Read-only lookups of users and staff.
#[async_trait]
pub trait UserDirectoryPort: Send + Sync {
    /// Summaries of the given users; unknown ids are simply absent.
    async fn summaries(
        &self,
        conn: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError>;

    /// The user's preferred locale (`fa`, `en` or `ar`) when they chose one. Default: unknown, so
    /// existing implementations keep working.
    async fn locale(
        &self,
        _conn: &mut PgConnection,
        _user: Uuid,
    ) -> Result<Option<String>, PortError> {
        Ok(None)
    }

    /// The preferred locales of many users at once (`None` = never chose one); ids the directory
    /// does not know are absent. Default: one [`UserDirectoryPort::locale`] call per id, so
    /// existing implementations keep working. It cannot tell an unknown id and lists it with `None`;
    /// the real directory leaves it out and answers in one query.
    async fn locales(
        &self,
        conn: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<(Uuid, Option<String>)>, PortError> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            out.push((*id, self.locale(&mut *conn, *id).await?));
        }
        Ok(out)
    }

    /// Takes a shared row lock on the user (`FOR SHARE`, held until the caller's transaction ends)
    /// and returns the status (`active`, `blocked`, `deleted`); `None` when the user is unknown.
    /// Account deletion approval locks the same row `FOR UPDATE`, so a start path that calls this
    /// inside its own transaction either finishes before the erasure or sees `deleted`. Call it before
    /// locking rows of your own: the approval locks the user first, so the other order can deadlock.
    ///
    /// Default: the status [`UserDirectoryPort::summaries`] reports, without a lock: an erased
    /// account is refused, but one erased during the caller's transaction is not noticed. A
    /// directory of real accounts must override it.
    async fn lock_status(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Option<String>, PortError> {
        let found = self.summaries(conn, &[user]).await?;
        Ok(found.into_iter().find(|u| u.id == user).map(|u| u.status))
    }

    /// Whether the user holds any staff role. Callers use it to exclude staff (a welcome voucher),
    /// so the default is an error, never "no": an implementation that cannot tell must not let
    /// staff through.
    async fn has_staff_role(
        &self,
        _conn: &mut PgConnection,
        _user: Uuid,
    ) -> Result<bool, PortError> {
        Err(PortError("staff role lookup is not supported".into()))
    }

    /// Whether the user has a verified linked Telegram identity. Default: no, so
    /// existing implementations keep working.
    async fn has_telegram(&self, _conn: &mut PgConnection, _user: Uuid) -> Result<bool, PortError> {
        Ok(false)
    }

    /// The Telegram user id verified for `user`, if any (the social event channel
    /// sends it on link events only). Personal data: never log it. Default: none.
    async fn telegram_user_id(
        &self,
        _conn: &mut PgConnection,
        _user: Uuid,
    ) -> Result<Option<i64>, PortError> {
        Ok(None)
    }

    /// The owner of a verified Telegram identity, if any. Default: none.
    async fn find_by_telegram(
        &self,
        _conn: &mut PgConnection,
        _telegram_user_id: i64,
    ) -> Result<Option<TelegramOwner>, PortError> {
        Ok(None)
    }

    /// The account whose verified e-mail is `email` (lower case), whatever its status. The address is
    /// personal data: never log it. Callers rely on it to keep one address from two people, so the default is an
    /// error, never "none".
    async fn find_by_email(
        &self,
        _conn: &mut PgConnection,
        _email: &str,
    ) -> Result<Option<Uuid>, PortError> {
        Err(PortError("lookup by e-mail is not supported".into()))
    }

    /// Users found by `needle`, at most `limit` ids (staff order search): a word of the display name
    /// or of the e-mail starts with it (case-insensitive), or the phone number starts or ends with
    /// its digits (three at least, with or without the country code). Not the middle of a word:
    /// `ezaei` does not find `Rezaei`. The needle is personal data: never
    /// log it. Default: unsupported, so existing implementations keep working.
    async fn search_ids(
        &self,
        _conn: &mut PgConnection,
        _needle: &str,
        _limit: i64,
    ) -> Result<Vec<Uuid>, PortError> {
        Err(PortError("user search is not supported".into()))
    }

    /// Active staff whose staff roles grant `permission` (or all permissions), by name.
    async fn staff_with_permission(
        &self,
        conn: &mut PgConnection,
        permission: &str,
    ) -> Result<Vec<StaffMember>, PortError>;
}

/// `true` when the user is erased. Locks the user row `FOR SHARE` through
/// [`UserDirectoryPort::lock_status`]; call it inside the transaction that creates the row which
/// points at the user, then refuse with 403 `account_deleted`.
pub async fn is_deleted_locked(
    users: &dyn UserDirectoryPort,
    conn: &mut PgConnection,
    user: Uuid,
) -> Result<bool, PortError> {
    Ok(users.lock_status(conn, user).await?.as_deref() == Some("deleted"))
}

/// Grants and revokes roles by name (implemented by auth). Both calls are idempotent and run on
/// the caller's connection so a role change can share a transaction with the caller's own rows.
/// Both may lock the user: call them before locking rows of your own.
/// Roles take effect on the user's next request (permissions are read per request, not cached
/// in the session).
#[async_trait]
pub trait RolePort: Send + Sync {
    /// Gives the user the role. `Ok(false)` when they already had it; an unknown role is an error.
    async fn grant_role(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        role_name: &str,
    ) -> Result<bool, PortError>;

    /// Takes the role away. `Ok(false)` when the user did not have it.
    async fn revoke_role(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        role_name: &str,
    ) -> Result<bool, PortError>;
}

/// A notice about a change of a user's contact data or sign-in methods, made by staff or by the
/// customer, that still has to go out by e-mail. It does not say who made the change.
/// `Debug` hides the address.
#[derive(Clone, PartialEq, Eq)]
pub struct ContactNotice {
    /// The user whose account was changed.
    pub user_id: Uuid,
    /// What changed: `phone`, `email` or `google` (a Google account was linked). Never the old or the
    /// new value.
    pub kind: String,
    /// Where the e-mail goes: the account's OLD e-mail when the e-mail was changed, otherwise
    /// the e-mail on file (an old phone cannot be reached until SMS exists). `None`: no address.
    pub email: Option<String>,
}

impl std::fmt::Debug for ContactNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContactNotice")
            .field("user_id", &self.user_id)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// Hands the mailer the address of a pending contact-change notice and lets it wipe the address
/// afterwards (implemented by auth, which owns the stored address). The outbox event carries only
/// the notice id, so no contact value travels through the queue.
#[async_trait]
pub trait ContactNoticePort: Send + Sync {
    /// The notice for `notice_id` when it exists, belongs to `user` and was not completed.
    async fn pending(
        &self,
        conn: &mut PgConnection,
        notice_id: Uuid,
        user: Uuid,
    ) -> Result<Option<ContactNotice>, PortError>;

    /// Marks the notice done and erases the stored address. Idempotent.
    async fn complete(&self, conn: &mut PgConnection, notice_id: Uuid) -> Result<(), PortError>;
}
