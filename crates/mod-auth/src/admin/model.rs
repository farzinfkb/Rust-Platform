//! Admin API bodies. Nothing here can carry a password hash, an OTP or a sealed TOTP secret:
//! views are built field by field from explicit column lists.

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

// ---- customers (users) -------------------------------------------------------------------

/// One account in the customer list. `email` and `phone` are shown as stored (E.164 phone).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct AdminUserSummary {
    pub id: Uuid,
    pub display_name: Option<String>,
    /// The user's e-mail identity (a verified one first).
    pub email: Option<String>,
    /// The user's phone identity (a verified one first), E.164 as stored.
    pub phone: Option<String>,
    /// `active`, `blocked` or `deleted`.
    pub status: String,
    /// The account has staff credentials (see `/admin/staff`).
    pub is_staff: bool,
    pub roles: Vec<String>,
    pub created_at: DateTime<Utc>,
    /// Most recent session activity; absent when the user never signed in.
    pub last_seen_at: Option<DateTime<Utc>>,
    /// Public URL of the profile picture; absent when there is none or storage is off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct AdminUserPage {
    pub results: Vec<AdminUserSummary>,
    pub count: i64,
}

/// A sign-in identity of a user.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct IdentityView {
    /// `phone`, `email`, `google` or `telegram`.
    pub kind: String,
    /// The address or number for `phone` and `email`; absent for provider ids.
    pub value: Option<String>,
    pub verified: bool,
    pub verified_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct AdminUser {
    pub id: Uuid,
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub status: String,
    pub is_staff: bool,
    pub roles: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub identities: Vec<IdentityView>,
    /// Public URL of the profile picture; present only when one is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    /// Why the account was blocked (from the latest block); present only while it is blocked
    /// and a reason was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
}

/// Optional body of `POST /admin/users/{id}/block`.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub(crate) struct BlockBody {
    /// Why the account is blocked; trimmed, at most 500 characters, empty means none.
    pub reason: Option<String>,
}

/// What `POST /admin/customers/bulk` does to every listed account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CustomerBulkAction {
    /// Same as `POST /admin/users/{id}/block`: ends every session.
    Block,
    /// Same as `POST /admin/users/{id}/unblock`.
    Unblock,
}

/// Body of `POST /admin/customers/bulk`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub(crate) struct CustomerBulkRequest {
    /// 1 to 100 distinct account ids (a repeated id is 422).
    pub ids: Vec<Uuid>,
    pub action: CustomerBulkAction,
    /// For `block` only: why; trimmed, at most 500 characters, empty means none.
    pub reason: Option<String>,
}

/// The outcome for one account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CustomerBulkStatus {
    /// Changed (and audited).
    Ok,
    /// No such account.
    NotFound,
    /// Refused; `code` says why.
    Invalid,
    /// Already in the requested state; nothing written.
    Unchanged,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct CustomerBulkItem {
    pub id: Uuid,
    pub status: CustomerBulkStatus,
    /// With `invalid`: `self_action_denied`, `staff_account_protected`, `invalid_state` (deleted
    /// account), `last_all_permissions_holder` or `internal`; `not_authenticated` or
    /// `permission_denied` when the caller lost the session or the permission during the run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct CustomerBulkResult {
    /// One entry per id, in request order.
    pub results: Vec<CustomerBulkItem>,
}

pub(crate) fn customer_bulk_example() -> Value {
    json!({"results": [
        {"id": UID, "status": "ok"},
        {"id": "0195f0a0-0000-7000-8000-00000000fff1", "status": "unchanged"},
        {"id": "0195f0a0-0000-7000-8000-00000000fff2", "status": "not_found"},
        {"id": "0195f0a0-0000-7000-8000-00000000fff3", "status": "invalid", "code": "staff_account_protected"}
    ]})
}

/// Body of `POST /admin/users/{id}/contact`: exactly one of `phone` and `email`, and why.
#[derive(Clone, Deserialize, JsonSchema)]
pub(crate) struct ContactChangeBody {
    /// The customer's new phone number (Iranian mobile; Persian digits accepted).
    #[serde(default)]
    pub phone: Option<String>,
    /// The customer's new e-mail address.
    #[serde(default)]
    pub email: Option<String>,
    /// Why support changes it (1 to 500 characters); kept in the audit trail.
    pub reason: String,
}

impl std::fmt::Debug for ContactChangeBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ContactChangeBody([REDACTED])")
    }
}

/// What a staff contact change did. Values are masked (`0912***4567`, `a***@example.com`).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct ContactChanged {
    /// `phone` or `email`.
    pub kind: String,
    /// The replaced value, masked; absent when the customer had none of this kind.
    #[serde(default)]
    pub previous_masked: Option<String>,
    /// The new value, masked.
    pub current_masked: String,
    /// Sessions that were ended.
    pub sessions_revoked: u64,
}

pub(crate) fn contact_changed_example() -> Value {
    json!({"kind": "email", "previous_masked": "o***@example.com",
           "current_masked": "n***@example.com", "sessions_revoked": 2})
}

/// One live session of an account. Never carries the token or its hash.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct AdminSession {
    pub id: Uuid,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// Opened with password + TOTP (a staff session).
    pub staff: bool,
    /// The browser's user agent, cut to 200 characters.
    pub user_agent: Option<String>,
    /// Coarse device label (browser and OS family only), e.g. `Chrome · Android`.
    #[serde(default)]
    pub device: String,
    /// Masked network (`/24` IPv4, `/48` IPv6); the full address is never stored.
    #[serde(default)]
    pub ip: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct AdminSessionList {
    /// Newest first, at most 100.
    pub results: Vec<AdminSession>,
    /// All live sessions of the account (may exceed the 100 listed).
    pub count: i64,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub(crate) struct UserListQuery {
    /// An exact id, the start of words of the display name or e-mail (every typed word must match),
    /// or the first or last digits of the phone.
    pub search: Option<String>,
    /// `active`, `blocked` or `deleted`.
    pub status: Option<String>,
    /// `true`: only staff accounts; `false`: only accounts without staff credentials.
    pub staff: Option<bool>,
    pub page: Option<u32>,
    pub page_size: Option<u32>,
}

// ---- staff -------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct AdminStaff {
    pub id: Uuid,
    pub email: String,
    pub display_name: Option<String>,
    pub roles: Vec<String>,
    /// Always true: every staff account has a second factor.
    pub totp_enabled: bool,
    /// `active`, `blocked` (disabled) or `deleted`.
    pub status: String,
    /// Sign-in is refused for now: after 20 failed second factors, for up to a day, or after 100
    /// wrong passwords from many networks, for up to 15 minutes (networks the account was used from
    /// before are not held up), or after the host has opened 30 sign-ins in an hour (that way in only,
    /// for up to an hour). "Enable" lifts it. Ten wrong passwords from one network stop that
    /// network only and do not show here.
    pub locked: bool,
    pub created_at: DateTime<Utc>,
    /// Most recent staff sign-in (session start).
    pub last_login_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct AdminStaffPage {
    pub results: Vec<AdminStaff>,
    pub count: i64,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub(crate) struct StaffListQuery {
    pub page: Option<u32>,
    pub page_size: Option<u32>,
}

/// The password is hashed at once and never returned or logged; `Debug` hides it.
#[derive(Clone, Deserialize, JsonSchema)]
pub(crate) struct StaffCreate {
    pub email: String,
    /// Initial password, at least 12 characters; tell the new member through another channel.
    pub password: String,
    pub display_name: Option<String>,
    /// Staff role names; every one must be assignable by the caller.
    pub roles: Vec<String>,
}

impl std::fmt::Debug for StaffCreate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaffCreate")
            .field("roles", &self.roles)
            .finish_non_exhaustive()
    }
}

/// `PATCH /admin/staff/{id}`. Anything else is a 422.
#[derive(Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StaffPatch {
    /// The new sign-in name; no other account may have it. Absent or `null` leaves it unchanged.
    pub email: Option<String>,
    /// At most 100 characters, none of them a control or invisible one or one that changes the direction
    /// of the text. Absent leaves it unchanged, `null` or blank removes it.
    #[serde(default, deserialize_with = "double_option")]
    pub display_name: Option<Option<String>>,
}

impl std::fmt::Debug for StaffPatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaffPatch").finish_non_exhaustive()
    }
}

/// Shown once: the new member scans `otpauth_uri` (QR) into an authenticator app. `Debug` hides it
/// (it holds the TOTP secret).
#[derive(Clone, Serialize, JsonSchema)]
pub(crate) struct StaffEnrolment {
    pub id: Uuid,
    pub otpauth_uri: String,
}

impl std::fmt::Debug for StaffEnrolment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaffEnrolment")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

// ---- roles -------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct RoleView {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    /// Effective permissions (for an all-permissions role: every declared permission).
    pub permissions: Vec<String>,
    /// The role holds every permission, present and future (`owner`).
    pub all_permissions: bool,
    /// Staff roles apply only in sessions opened with password + TOTP.
    pub staff: bool,
    /// Seeded by migrations: cannot be renamed or deleted.
    pub built_in: bool,
    pub member_count: i64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct RolePage {
    pub results: Vec<RoleView>,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct PermissionView {
    pub name: String,
    /// The part before the dot (`orders` in `orders.view`).
    pub module: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct PermissionPage {
    pub results: Vec<PermissionView>,
    pub count: i64,
}

/// Roles made here are always staff roles.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub(crate) struct RoleCreate {
    /// 2..=40 characters: `a-z`, `0-9`, `_`; starts with a letter.
    pub name: String,
    pub description: Option<String>,
    pub permissions: Vec<String>,
}

/// Partial update: absent keeps, `null` clears `description`.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub(crate) struct RolePatch {
    pub name: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub description: Option<Option<String>>,
    pub permissions: Option<Vec<String>>,
}

fn double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub(crate) struct RoleGrant {
    pub role: String,
}

// ---- audit -------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct AdminAuditEntry {
    pub id: Uuid,
    pub actor_id: Uuid,
    /// e.g. `user.block`, `staff.create`, `role.update`, `user.role_grant`.
    pub action: String,
    /// `user`, `staff` or `role`.
    pub target_kind: String,
    pub target_id: Uuid,
    /// What changed: names of roles, permissions and statuses, counts, masked contacts, and the
    /// reason staff typed for a block, a contact change or a deletion. That text may name a person:
    /// show it to auditors only. Never a full contact value or a secret.
    pub detail: Value,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct AdminAuditPage {
    pub results: Vec<AdminAuditEntry>,
    pub count: i64,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub(crate) struct AdminAuditQuery {
    pub action: Option<String>,
    pub actor_id: Option<Uuid>,
    pub target_id: Option<Uuid>,
    pub page: Option<u32>,
    pub page_size: Option<u32>,
}

// ---- examples ----------------------------------------------------------------------------

const UID: &str = "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a70";
const UID2: &str = "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a71";

fn user_example_fields() -> Value {
    json!({"id": UID, "display_name": "Sara", "email": "sara@example.com", "phone": "+989121234567",
           "status": "active", "is_staff": false, "roles": ["customer"],
           "created_at": "2026-12-01T09:30:00Z", "last_seen_at": "2026-12-13T10:02:00Z"})
}

pub(crate) fn user_page_example() -> Value {
    json!({"results": [user_example_fields()], "count": 1})
}

pub(crate) fn sessions_example() -> Value {
    json!({"results": [{"id": UID, "created_at": "2026-12-13T09:00:00Z",
                        "last_seen_at": "2026-12-13T10:02:00Z", "expires_at": "2027-01-12T09:00:00Z",
                        "staff": false, "user_agent": "Mozilla/5.0 (X11; Linux x86_64)",
                        "device": "Linux", "ip": "203.0.113.0/24"}],
           "count": 1})
}

pub(crate) fn user_example() -> Value {
    let mut v = user_example_fields();
    v["identities"] = json!([
        {"kind": "email", "value": "sara@example.com", "verified": true,
         "verified_at": "2026-12-01T09:30:00Z", "created_at": "2026-12-01T09:29:00Z"},
        {"kind": "telegram", "value": null, "verified": true,
         "verified_at": "2026-12-02T10:00:00Z", "created_at": "2026-12-02T10:00:00Z"}
    ]);
    v
}

fn staff_example_fields() -> Value {
    json!({"id": UID2, "email": "ali@example.com", "display_name": "Ali", "roles": ["support"],
           "totp_enabled": true, "status": "active", "locked": false,
           "created_at": "2026-12-01T09:30:00Z", "last_login_at": "2026-12-13T08:00:00Z"})
}

pub(crate) fn staff_page_example() -> Value {
    json!({"results": [staff_example_fields()], "count": 1})
}

pub(crate) fn staff_example() -> Value {
    staff_example_fields()
}

pub(crate) fn enrolment_example() -> Value {
    json!({"id": UID2, "otpauth_uri": "otpauth://totp/Brand:ali%40example.com?secret=JBSWY3DPEHPK3PXP&issuer=Brand&algorithm=SHA1&digits=6&period=30"})
}

pub(crate) fn revoked_example() -> Value {
    json!({"revoked": 2})
}

fn role_example_fields() -> Value {
    json!({"id": UID, "name": "support", "description": "Answers tickets",
           "permissions": ["admin.access", "tickets.reply", "tickets.view"],
           "all_permissions": false, "staff": true, "built_in": true, "member_count": 3,
           "created_at": "2026-12-01T09:30:00Z"})
}

pub(crate) fn role_example() -> Value {
    role_example_fields()
}

pub(crate) fn role_page_example() -> Value {
    json!({"results": [role_example_fields()], "count": 1})
}

pub(crate) fn permission_page_example() -> Value {
    json!({"results": [{"name": "users.view", "module": "users",
                         "description": "View customer accounts"}], "count": 1})
}

pub(crate) fn audit_page_example() -> Value {
    json!({"results": [{"id": UID, "actor_id": UID2, "action": "user.block", "target_kind": "user",
                         "target_id": UID, "detail": {"from": "active", "to": "blocked"},
                         "created_at": "2026-12-13T10:02:00Z"}], "count": 1})
}

#[cfg(test)]
mod tests {
    use super::{StaffCreate, StaffEnrolment};

    #[test]
    fn debug_shows_no_password_and_no_totp_secret() {
        let create = StaffCreate {
            email: "boss@example.com".into(),
            password: "correct horse battery".into(),
            display_name: Some("Boss".into()),
            roles: vec!["owner".into()],
        };
        let shown = format!("{create:?}");
        assert!(shown.contains("owner"));
        assert!(
            !shown.contains("horse") && !shown.contains("boss@"),
            "{shown}"
        );
        let enrolment = StaffEnrolment {
            id: kit_db::new_id(),
            otpauth_uri: "otpauth://totp/x?secret=ABC".into(),
        };
        assert!(!format!("{enrolment:?}").contains("secret"));
    }
}
