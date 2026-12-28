//! API bodies (names match the FrontEnd stand-in schema).

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Which application is answering.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AppMeta {
    /// Name of the application.
    pub name: String,
    /// Version of the application.
    pub version: String,
}

/// How the site presents itself.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Branding {
    /// Display name of the site.
    pub name: String,
    /// Logo of the site as configured on the server; `null` when none is set.
    pub logo: Option<String>,
}

/// Public, cacheable site configuration.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PublicConfig {
    /// Which application is answering.
    pub app: AppMeta,
    /// How the site presents itself.
    pub branding: Branding,
    /// Languages the site and the panel offer; the first is the default.
    pub locales: Vec<String>,
    /// Which ways of signing in are available.
    pub auth: AuthPublic,
}

/// Sign-in options the clients may offer.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AuthPublic {
    /// Customer OTP channels (`email`, `sms`), highest priority first. A request on a channel
    /// that is not listed answers 422 `channel_unavailable`.
    pub otp_channels: Vec<String>,
    /// Telegram bot sign-in (`/auth/telegram/start`) is configured.
    pub telegram: bool,
    /// Google sign-in (`GET /auth/google/start`) is configured. Optional in the schema so older
    /// clients and mocks stay valid.
    #[serde(default)]
    pub google: bool,
}

/// The signed-in user.
#[derive(Clone, Serialize, JsonSchema)]
pub struct MeUser {
    /// Id of the user (a UUID).
    pub id: String,
    /// Display name, or the masked identifier when the user has not set one.
    pub name: String,
    /// Verified e-mail address; `null` when the account has none.
    pub email: Option<String>,
    /// Verified mobile number in local form (`09...`); `null` when the account has none.
    pub phone: Option<String>,
    /// Public URL of the profile picture; `null` when none is set (or storage is off).
    pub avatar: Option<String>,
    /// Id of the `avatar` upload behind `avatar`; `null` exactly when `avatar` is.
    pub avatar_media_id: Option<String>,
    /// Preferred language (`fa`, `en` or `ar`); `null` when none is chosen.
    pub locale: Option<String>,
}

/// Unread counters for shell badges.
#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct Counters {
    /// Unread notifications. This endpoint currently always reports 0.
    pub notifications: i64,
    /// Unread tickets. This endpoint currently always reports 0.
    pub tickets: i64,
}

/// The answer of `GET /me`: the user, what the session may do and the app's settings.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Me {
    /// Who is signed in.
    pub user: MeUser,
    /// Names of the roles in effect for this session. Staff roles appear only in staff sessions.
    pub roles: Vec<String>,
    /// Dot-form permissions (`orders.view`); the panel builds navigation from these.
    pub permissions: Vec<String>,
    /// Feature flags of the site, by name.
    pub features: BTreeMap<String, bool>,
    /// Which application is answering.
    pub app: AppMeta,
    /// How the site presents itself.
    pub branding: Branding,
    /// Numbers for unread badges.
    pub counters: Counters,
    /// Kind of the session this answer was built for: `customer` or `staff`. Customer-only
    /// actions (contact change) are hidden in staff sessions. Optional in the schema so older
    /// clients and mocks stay valid.
    #[serde(default)]
    pub session_kind: String,
}

/// A phone number or an e-mail address as typed; the server normalizes digits, case and spaces.
#[derive(Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum OtpIdentifier {
    /// Sign in with a mobile number. If a body carries both `phone` and `email`, this one is used.
    Phone {
        /// Iranian mobile number, such as `09121234567` or `+989121234567`.
        phone: String,
    },
    /// Sign in with an e-mail address.
    Email {
        /// E-mail address.
        email: String,
    },
}

/// Body of a request for a one-time code.
pub type OtpRequest = OtpIdentifier;

/// The same generic answer for a known and an unknown identifier.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct OtpRequested {
    /// Seconds before another code may be asked for.
    pub cooldown_seconds: i64,
    /// Seconds the code stays valid.
    pub expires_in: i64,
    /// Number of digits of the code.
    pub length: usize,
    /// Where the code went: `sms` or `email`.
    pub channel: String,
}

/// The first verify of an identifier creates the account.
#[derive(Clone, Deserialize, JsonSchema)]
pub struct OtpVerify {
    /// The phone number or e-mail address the code was requested for.
    #[serde(flatten)]
    pub identifier: OtpIdentifier,
    /// The code that was sent. Persian and Arabic-Indic digits are accepted.
    pub code: String,
}

/// First step of staff sign-in.
#[derive(Clone, Deserialize, JsonSchema)]
pub struct StaffLogin {
    /// E-mail address of the staff account.
    pub email: String,
    /// Password of the staff account.
    pub password: String,
}

/// Asks for a mail with a link to set a new password.
#[derive(Clone, Deserialize, JsonSchema)]
pub struct StaffPasswordForgot {
    /// E-mail address of the staff account.
    pub email: String,
}

/// Asks for a sign-in code by e-mail.
#[derive(Clone, Deserialize, JsonSchema)]
pub struct StaffCodeRequest {
    /// E-mail address of the staff account.
    pub email: String,
}

/// First step of staff sign-in with a code in place of the password.
#[derive(Clone, Deserialize, JsonSchema)]
pub struct StaffCodeVerify {
    /// E-mail address the code was asked for.
    pub email: String,
    /// The code of the mail. Persian and Arabic-Indic digits are accepted.
    pub code: String,
}

/// Sets a new password with the token of the mail.
#[derive(Clone, Deserialize, JsonSchema)]
pub struct StaffPasswordReset {
    /// The token of the link; it works once, for 30 minutes.
    pub token: String,
    /// The new password: 12 characters or more.
    pub new_password: String,
}

/// First step accepted; send the TOTP code with this challenge within 5 minutes.
#[derive(Clone, Serialize, JsonSchema)]
pub struct StaffChallenge {
    /// A second factor is needed to finish signing in; currently always `true`.
    pub totp_required: bool,
    /// Opaque value to send with the second step. It expires after 5 minutes and allows a limited
    /// number of wrong attempts.
    pub challenge: String,
    /// The account has a passkey and passkeys are on: `POST /auth/staff/webauthn/begin` with
    /// this `challenge` is an alternative to the TOTP code. Absent means false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub webauthn_available: bool,
}

/// Second step of staff sign-in with an authenticator code.
#[derive(Clone, Deserialize, JsonSchema)]
pub struct StaffTotp {
    /// The `challenge` returned by the first step.
    pub challenge: String,
    /// Current 6-digit code of the authenticator app; Persian and Arabic-Indic digits are accepted. A
    /// code works only once.
    pub code: String,
}

/// `PATCH /me`: the only fields a user may edit themselves. Anything else is a 422.
#[derive(Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfilePatch {
    /// Trimmed, 1 to 64 characters, no control or invisible characters and none that change the
    /// direction of the text. Absent or `null` leaves it unchanged.
    pub display_name: Option<String>,
    /// `fa`, `en` or `ar`. Absent or `null` leaves it unchanged.
    pub locale: Option<String>,
    /// Id of an own, finished upload of purpose `avatar` (see `POST /media`). Absent leaves the
    /// avatar, `null` removes it. Anything unusable (not yours, unknown, unfinished, deleted,
    /// another purpose, malformed) is the same 422 `field_invalid` on this field.
    #[serde(default, deserialize_with = "present")]
    #[schemars(schema_with = "nullable_uuid")]
    pub avatar_media_id: Option<Option<String>>,
}

fn nullable_uuid(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type": ["string", "null"], "format": "uuid"})
}

/// Keeps "absent" apart from `null`: a present field (even `null`) becomes `Some(..)`.
fn present<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// `Debug` without the credentials: these types must never reach a log in full.
macro_rules! redacted_debug {
    ($($t:ident { $($shown:ident),* })*) => {$(
        impl std::fmt::Debug for $t {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($t))
                    $(.field(stringify!($shown), &self.$shown))*
                    .finish_non_exhaustive()
            }
        }
    )*};
}

pub(crate) use redacted_debug;

impl std::fmt::Debug for OtpIdentifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Phone { .. } => "Phone { .. }",
            Self::Email { .. } => "Email { .. }",
        })
    }
}

redacted_debug! {
    MeUser { id }
    OtpVerify {}
    StaffLogin {}
    StaffChallenge { totp_required, webauthn_available }
    StaffTotp {}
    StaffCodeRequest {}
    StaffCodeVerify {}
    StaffPasswordForgot {}
    StaffPasswordReset {}
    ProfilePatch { locale }
}
