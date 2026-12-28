//! The route table and the errors each route documents.

use axum::extract::FromRef;
use kit_api::{Access, ErrorSpec, Method, Route};

use crate::*;

const OTP_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 422,
        code: "identifier_invalid",
    },
    ErrorSpec {
        status: 422,
        code: "channel_unavailable",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
];
const VERIFY_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 422,
        code: "identifier_invalid",
    },
    ErrorSpec {
        status: 422,
        code: "otp_invalid",
    },
    ErrorSpec {
        status: 422,
        code: "otp_expired",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
];
const CONTACT_OTP_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "customer_session_required",
    },
    ErrorSpec {
        status: 403,
        code: "kyc_locked",
    },
    ErrorSpec {
        status: 422,
        code: "identifier_invalid",
    },
    ErrorSpec {
        status: 422,
        code: "channel_unavailable",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
    ErrorSpec {
        status: 503,
        code: "kyc_unavailable",
    },
];
const CONTACT_VERIFY_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "customer_session_required",
    },
    ErrorSpec {
        status: 403,
        code: "kyc_locked",
    },
    ErrorSpec {
        status: 409,
        code: "identifier_in_use",
    },
    ErrorSpec {
        status: 422,
        code: "identifier_invalid",
    },
    ErrorSpec {
        status: 422,
        code: "otp_invalid",
    },
    ErrorSpec {
        status: 422,
        code: "otp_expired",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
    ErrorSpec {
        status: 503,
        code: "kyc_unavailable",
    },
];
const STAFF_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 422,
        code: "credentials_invalid",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
];
const PASSWORD_RESET_OFF: ErrorSpec = ErrorSpec {
    status: 503,
    code: "password_reset_unavailable",
};
const STAFF_CODE_OFF: ErrorSpec = ErrorSpec {
    status: 503,
    code: "staff_code_unavailable",
};
const STAFF_CODE_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
    STAFF_CODE_OFF,
];
const STAFF_CODE_VERIFY_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
    ErrorSpec {
        status: 422,
        code: "otp_invalid",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
    STAFF_CODE_OFF,
];
const PASSWORD_FORGOT_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
    PASSWORD_RESET_OFF,
];
const PASSWORD_RESET_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
    ErrorSpec {
        status: 422,
        code: "reset_token_invalid",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
    PASSWORD_RESET_OFF,
];
const TOTP_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 422,
        code: "totp_invalid",
    },
    ErrorSpec {
        status: 422,
        code: "challenge_expired",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
];

const WEBAUTHN_UNAVAILABLE: ErrorSpec = ErrorSpec {
    status: 503,
    code: "webauthn_unavailable",
};
const PASSKEY_REGISTER_BEGIN_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 409,
        code: "passkey_limit",
    },
    ErrorSpec {
        status: 403,
        code: "session_required",
    },
    ErrorSpec {
        status: 422,
        code: "totp_invalid",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
    WEBAUTHN_UNAVAILABLE,
];
const PASSKEY_REGISTER_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "session_required",
    },
    ErrorSpec {
        status: 409,
        code: "passkey_exists",
    },
    ErrorSpec {
        status: 409,
        code: "passkey_limit",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
    ErrorSpec {
        status: 422,
        code: "webauthn_invalid",
    },
    ErrorSpec {
        status: 422,
        code: "webauthn_challenge_expired",
    },
    WEBAUTHN_UNAVAILABLE,
];
const PASSKEY_OWN_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "session_required",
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
const PASSKEY_DELETE_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "session_required",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "last_second_factor",
    },
    ErrorSpec {
        status: 422,
        code: "totp_invalid",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
];
const PASSKEY_LOGIN_BEGIN_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 422,
        code: "challenge_expired",
    },
    ErrorSpec {
        status: 422,
        code: "passkey_none",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
    WEBAUTHN_UNAVAILABLE,
];
const PASSKEY_LOGIN_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 422,
        code: "challenge_expired",
    },
    ErrorSpec {
        status: 422,
        code: "webauthn_invalid",
    },
    ErrorSpec {
        status: 422,
        code: "webauthn_challenge_expired",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
    WEBAUTHN_UNAVAILABLE,
];

const TELEGRAM_START_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 503,
        code: "telegram_unavailable",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
];
const TELEGRAM_STATUS_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 410,
        code: "telegram_login_expired",
    },
    ErrorSpec {
        status: 403,
        code: "account_blocked",
    },
    ErrorSpec {
        status: 503,
        code: "telegram_unavailable",
    },
];

const GOOGLE_CALLBACK_ERRORS: &[ErrorSpec] = &[ErrorSpec {
    status: 503,
    code: "google_unavailable",
}];
const GOOGLE_LINK_ERRORS: &[ErrorSpec] = &[ErrorSpec {
    status: 403,
    code: "customer_session_required",
}];
const GOOGLE_STATUS_ERRORS: &[ErrorSpec] = &[ErrorSpec {
    status: 403,
    code: "customer_session_required",
}];
const GOOGLE_UNLINK_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "customer_session_required",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "last_sign_in_method",
    },
    ErrorSpec {
        status: 503,
        code: "google_unavailable",
    },
];

const PROFILE_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
    ErrorSpec {
        status: 503,
        code: "media_unavailable",
    },
];

const DELETION_OTP_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "customer_session_required",
    },
    ErrorSpec {
        status: 403,
        code: "deletion_staff_account",
    },
    ErrorSpec {
        status: 409,
        code: "deletion_already_requested",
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
        code: "channel_unavailable",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
    ErrorSpec {
        status: 503,
        code: "deletion_unavailable",
    },
];
const DELETION_CREATE_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "customer_session_required",
    },
    ErrorSpec {
        status: 403,
        code: "deletion_staff_account",
    },
    ErrorSpec {
        status: 403,
        code: "account_blocked",
    },
    ErrorSpec {
        status: 409,
        code: "deletion_already_requested",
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
        code: "otp_invalid",
    },
    ErrorSpec {
        status: 422,
        code: "otp_expired",
    },
    ErrorSpec {
        status: 422,
        code: "channel_unavailable",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
    ErrorSpec {
        status: 503,
        code: "deletion_unavailable",
    },
];
const DELETION_CUSTOMER_ERRORS: &[ErrorSpec] = &[ErrorSpec {
    status: 403,
    code: "customer_session_required",
}];
const DELETION_CANCEL_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "customer_session_required",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
];
const EXPORT_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "customer_session_required",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
];

const REVOKE_SESSION_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "session_current",
    },
];

const TELEGRAM_WEBHOOK_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 401,
        code: "not_authenticated",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
];

const TOKEN_CREATE_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "session_required",
    },
    ErrorSpec {
        status: 403,
        code: "escalation_denied",
    },
    ErrorSpec {
        status: 409,
        code: "token_limit_reached",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
    ErrorSpec {
        status: 422,
        code: "totp_invalid",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
];
const TOKEN_SESSION_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "session_required",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
];

/// The module's routes.
#[allow(clippy::too_many_lines, reason = "a flat table, one entry per route")]
pub fn routes<S>() -> Vec<Route<S>>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::{delete, get, patch, post};
    let mut routes = vec![
        Route::new(Method::Get, "/api/v1/public/config", "getPublicConfig", Access::Public, get(me::public_config::<S>))
            .doc("auth", "Public site configuration; sets the csrftoken cookie")
            .returns::<PublicConfig>(200, me::public_config_example),
        Route::new(Method::Get, "/api/v1/me", "getMe", Access::Authenticated, get(me::get_me::<S>))
            .doc("auth", "The signed-in user, roles, permissions, features and branding")
            .describe("Needs a cookie session: a request with an API token is 403 session_required. The answer follows the session kind (customer or staff), and the apps load it after sign-in to decide what to show.")
            .returns::<Me>(200, me::me_example),
        Route::new(Method::Patch, "/api/v1/me", "updateMe", Access::Authenticated, patch(me::update_me::<S>))
            .doc("auth", "Change your own display name, locale and avatar (the only editable profile fields; phone and e-mail change through the contact flow). `avatar_media_id` is an own, ready upload of purpose avatar; null clears it")
            .body::<ProfilePatch>()
            .returns::<Me>(200, me::me_example)
            .errors(PROFILE_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/auth/otp/request", "requestOtp", Access::Public, post(otp::request::<S>))
            .doc("auth", "Send a one-time code to a phone (SMS) or e-mail; same answer for unknown identifiers")
            .body::<OtpRequest>()
            .returns::<OtpRequested>(200, otp::requested_example)
            .errors(OTP_ERRORS),
        Route::new(Method::Post, "/api/v1/auth/telegram/start", "startTelegramLogin", Access::Public, post(telegram::start::<S>))
            .doc("auth", "Start Telegram sign-in: returns the bot deep link and sets a binding cookie")
            .returns::<TelegramStarted>(200, telegram::started_example)
            .errors(TELEGRAM_START_ERRORS),
        Route::new(Method::Get, "/api/v1/auth/telegram/status", "getTelegramLoginStatus", Access::Public, get(telegram::status::<S>))
            .doc("auth", "Poll a Telegram sign-in (same browser only); `done` sets the session cookie")
            .query::<telegram::StatusQuery>()
            .returns::<TelegramStatus>(200, telegram::status_example)
            .errors(TELEGRAM_STATUS_ERRORS),
        Route::new(Method::Post, "/api/v1/webhooks/telegram", "telegramWebhook", Access::Public, post(telegram::webhook::<S>))
            .doc("auth", "Telegram bot webhook (secret header; not for browsers)")
            .no_csrf()
            .returns::<serde_json::Value>(200, telegram::webhook_example)
            .errors(TELEGRAM_WEBHOOK_ERRORS),
        Route::new(Method::Get, "/api/v1/auth/google/start", "startGoogleLogin", Access::Public, get(google::start::<S>))
            .doc("auth", "Start Google sign-in: 302 to Google (code flow, PKCE S256, state and nonce kept server-side) and sets the short-lived g_login binding cookie; 302 to the login page with error=google_unavailable when Google sign-in is off and error=rate_limited after too many starts")
            .query::<google::StartQuery>()
            .redirect()
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/auth/google/callback", "googleLoginCallback", Access::Public, get(google::callback::<S>))
            .doc("auth", "Google redirects back here; on success sets the session cookie and 302s to /panel/login/done (or back to the profile after a link); every failure is a 302 with an error code in the query, never a token")
            .query::<google::CallbackQuery>()
            .redirect()
            .errors(GOOGLE_CALLBACK_ERRORS)
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/auth/google/link", "startGoogleLink", Access::Authenticated, get(google::link_start::<S>))
            .doc("auth", "Start linking a Google account to the signed-in customer: 302 to Google; the other sessions end; the result returns to `next` (or the profile) with google=linked or google_error=<code>")
            .query::<google::StartQuery>()
            .redirect()
            .errors(GOOGLE_LINK_ERRORS)
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/me/google", "getMyGoogleLink", Access::Authenticated, get(google::status::<S>))
            .doc("auth", "Whether Google sign-in is on, whether a Google account is linked and whether it can be unlinked")
            .returns::<GoogleLinkStatus>(200, google::status_example)
            .errors(GOOGLE_STATUS_ERRORS),
        Route::new(Method::Delete, "/api/v1/me/google", "unlinkMyGoogle", Access::Authenticated, delete(google::unlink::<S>))
            .doc("auth", "Unlink the customer's Google account and end their other sessions; 409 last_sign_in_method when it is the only way left to sign in")
            .no_content()
            .errors(GOOGLE_UNLINK_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/auth/otp/verify", "verifyOtp", Access::Public, post(otp::verify::<S>))
            .doc("auth", "Check the code; signs in (first verify creates the account) and sets the session cookie")
            .body::<OtpVerify>()
            .returns::<Me>(200, me::me_example)
            .errors(VERIFY_ERRORS),
        Route::new(Method::Post, "/api/v1/me/contact/otp", "requestContactChangeOtp", Access::Authenticated, post(contact::request::<S>))
            .doc("auth", "Send a one-time code to a NEW phone or e-mail to change your own contact data; 403 kyc_locked at KYC level 2")
            .body::<OtpRequest>()
            .returns::<OtpRequested>(200, otp::requested_example)
            .errors(CONTACT_OTP_ERRORS),
        Route::new(Method::Post, "/api/v1/me/contact/verify", "verifyContactChange", Access::Authenticated, post(contact::verify::<S>))
            .doc("auth", "Check the code and replace your phone or e-mail with the new one; 403 kyc_locked at KYC level 2, 409 identifier_in_use")
            .body::<OtpVerify>()
            .returns::<Me>(200, me::me_example)
            .errors(CONTACT_VERIFY_ERRORS),
        Route::new(Method::Post, "/api/v1/me/deletion-request/otp", "requestDeletionOtp", Access::Authenticated, post(deletion::request_otp::<S>))
            .doc("auth", "Send the confirmation code for an account deletion request to one of your own verified contacts; refused up front while an open order, an unpaid invoice, a wallet balance or a reseller credit debt exists")
            .returns::<OtpRequested>(200, otp::requested_example)
            .errors(DELETION_OTP_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/me/deletion-request", "requestAccountDeletion", Access::Authenticated, post(deletion::create::<S>))
            .doc("auth", "Ask staff to delete your account: needs a fresh code from /me/deletion-request/otp; nothing is erased until staff approve. Refused (409, one code per reason) while an open order, an unpaid invoice, a wallet balance or a reseller credit debt exists")
            .body::<DeletionRequestCreate>()
            .returns::<DeletionRequestStatus>(201, deletion::status_example)
            .errors(DELETION_CREATE_ERRORS)
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/me/deletion-request", "getAccountDeletionRequest", Access::Authenticated, get(deletion::get::<S>))
            .doc("auth", "The state of your deletion request: none, pending or rejected (with the staff reason)")
            .returns::<DeletionRequestStatus>(200, deletion::status_example)
            .errors(DELETION_CUSTOMER_ERRORS)
            .no_mcp(),
        Route::new(Method::Delete, "/api/v1/me/deletion-request", "cancelAccountDeletionRequest", Access::Authenticated, delete(deletion::cancel::<S>))
            .doc("auth", "Withdraw your open deletion request; 404 when none is pending")
            .no_content()
            .errors(DELETION_CANCEL_ERRORS)
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/me/export", "exportMyData", Access::Authenticated, get(deletion::export::<S>))
            .doc("auth", "Download your own data as JSON (profile, orders, invoices, wallet ledger, tickets, KYC status without documents, saved cards masked); once per hour (429 with Retry-After)")
            .returns::<AccountExport>(200, deletion::export_example)
            .errors(EXPORT_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/auth/logout", "logout", Access::Authenticated, post(session::logout::<S>))
            .doc("auth", "End the current session")
            .describe("Revokes the cookie session the request came with and clears the session cookie. A request with an API token is 403 session_required, and the token stays valid.")
            .no_content(),
        Route::new(Method::Get, "/api/v1/me/sessions", "listMySessions", Access::Authenticated, get(devices::list::<S>))
            .doc("auth", "The caller's signed-in devices (active sessions), current first")
            .describe("Needs a cookie session: a request with an API token is 403 session_required. Unrevoked, unexpired sessions with device label, IP prefix and times; the current one first (`current: true`), then by last activity, at most 100.")
            .returns::<Vec<SessionView>>(200, devices::sessions_example),
        Route::new(Method::Post, "/api/v1/me/sessions/{id}/revoke", "revokeMySession", Access::Authenticated, post(devices::revoke::<S>))
            .doc("auth", "Sign out one of the caller's other devices (404 for any id that is not the caller's, 409 for the current one: use logout)")
            .no_content()
            .errors(REVOKE_SESSION_ERRORS)
            .no_mcp(),
        Route::new(Method::Delete, "/api/v1/me/sessions/{id}", "deleteMySession", Access::Authenticated, delete(devices::revoke::<S>))
            .doc("auth", "Sign out one of the caller's other devices (same as POST .../revoke; 404 for any id that is not the caller's, 409 for the current one)")
            .no_content()
            .errors(REVOKE_SESSION_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/me/sessions/revoke-others", "revokeMyOtherSessions", Access::Authenticated, post(devices::revoke_others::<S>))
            .doc("auth", "Sign out every device except this one")
            .describe("Needs a cookie session: a request with an API token is 403 session_required. Revokes every other session of the caller and answers how many; the current session stays signed in and API tokens are not touched. Also ends an open reset of a staff password.")
            .returns::<Revoked>(200, devices::revoked_example)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/auth/staff/login", "staffLogin", Access::Public, post(staff::login::<S>))
            .doc("auth", "Staff step 1: e-mail + password; answers with a TOTP challenge")
            .body::<StaffLogin>()
            .returns::<StaffChallenge>(200, staff::challenge_example)
            .errors(STAFF_ERRORS),
        Route::new(Method::Post, "/api/v1/auth/staff/totp", "staffTotp", Access::Public, post(staff::totp::<S>))
            .doc("auth", "Staff step 2: TOTP code; signs in and sets the session cookie")
            .body::<StaffTotp>()
            .returns::<Me>(200, me::me_example)
            .errors(TOTP_ERRORS),
        Route::new(Method::Post, "/api/v1/auth/staff/code/request", "requestStaffCode", Access::Public, post(staff_code::request::<S>))
            .doc("auth", "Send a sign-in code to the e-mail of a staff account; an unknown address gets the answer of a known one")
            .describe("The mail goes to an active staff account only, and its code works once, for 10 minutes. A new code ends the one asked for before from the same network. The limits are those of the other one-time codes to the address.")
            .body::<StaffCodeRequest>()
            .returns::<OtpRequested>(200, staff_code::requested_example)
            .errors(STAFF_CODE_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/auth/staff/code/verify", "verifyStaffCode", Access::Public, post(staff_code::verify::<S>))
            .doc("auth", "Staff step 1 with the code of the mail instead of the password; answers with a TOTP challenge")
            .describe("A code that is wrong, used or expired, and an account that may not sign in, are all 422 otp_invalid. The second step is the one after a password: TOTP or a passkey.")
            .body::<StaffCodeVerify>()
            .returns::<StaffChallenge>(200, staff::challenge_example)
            .errors(STAFF_CODE_VERIFY_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/auth/staff/password/forgot", "staffPasswordForgot", Access::Public, post(staff_password::forgot::<S>))
            .doc("auth", "Ask for a mail with a link to set a new staff password; an unknown address gets the answer of a known one")
            .describe("The mail goes to an active staff account only; its link works once, for 30 minutes, and ends the links before it. Three requests an hour per address and network, ten per address over all networks that the account was not used from before.")
            .body::<StaffPasswordForgot>()
            .no_content()
            .errors(PASSWORD_FORGOT_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/auth/staff/password/reset", "staffPasswordReset", Access::Public, post(staff_password::reset::<S>))
            .doc("auth", "Set a new staff password with the token of the mail; does not sign in")
            .describe("Ends every session, API token and open sign-in of the account. The authenticator stays, and the next sign-in asks for it. A token that is unknown, used or expired is 422 reset_token_invalid.")
            .body::<StaffPasswordReset>()
            .no_content()
            .errors(PASSWORD_RESET_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/auth/staff/webauthn/begin", "staffWebauthnBegin", Access::Public, post(webauthn::login_begin::<S>))
            .doc("auth", "Staff step 2 with a passkey or security key instead of TOTP: send the `challenge` of step 1; answers with the browser options for navigator.credentials.get (single use, 5 minutes)")
            .body::<webauthn::StaffPasskeyBegin>()
            .returns::<webauthn::PasskeyOptions>(200, webauthn::options_example)
            .errors(PASSKEY_LOGIN_BEGIN_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/auth/staff/webauthn/finish", "staffWebauthnFinish", Access::Public, post(webauthn::login_finish::<S>))
            .doc("auth", "Staff step 2 with a passkey: the browser's assertion; signs in and sets the session cookie. A wrong answer spends one of the 5 attempts of the sign-in")
            .body::<webauthn::StaffPasskeyFinish>()
            .returns::<Me>(200, me::me_example)
            .errors(PASSKEY_LOGIN_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/me/passkeys/register/begin", "beginMyPasskeyRegistration", Access::Authenticated, post(webauthn::register_begin::<S>))
            .doc("auth", "Start adding a passkey or security key (staff session only). Needs a fresh TOTP code; answers with the browser options for navigator.credentials.create (single use, 5 minutes, bound to this session)")
            .body::<webauthn::PasskeyStepUp>()
            .returns::<webauthn::PasskeyOptions>(200, webauthn::options_example)
            .errors(PASSKEY_REGISTER_BEGIN_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/me/passkeys/register/finish", "finishMyPasskeyRegistration", Access::Authenticated, post(webauthn::register_finish::<S>))
            .doc("auth", "Finish adding a passkey with the browser's attestation and a nickname (staff session only)")
            .body::<webauthn::PasskeyRegisterFinish>()
            .returns::<webauthn::PasskeyView>(201, webauthn::view_example)
            .errors(PASSKEY_REGISTER_ERRORS)
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/me/passkeys", "listMyPasskeys", Access::Authenticated, get(webauthn::list::<S>))
            .doc("auth", "Your passkeys: nickname, dates and backup flags, never key material (staff session only)")
            .returns::<webauthn::PasskeyList>(200, webauthn::list_example)
            .errors(PASSKEY_OWN_ERRORS)
            .no_mcp(),
        Route::new(Method::Patch, "/api/v1/me/passkeys/{id}", "renameMyPasskey", Access::Authenticated, patch(webauthn::rename::<S>))
            .doc("auth", "Rename one of your passkeys (staff session only)")
            .body::<webauthn::PasskeyRename>()
            .describe("Needs a staff cookie session (403 session_required otherwise). `nickname` is trimmed and must be 1 to 80 characters without control characters (422 field_required, field_too_long or field_invalid on `nickname`). A passkey of another account is 404 not_found, like a missing one.")
            .returns::<webauthn::PasskeyView>(200, webauthn::view_example)
            .errors(PASSKEY_OWN_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/me/passkeys/{id}/delete", "deleteMyPasskey", Access::Authenticated, post(webauthn::delete::<S>))
            .doc("auth", "Remove one of your passkeys (staff session only). Needs a fresh TOTP code; 409 last_second_factor if it would leave the account without a second factor")
            .body::<webauthn::PasskeyStepUp>()
            .no_content()
            .errors(PASSKEY_DELETE_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/me/api-tokens", "createMyApiToken", Access::Authenticated, post(api_tokens::create::<S>))
            .doc("auth", "Create an API token limited to a subset of your permissions; needs a fresh authenticator code; the secret is in this answer only (staff session only)")
            .body::<ApiTokenCreate>()
            .returns::<ApiTokenCreated>(201, api_tokens::created_example)
            .errors(TOKEN_CREATE_ERRORS)
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/me/api-tokens", "listMyApiTokens", Access::Authenticated, get(api_tokens::list::<S>))
            .doc("auth", "Your API tokens: prefix, scopes, last use and expiry, never the secret (staff session only)")
            .returns::<ApiTokenList>(200, api_tokens::list_example)
            .errors(TOKEN_SESSION_ERRORS)
            .no_mcp(),
        Route::new(Method::Delete, "/api/v1/me/api-tokens/{id}", "revokeMyApiToken", Access::Authenticated, delete(api_tokens::revoke::<S>))
            .doc("auth", "Revoke one of your API tokens (idempotent; staff session only)")
            .no_content()
            .errors(TOKEN_SESSION_ERRORS)
            .no_mcp(),
    ];
    routes.extend(admin::routes::<S>());
    routes
}
