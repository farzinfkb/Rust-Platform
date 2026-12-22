//! API bodies (names match the FrontEnd stand-in schema).

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AppMeta {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Branding {
    pub name: String,
    pub logo: Option<String>,
}

/// Public, cacheable site configuration.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PublicConfig {
    pub app: AppMeta,
    pub branding: Branding,
    /// Languages the site and the panel offer; the first is the default.
    pub locales: Vec<String>,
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

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct MeUser {
    pub id: String,
    /// Display name, or the masked identifier when the user has not set one.
    pub name: String,
    pub email: Option<String>,
    pub phone: Option<String>,
    /// Public URL of the profile picture; `null` when none is set (or storage is off).
    pub avatar: Option<String>,
    /// Id of the `avatar` upload behind `avatar` (decisions §87); `null` exactly when `avatar` is.
    pub avatar_media_id: Option<String>,
    pub locale: Option<String>,
}

/// Unread counters for shell badges.
#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct Counters {
    pub notifications: i64,
    pub tickets: i64,
}

/// api-contract.md §2 plus additive `counters`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Me {
    pub user: MeUser,
    pub roles: Vec<String>,
    /// Dot-form permissions (`orders.view`); the panel builds navigation from these.
    pub permissions: Vec<String>,
    pub features: BTreeMap<String, bool>,
    pub app: AppMeta,
    pub branding: Branding,
    pub counters: Counters,
    /// Kind of the session this answer was built for: `customer` or `staff`. Customer-only
    /// actions (contact change) are hidden in staff sessions. Optional in the schema so older
    /// clients and mocks stay valid.
    #[serde(default)]
    pub session_kind: String,
}

/// A phone number or an e-mail address as typed; the server normalizes digits, case and spaces.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum OtpIdentifier {
    Phone { phone: String },
    Email { email: String },
}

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
    #[serde(flatten)]
    pub identifier: OtpIdentifier,
    pub code: String,
}

#[derive(Clone, Deserialize, JsonSchema)]
pub struct StaffLogin {
    pub email: String,
    pub password: String,
}

/// Password accepted; send the TOTP code with this challenge within 5 minutes.
#[derive(Clone, Serialize, JsonSchema)]
pub struct StaffChallenge {
    pub totp_required: bool,
    pub challenge: String,
    /// The account has a passkey and passkeys are on: `POST /auth/staff/webauthn/begin` with
    /// this `challenge` is an alternative to the TOTP code (decisions §99). Absent means false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub webauthn_available: bool,
}

#[derive(Clone, Deserialize, JsonSchema)]
pub struct StaffTotp {
    pub challenge: String,
    pub code: String,
}

/// `PATCH /me`: the only fields a user may edit themselves. Anything else is a 422.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfilePatch {
    /// Trimmed, 1 to 64 characters, no control characters. Absent or `null` leaves it unchanged.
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

redacted_debug! {
    OtpVerify {}
    StaffLogin {}
    StaffChallenge { totp_required, webauthn_available }
    StaffTotp {}
}
