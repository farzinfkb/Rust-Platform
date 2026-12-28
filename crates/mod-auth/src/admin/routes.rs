//! The declarations of the admin routes: access, documentation and the errors of each.

use axum::{
    extract::FromRef,
    routing::{delete, get, patch, post},
};
use kit_api::{Access, ErrorSpec, Method, Route};

use super::*;
use crate::devices::Revoked;

const ACTION_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "self_action_denied",
    },
    ErrorSpec {
        status: 403,
        code: "escalation_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "last_all_permissions_holder",
    },
    ErrorSpec {
        status: 409,
        code: "invalid_state",
    },
];
const BULK_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "permission_denied",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
];
const BLOCK_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "self_action_denied",
    },
    ErrorSpec {
        status: 403,
        code: "escalation_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "last_all_permissions_holder",
    },
    ErrorSpec {
        status: 409,
        code: "invalid_state",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
];
const CONTACT_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "self_action_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "identifier_in_use",
    },
    ErrorSpec {
        status: 409,
        code: "contact_unchanged",
    },
    ErrorSpec {
        status: 409,
        code: "not_customer_user",
    },
    ErrorSpec {
        status: 409,
        code: "invalid_state",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
];
const DELETION_LIST_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
];
const DELETION_APPROVE_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "self_action_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "invalid_state",
    },
    ErrorSpec {
        status: 409,
        code: "not_customer_user",
    },
    ErrorSpec {
        status: 409,
        code: "deletion_open_orders",
    },
    ErrorSpec {
        status: 409,
        code: "deletion_unpaid_invoices",
    },
    ErrorSpec {
        status: 409,
        code: "deletion_wallet_balance",
    },
    ErrorSpec {
        status: 409,
        code: "deletion_reseller_debt",
    },
    ErrorSpec {
        status: 409,
        code: "deletion_owns_workspace",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
    ErrorSpec {
        status: 503,
        code: "deletion_unavailable",
    },
];
const DELETION_REJECT_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "invalid_state",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
];
const SESSIONS_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "permission_denied",
    },
    ErrorSpec {
        status: 403,
        code: "escalation_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
];
const LIST_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
];
const NOT_FOUND: &[ErrorSpec] = &[ErrorSpec {
    status: 404,
    code: "not_found",
}];
const ANY_OF_ERRORS: &[ErrorSpec] = &[ErrorSpec {
    status: 403,
    code: "permission_denied",
}];
const ANY_OF_NOT_FOUND: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "permission_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
];
const AUDIT_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "permission_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
];
const STAFF_CREATE_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "escalation_denied",
    },
    ErrorSpec {
        status: 409,
        code: "email_taken",
    },
    // Every place for a password hash is taken.
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
];
const STAFF_UPDATE_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "self_action_denied",
    },
    ErrorSpec {
        status: 403,
        code: "escalation_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "email_taken",
    },
    ErrorSpec {
        status: 409,
        code: "invalid_state",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
];
const ROLE_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "escalation_denied",
    },
    ErrorSpec {
        status: 403,
        code: "self_action_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "role_exists",
    },
    ErrorSpec {
        status: 409,
        code: "role_immutable",
    },
    ErrorSpec {
        status: 409,
        code: "role_in_use",
    },
];
const GRANT_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "escalation_denied",
    },
    ErrorSpec {
        status: 403,
        code: "self_action_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "role_immutable",
    },
    ErrorSpec {
        status: 409,
        code: "not_staff_user",
    },
    ErrorSpec {
        status: 409,
        code: "last_all_permissions_holder",
    },
];

const REVOKE_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "escalation_denied",
    },
    ErrorSpec {
        status: 403,
        code: "self_action_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "role_immutable",
    },
    ErrorSpec {
        status: 409,
        code: "last_all_permissions_holder",
    },
];

/// The admin routes. Everything that can hand out access (staff, roles, TOTP) stays out of the
/// MCP tool catalog.
pub(crate) fn routes<S>() -> Vec<Route<S>>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let mut routes = user_routes();
    routes.extend(staff_routes());
    routes.extend(role_routes());
    routes
}

/// Accounts and their deletion requests.
fn user_routes<S>() -> Vec<Route<S>>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    vec![
        Route::new(Method::Get, "/api/v1/admin/users", "adminListUsers", Access::Perm(USERS_VIEW), get(users::list::<S>))
            .doc("admin-users", "Accounts: search by id, name, e-mail or phone; filter by status; paged")
            .query::<UserListQuery>()
            .returns::<AdminUserPage>(200, model::user_page_example)
            .errors(LIST_ERRORS),
        Route::new(Method::Get, "/api/v1/admin/users/{id}", "adminGetUser", Access::Perm(USERS_VIEW), get(users::detail::<S>))
            .doc("admin-users", "One account: identities, roles, status, last activity")
            .returns::<AdminUser>(200, model::user_example)
            .errors(NOT_FOUND),
        Route::new(Method::Post, "/api/v1/admin/users/{id}/block", "adminBlockUser", Access::Perm(USERS_MANAGE), post(users::block::<S>))
            .doc("admin-users", "Block an account and end all its sessions; optional JSON body with a reason (staff accounts also need staff.manage)")
            .optional_body::<BlockBody>()
            .no_content()
            .errors(BLOCK_ERRORS)
            // Its sessions and API tokens do not come back with an unblock.
            .dangerous(true),
        Route::new(Method::Post, "/api/v1/admin/customers/bulk", "adminBulkCustomers", Access::Perm(USERS_MANAGE), post(bulk::bulk::<S>))
            .doc("admin-users", "Block or unblock 1 to 100 customers (distinct ids; a repeat is 422); `reason` only with block. Each account runs in its own transaction through the single routes' code (same checks, sessions ended on block, audit rows); the answer lists every id as ok, unchanged, not_found or invalid with a `code`. Staff accounts and the caller's own account are never changed")
            .body::<CustomerBulkRequest>()
            .returns::<CustomerBulkResult>(200, model::customer_bulk_example)
            .errors(BULK_ERRORS)
            .no_mcp()
            .dangerous(true),
        Route::new(Method::Get, "/api/v1/admin/users/{id}/sessions", "adminListUserSessions", Access::Perm(USERS_VIEW), get(users::sessions::<S>))
            .doc("admin-users", "Live sessions of an account, newest first, without any token (staff accounts also need staff.manage)")
            .returns::<AdminSessionList>(200, model::sessions_example)
            .errors(SESSIONS_ERRORS),
        Route::new(Method::Post, "/api/v1/admin/users/{id}/unblock", "adminUnblockUser", Access::Perm(USERS_MANAGE), post(users::unblock::<S>))
            .doc("admin-users", "Unblock an account (staff accounts also need staff.manage)")
            .describe("Needs users.manage; a staff account also needs staff.manage and every permission it holds (403 escalation_denied), and its sign-in limits are lifted too. Your own account is 403 self_action_denied and a deleted account 409 invalid_state. An account already active answers 204 unchanged; a change is audited as user.unblock.")
            .no_content()
            .errors(ACTION_ERRORS),
        Route::new(Method::Post, "/api/v1/admin/users/{id}/sessions/revoke", "adminRevokeUserSessions", Access::Perm(USERS_MANAGE), post(users::revoke_sessions::<S>))
            .doc("admin-users", "Sign the account out everywhere")
            .describe("Needs users.manage; a staff account also needs staff.manage and every permission it holds (403 escalation_denied). Your own account is 403 self_action_denied (use revokeMyOtherSessions). Ends every session, API token, pending staff sign-in and Telegram sign-in already claimed by the account and answers how many sessions there were. Audited as user.sessions_revoke.")
            .returns::<Revoked>(200, model::revoked_example)
            .errors(ACTION_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/admin/users/{id}/sessions/revoke-all", "adminRevokeAllUserSessions", Access::Perm(USERS_MANAGE), post(users::revoke_sessions::<S>))
            .doc("admin-users", "Sign the account out everywhere, API tokens included (same as sessions/revoke); audited as user.sessions_revoke")
            .returns::<Revoked>(200, model::revoked_example)
            .errors(ACTION_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/admin/users/{id}/contact", "adminChangeUserContact", Access::Perm(contact::CONTACT_MANAGE), post(contact::change::<S>))
            .doc("admin-users", "Replace a customer's phone or e-mail with a new verified one (also at KYC level 2): mandatory reason, 5 per hour per staff member, ends the customer's sessions, notifies the old contact; linked Google and Telegram accounts stay and can still sign in; audited with masked values")
            .body::<ContactChangeBody>()
            .returns::<ContactChanged>(200, model::contact_changed_example)
            .errors(CONTACT_ERRORS)
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/admin/deletion-requests", "adminListDeletionRequests", Access::Perm(deletion::DELETE_MANAGE), get(deletion::list::<S>))
            .doc("admin-users", "Account deletion requests, oldest first; `status` defaults to pending")
            .query::<DeletionQuery>()
            .returns::<AdminDeletionPage>(200, deletion::page_example)
            .errors(DELETION_LIST_ERRORS),
        Route::new(Method::Post, "/api/v1/admin/deletion-requests/{id}/approve", "adminApproveDeletionRequest", Access::Perm(deletion::DELETE_MANAGE), post(deletion::approve::<S>))
            .doc("admin-users", "Approve a deletion request: erases the customer's personal data in every module in one transaction and turns the account into a tombstone (orders, invoices and ledger rows stay). Needs a reason; refused with the same codes as the request while a blocker exists. Cannot be undone")
            .body::<DeletionDecision>()
            .returns::<AdminDeletionRequest>(200, deletion::request_example)
            .errors(DELETION_APPROVE_ERRORS)
            .dangerous(true)
            // Irreversible erasure of a person's data: a human operator only, never an MCP agent.
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/admin/deletion-requests/{id}/reject", "adminRejectDeletionRequest", Access::Perm(deletion::DELETE_MANAGE), post(deletion::reject::<S>))
            .doc("admin-users", "Reject a deletion request with a reason (shown to the customer); the account stays as it is")
            .body::<DeletionDecision>()
            .returns::<AdminDeletionRequest>(200, deletion::request_example)
            .errors(DELETION_REJECT_ERRORS),
    ]
}

/// Staff accounts and their API tokens.
fn staff_routes<S>() -> Vec<Route<S>>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    vec![
        Route::new(Method::Get, "/api/v1/admin/staff", "adminListStaff", Access::Perm(STAFF_MANAGE), get(staff::list::<S>))
            .doc("admin-staff", "Staff accounts with roles, status and last sign-in")
            .query::<StaffListQuery>()
            .describe("Needs staff.manage. Sorted by e-mail and paged (a page past the end is 404 not_found); each row has the roles, the status, whether sign-in is refused for now and the last staff sign-in.")
            .returns::<AdminStaffPage>(200, model::staff_page_example)
            .errors(LIST_ERRORS),
        Route::new(Method::Post, "/api/v1/admin/staff", "adminCreateStaff", Access::Perm(STAFF_MANAGE), post(staff::create::<S>))
            .doc("admin-staff", "Create a staff account with an initial password; answers once with the authenticator enrolment URI")
            .body::<StaffCreate>()
            .returns::<StaffEnrolment>(201, model::enrolment_example)
            .errors(STAFF_CREATE_ERRORS)
            .no_mcp(),
        Route::new(Method::Patch, "/api/v1/admin/staff/{id}", "adminUpdateStaff", Access::Perm(STAFF_MANAGE), patch(staff_edit::update::<S>))
            .doc("admin-staff", "Change the name or the e-mail of a staff account; a new e-mail ends its sessions")
            .describe("Needs staff.manage, and the caller must hold every permission of the target (403 escalation_denied); yourself is 403 self_action_denied (the own name: updateMe) and a non-staff id is 404 not_found. The e-mail is the sign-in name: one that any account has is 409 email_taken, and a change ends the member's sessions, API tokens and open sign-ins and sends the old address a notice; at most 5 changes an hour, those of customers' contacts included (429 rate_limited). A deleted account is 409 invalid_state. A change is audited as staff.update with masked addresses; a body that changes nothing answers 200 and writes nothing.")
            .body::<StaffPatch>()
            .returns::<AdminStaff>(200, model::staff_example)
            .errors(STAFF_UPDATE_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/admin/staff/{id}/disable", "adminDisableStaff", Access::Perm(STAFF_MANAGE), post(staff::disable::<S>))
            .doc("admin-staff", "Disable a staff account and end its sessions")
            .describe("Needs staff.manage, and the caller must hold every permission of the target (403 escalation_denied); yourself is 403 self_action_denied and a non-staff id is 404 not_found. Blocks the account and ends all its sessions; the last active holder of the all-permissions role is 409 last_all_permissions_holder and a deleted account 409 invalid_state. An account already disabled answers 204 unchanged; a change is audited as staff.disable.")
            .no_content()
            .errors(ACTION_ERRORS)
            .dangerous(true),
        Route::new(Method::Post, "/api/v1/admin/staff/{id}/enable", "adminEnableStaff", Access::Perm(STAFF_MANAGE), post(staff::enable::<S>))
            .doc("admin-staff", "Enable a staff account again and clear its sign-in lock")
            .describe("Needs staff.manage, and the caller must hold every permission of the target (403 escalation_denied); yourself is 403 self_action_denied and a non-staff id is 404 not_found. Sets the account active and lifts its sign-in limits (`locked`), also for an account that is active already; a deleted account is 409 invalid_state. Enabling is audited as staff.enable, lifting the limits of an active account as staff.unlock.")
            .no_content()
            .errors(ACTION_ERRORS),
        Route::new(Method::Post, "/api/v1/admin/staff/{id}/totp/reset", "adminResetStaffTotp", Access::Perm(STAFF_MANAGE), post(staff::reset_totp::<S>))
            .doc("admin-staff", "Replace the authenticator secret, end the sessions; answers once with the new enrolment URI")
            .returns::<StaffEnrolment>(200, model::enrolment_example)
            .errors(ACTION_ERRORS)
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/admin/users/{id}/api-tokens", "adminListUserApiTokens", Access::Perm(STAFF_MANAGE), get(tokens::list::<S>))
            .doc("admin-staff", "API tokens of a staff account: prefix, scopes, last use, never the secret")
            .returns::<crate::ApiTokenList>(200, crate::api_tokens::list_example)
            .errors(SESSIONS_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/admin/users/{id}/api-tokens/{token_id}/revoke", "adminRevokeUserApiToken", Access::Perm(STAFF_MANAGE), post(tokens::revoke::<S>))
            .doc("admin-staff", "Revoke one API token of a staff account (idempotent; audited)")
            .no_content()
            .errors(ACTION_ERRORS)
            .no_mcp(),
    ]
}

/// Roles, permissions and the audit log.
fn role_routes<S>() -> Vec<Route<S>>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    vec![
        Route::new(Method::Get, "/api/v1/admin/roles", "adminListRoles", Access::AnyOf(ROLES_OR_STAFF), get(roles::list::<S>))
            .doc("admin-roles", "Roles with permissions and member counts (roles.manage or staff.manage)")
            .describe("Needs roles.manage or staff.manage (403 permission_denied otherwise). Built-in roles come first, then the rest by name. Read-only.")
            .returns::<RolePage>(200, model::role_page_example)
            .errors(ANY_OF_ERRORS),
        Route::new(Method::Get, "/api/v1/admin/roles/{id}", "adminGetRole", Access::AnyOf(ROLES_OR_STAFF), get(roles::detail::<S>))
            .doc("admin-roles", "One role (roles.manage or staff.manage)")
            .describe("Needs roles.manage or staff.manage (403 permission_denied otherwise); an unknown id is 404 not_found. Read-only.")
            .returns::<RoleView>(200, model::role_example)
            .errors(ANY_OF_NOT_FOUND),
        Route::new(Method::Get, "/api/v1/admin/permissions", "adminListPermissions", Access::AnyOf(ROLES_OR_STAFF), get(roles::permissions::<S>))
            .doc("admin-roles", "Every declared permission with its module (roles.manage or staff.manage)")
            .describe("Needs roles.manage or staff.manage (403 permission_denied otherwise). Read-only: the permissions the installed modules declare, for building role editors.")
            .returns::<PermissionPage>(200, model::permission_page_example)
            .errors(ANY_OF_ERRORS),
        Route::new(Method::Post, "/api/v1/admin/roles", "adminCreateRole", Access::Perm(ROLES_MANAGE), post(roles::create::<S>))
            .doc("admin-roles", "Create a custom staff role; its permissions must be a subset of the caller's")
            .body::<RoleCreate>()
            .returns::<RoleView>(201, model::role_example)
            .errors(ROLE_ERRORS)
            .no_mcp(),
        Route::new(Method::Patch, "/api/v1/admin/roles/{id}", "adminUpdateRole", Access::Perm(ROLES_MANAGE), patch(roles::update::<S>))
            .doc("admin-roles", "Rename, describe or change the permissions of a role (built-in roles: only by holders of every permission)")
            .body::<RolePatch>()
            .returns::<RoleView>(200, model::role_example)
            .errors(ROLE_ERRORS)
            .no_mcp(),
        Route::new(Method::Delete, "/api/v1/admin/roles/{id}", "adminDeleteRole", Access::Perm(ROLES_MANAGE), delete(roles::remove::<S>))
            .doc("admin-roles", "Delete a custom role that has no members")
            .describe("Needs roles.manage. Built-in roles, the all-permissions role and non-staff roles are 409 role_immutable; a role that still has members is 409 role_in_use, so revoke it from them first. Audited as role.delete with the role's name and permissions.")
            .no_content()
            .errors(ROLE_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/admin/users/{id}/roles", "adminGrantRole", Access::Perm(ROLES_MANAGE), post(roles::grant::<S>))
            .doc("admin-roles", "Give a staff account a staff role (idempotent)")
            .body::<RoleGrant>()
            .describe("Needs roles.manage. The target must be a staff account (409 not_staff_user) other than the caller (403 self_action_denied), and the caller must hold every permission of both the target and the role (403 escalation_denied). An unknown role name is 422 with role_unknown on `role` and a non-staff role is 409 role_immutable. A role already held changes nothing; a new grant is audited as user.role_grant.")
            .no_content()
            .errors(GRANT_ERRORS)
            .no_mcp(),
        Route::new(Method::Delete, "/api/v1/admin/users/{id}/roles/{role}", "adminRevokeRole", Access::Perm(ROLES_MANAGE), delete(roles::revoke::<S>))
            .doc("admin-roles", "Take a staff role away from a staff account (idempotent)")
            .describe("Needs roles.manage. Your own account is 403 self_action_denied, and the caller must hold every permission of both the target and the role (403 escalation_denied). An unknown role name is 404 not_found and a non-staff role 409 role_immutable. Taking the all-permissions role from its last active holder is 409 last_all_permissions_holder. A role the account does not hold changes nothing, for a customer account too; a revoke is audited as user.role_revoke.")
            .no_content()
            .errors(REVOKE_ERRORS)
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/admin/audit/auth", "adminListAuthAudit", Access::AnyOf(ROLES_OR_STAFF), get(audit::list::<S>))
            .doc("admin-audit", "Changes made through the admin API, newest first (roles.manage or staff.manage)")
            .query::<AdminAuditQuery>()
            .describe("Needs roles.manage or staff.manage (403 permission_denied otherwise). Filters by `action`, `actor_id` and `target_id`; paged, and a page past the end is 404 not_found. Rows come from role, staff and account actions such as role.delete, user.block, staff.disable and user.sessions_revoke.")
            .returns::<AdminAuditPage>(200, model::audit_page_example)
            .errors(AUDIT_ERRORS),
    ]
}
