//! Auth module: users and identities, OTP sign-in (first verify creates the account), cookie
//! sessions with double-submit CSRF, staff password + mandatory TOTP, roles and permissions.
//!
//! Contract: decisions.md §6, §8, §16, §19. Security notes:
//! - OTP codes are HMAC'ed with the server key, expire, are attempt-capped and rate limited; the
//!   request answer is the same for known and unknown identifiers.
//! - Staff API tokens (`pat_...`, decisions §41) authenticate as scopes ∩ the owner's current
//!   permissions and can never manage tokens.
//! - Session tokens are stored as SHA-256 only. Customer sessions never carry staff-role
//!   permissions; staff permissions need a session opened with password + TOTP.
//! - TOTP secrets are sealed (ChaCha20-Poly1305) with the server key; used steps cannot be replayed.

mod audit_source;
pub use audit_source::AuditService;
mod account;
mod admin;
mod api_tokens;
mod contact;
mod crypto;
mod deletion;
mod devices;
mod directory;
mod emergency;
mod google;
mod ident;
mod me;
mod messages;
mod model;
mod otp;
mod ratelimit;
mod roles;
mod sender;
mod session;
mod staff;
mod telegram;
mod webauthn;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::FromRef;
use kit_api::{Access, ErrorSpec, Method, Route};
use kit_db::{Db, Migration, ModuleMigrations};

pub use account::{CUSTOMER_REGISTERED, TELEGRAM_LINKED, TELEGRAM_UNLINKED};
pub use admin::{CONTACT_CHANGED_BY_STAFF, ContactNotices};
pub use api_tokens::{
    AUTH_NOT_DELEGABLE, ApiToken, ApiTokenCreate, ApiTokenCreated, ApiTokenList, TokenInfo,
};
pub use contact::CONTACT_CHANGED;
pub use deletion::{
    AccountExport, DeletionRequestCreate, DeletionRequestStatus, EXPORT_VERSION, ExportIdentity,
    ExportProfile,
};
pub use devices::{Revoked, SessionView};
pub use directory::UserDirectoryService;
pub use emergency::{
    CLI_ACTOR, StaffUnlocked, TotpReset, grant_staff_role, reset_staff_totp, revoke_staff_sessions,
    set_staff_password, unlock_staff,
};
pub use google::{
    CALLBACK_PATH as GOOGLE_CALLBACK_PATH, EgressGoogleHttp, GoogleConfig, GoogleHttp,
    GoogleLinkStatus, HttpReply,
};
pub use ident::{Identifier, normalize_email, normalize_phone};
pub use me::AVATAR_RETIRE_JOB;
pub use messages::MESSAGES;
pub use model::*;
pub use ratelimit::hit as rate_limit_hit;
pub use roles::{DefaultRole, RoleService, apply_default_roles};
pub use sender::{MemorySender, OtpSender};
pub use session::{CSRF_COOKIE, SESSION_COOKIE, SessionInfo, csrf_layer, session_layer};
pub use staff::{StaffCreated, create_staff};
pub use telegram::{TelegramConfig, TelegramStarted, TelegramStatus};
pub use webauthn::WebauthnConfig;

pub static MIGRATIONS: ModuleMigrations = ModuleMigrations {
    schema: "auth",
    items: &[
        Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        },
        Migration {
            version: 2,
            name: "telegram",
            sql: include_str!("../migrations/0002_telegram.sql"),
        },
        Migration {
            version: 3,
            name: "default_staff_roles",
            sql: include_str!("../migrations/0003_default_staff_roles.sql"),
        },
        Migration {
            version: 4,
            name: "reseller_role",
            sql: include_str!("../migrations/0004_reseller_role.sql"),
        },
        Migration {
            version: 5,
            name: "admin",
            sql: include_str!("../migrations/0005_admin.sql"),
        },
        Migration {
            version: 6,
            name: "api_tokens",
            sql: include_str!("../migrations/0006_api_tokens.sql"),
        },
        Migration {
            version: 7,
            name: "support_users_view",
            sql: include_str!("../migrations/0007_support_users_view.sql"),
        },
        Migration {
            version: 8,
            name: "otp_purpose",
            sql: include_str!("../migrations/0008_otp_purpose.sql"),
        },
        Migration {
            version: 9,
            name: "session_ip_prefix",
            sql: include_str!("../migrations/0009_session_ip_prefix.sql"),
        },
        Migration {
            version: 10,
            name: "google",
            sql: include_str!("../migrations/0010_google.sql"),
        },
        Migration {
            version: 11,
            name: "contact_notices",
            sql: include_str!("../migrations/0011_contact_notices.sql"),
        },
        Migration {
            version: 12,
            name: "deletion",
            sql: include_str!("../migrations/0012_deletion.sql"),
        },
        Migration {
            version: 13,
            name: "avatar",
            sql: include_str!("../migrations/0013_avatar.sql"),
        },
        Migration {
            version: 14,
            name: "webauthn",
            sql: include_str!("../migrations/0014_webauthn.sql"),
        },
        kit_db::Migration {
            version: 15,
            name: "sessions_last_seen",
            sql: include_str!("../migrations/0015_sessions_last_seen.sql"),
        },
    ],
    // New databases get today's schema with only the module's own roles (owner, customer).
    baseline: Some(kit_db::Baseline {
        upto: 14,
        sql: include_str!("../migrations/baseline_0014.sql"),
    }),
};

/// OTP policy.
#[derive(Debug, Clone)]
pub struct OtpPolicy {
    pub length: usize,
    pub ttl_seconds: i64,
    pub cooldown_seconds: i64,
    pub max_attempts: i32,
    pub per_identifier_per_hour: i64,
    pub per_ip_per_hour: i64,
    /// Development only: every code is this value (refused when `production`).
    pub fixed_code: Option<String>,
}

impl Default for OtpPolicy {
    fn default() -> Self {
        Self {
            length: 6,
            ttl_seconds: 120,
            cooldown_seconds: 60,
            max_attempts: 5,
            per_identifier_per_hour: 6,
            per_ip_per_hour: 30,
            fixed_code: None,
        }
    }
}

/// Module configuration (brand values come from config only). `Debug` hides the server key.
#[derive(Clone)]
pub struct AuthConfig {
    /// 32-byte server key: OTP HMAC and TOTP sealing. From a secret file/env in production.
    pub server_key: [u8; 32],
    pub production: bool,
    /// `Secure` attribute on cookies (off only for plain-http local dev).
    pub secure_cookies: bool,
    pub session_days: i64,
    pub otp: OtpPolicy,
    /// Customer OTP channels in priority order (`email`, `sms`); others answer 422
    /// `channel_unavailable`.
    pub otp_channels: Vec<String>,
    pub app: AppMeta,
    pub branding: Branding,
    pub locales: Vec<String>,
    pub features: BTreeMap<String, bool>,
    /// Every permission the API declares (granted to `all_perms` roles, listed in `/me`).
    pub known_permissions: Vec<String>,
    /// Header nginx sets with the client IP (never raw X-Forwarded-For).
    pub client_ip_header: String,
    /// Telegram bot sign-in; off when `None`.
    pub telegram: Option<TelegramConfig>,
}

impl std::fmt::Debug for AuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthConfig")
            .field("production", &self.production)
            .field("secure_cookies", &self.secure_cookies)
            .field("session_days", &self.session_days)
            .field("otp_channels", &self.otp_channels)
            .field("app", &self.app)
            .field("locales", &self.locales)
            .field("features", &self.features)
            .field("client_ip_header", &self.client_ip_header)
            .field("telegram", &self.telegram)
            .finish_non_exhaustive()
    }
}

pub(crate) struct Inner {
    pub db: Db,
    pub cfg: AuthConfig,
    pub sender: Arc<dyn OtpSender>,
    pub kyc: Option<Arc<dyn ports::kyc::KycPort>>,
    /// Google sign-in; off when `None` (decisions §63).
    pub google: Option<google::GoogleState>,
    /// Modules that hold customer data: deletion blockers, anonymisation, export (decisions §79).
    pub account_data: Vec<Arc<dyn ports::account::AccountDataPort>>,
    /// Checks and resolves the profile avatar (decisions §87); without it avatars cannot be set
    /// and `/me` shows none.
    pub media: Option<Arc<dyn ports::media::MediaLookupPort>>,
    /// Staff passkeys (decisions §99); off when `None`.
    pub webauthn: Option<webauthn_rs::Webauthn>,
    /// Telegram support channel (decisions §115); off when `None`.
    pub support: Option<telegram::SupportHook>,
    /// Catalogue descriptions of the app's permissions (auth's own are built in).
    pub permission_descriptions: Vec<(&'static str, &'static str)>,
    /// Permissions an API token may never carry, on top of [`AUTH_NOT_DELEGABLE`].
    pub not_delegable: Vec<&'static str>,
}

/// Shared module state; put it in the app state and implement `FromRef`.
#[derive(Clone)]
pub struct Auth(pub(crate) Arc<Inner>);

impl Auth {
    pub fn new(db: Db, cfg: AuthConfig, sender: Arc<dyn OtpSender>) -> Result<Self, String> {
        if cfg.production && cfg.otp.fixed_code.is_some() {
            return Err("fixed OTP code is not allowed in production".into());
        }
        if cfg
            .telegram
            .as_ref()
            .is_some_and(|t| t.webhook_secret.is_empty())
        {
            return Err("the Telegram webhook secret is empty".into());
        }
        if cfg.production && !cfg.secure_cookies {
            return Err("secure cookies are required in production".into());
        }
        Ok(Self(Arc::new(Inner {
            db,
            cfg,
            sender,
            kyc: None,
            google: None,
            account_data: Vec::new(),
            media: None,
            webauthn: None,
            support: None,
            permission_descriptions: Vec::new(),
            not_delegable: Vec::new(),
        })))
    }

    /// Descriptions the permission catalogue shows for the app's permissions (auth's own are
    /// built in). Call while building the state, before cloning.
    pub fn with_permission_descriptions(
        mut self,
        descriptions: &[(&'static str, &'static str)],
    ) -> Self {
        self.building("with_permission_descriptions")
            .permission_descriptions
            .extend_from_slice(descriptions);
        self
    }

    /// Permissions an API token may never carry, on top of [`AUTH_NOT_DELEGABLE`]: areas that are
    /// personal or customer-facing rather than staff work (security: a token that could carry
    /// them would act as the person). Call while building the state, before cloning.
    ///
    /// # Panics
    /// When the state was already cloned (the setting would not reach the clones).
    pub fn with_not_delegable(mut self, perms: &[&'static str]) -> Self {
        self.building("with_not_delegable")
            .not_delegable
            .extend_from_slice(perms);
        self
    }

    /// The state while it is being built. A builder call after the state was cloned would change
    /// nothing for the clones (security settings among them), so it panics at startup instead.
    fn building(&mut self, call: &str) -> &mut Inner {
        match Arc::get_mut(&mut self.0) {
            Some(inner) => inner,
            None => panic!("Auth::{call} must be called before the state is cloned"),
        }
    }

    /// Whether an API token may never carry `perm` ([`AUTH_NOT_DELEGABLE`] plus the app's), so
    /// an app can assert its setup.
    pub fn not_delegable(&self, perm: &str) -> bool {
        AUTH_NOT_DELEGABLE.contains(&perm) || self.0.not_delegable.contains(&perm)
    }

    /// The catalogue description of `perm`: auth's own first, then the app's.
    pub(crate) fn permission_description(&self, perm: &str) -> Option<&'static str> {
        admin::DESCRIPTIONS
            .iter()
            .chain(self.0.permission_descriptions.iter())
            .find(|(k, _)| *k == perm)
            .map(|(_, d)| *d)
    }

    /// Locks the phone and e-mail of a user at KYC level 2 against self-service changes (403
    /// `kyc_locked`); a failing port refuses too (503 `kyc_unavailable`). Without this call
    /// nothing is locked (tests, development). Call while building the state, before cloning.
    pub fn with_kyc(mut self, kyc: Arc<dyn ports::kyc::KycPort>) -> Self {
        self.building("with_kyc").kyc = Some(kyc);
        self
    }

    /// Turns on Google sign-in (customers only; decisions §63). `http` reaches Google: kit-egress
    /// in production ([`EgressGoogleHttp`]), a fake IdP in tests. Without this call every Google
    /// route answers 503 `google_unavailable` and `GET /public/config` says `auth.google = false`.
    /// Call while building the state, before cloning.
    pub fn with_google(
        mut self,
        cfg: GoogleConfig,
        http: Arc<dyn GoogleHttp>,
    ) -> Result<Self, String> {
        cfg.validate(self.0.cfg.production)?;
        let inner = Arc::get_mut(&mut self.0)
            .ok_or("with_google must be called before the state is cloned")?;
        inner.google = Some(google::GoogleState::new(cfg, http));
        Ok(self)
    }

    /// Turns on the profile avatar (decisions §87): `PATCH /me` may set an `avatar` upload of the
    /// caller and `/me` shows its public URL. Call while building the state, before cloning.
    pub fn with_media(mut self, media: Arc<dyn ports::media::MediaLookupPort>) -> Self {
        self.building("with_media").media = Some(media);
        self
    }

    /// Turns on the Telegram support channel (decisions §115): private bot messages other than
    /// the `/start <token>` sign-in go to `port` (the ticket module). `login_url` is the page where
    /// a customer signs in with Telegram; the bot sends it to a sender whose Telegram is not linked.
    /// Needs `AuthConfig.telegram`; without it the webhook does not exist. Call while building
    /// the state, before cloning.
    pub fn with_support(
        mut self,
        port: Arc<dyn ports::support::SupportChannelPort>,
        login_url: Option<String>,
    ) -> Self {
        self.building("with_support").support = Some(telegram::SupportHook { port, login_url });
        self
    }

    /// Turns on staff passkeys (decisions §99). Without this call every passkey route answers 503
    /// `webauthn_unavailable` and staff sign in with TOTP only. Call while building the state,
    /// before cloning.
    pub fn with_webauthn(mut self, cfg: &WebauthnConfig) -> Result<Self, String> {
        let wa = cfg.build(self.0.cfg.production)?;
        let inner = Arc::get_mut(&mut self.0)
            .ok_or("with_webauthn must be called before the state is cloned")?;
        inner.webauthn = Some(wa);
        Ok(self)
    }

    pub fn db(&self) -> &Db {
        &self.0.db
    }

    pub fn config(&self) -> &AuthConfig {
        &self.0.cfg
    }
}

/// Permissions this module checks or grants in the panel.
pub const PERMISSIONS: &[&str] = &[
    "admin.access",
    "users.view",
    "users.manage",
    // Replace a customer's phone or e-mail (decisions §64); in no seeded role.
    "users.contact.manage",
    // Approve or reject account deletion requests (decisions §79); in no seeded role.
    "users.delete.manage",
    "staff.manage",
    "roles.manage",
];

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
const PASSKEY_STEP_UP_ERRORS: &[ErrorSpec] = &[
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

const GOOGLE_START_ERRORS: &[ErrorSpec] = &[ErrorSpec {
    status: 503,
    code: "google_unavailable",
}];
const GOOGLE_LINK_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "customer_session_required",
    },
    ErrorSpec {
        status: 503,
        code: "google_unavailable",
    },
];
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

const REVOKE_SESSION_ERRORS: &[ErrorSpec] = &[ErrorSpec {
    status: 409,
    code: "session_current",
}];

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
            .describe("Needs a cookie session: a request with an API token is 401 not_authenticated. The answer follows the session kind (customer or staff), and the apps load it after sign-in to decide what to show.")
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
            .returns::<serde_json::Value>(200, telegram::webhook_example),
        Route::new(Method::Get, "/api/v1/auth/google/start", "startGoogleLogin", Access::Public, get(google::start::<S>))
            .doc("auth", "Start Google sign-in: 302 to Google (code flow, PKCE S256, state and nonce kept server-side) and sets the short-lived g_login binding cookie; 503 when Google sign-in is off")
            .query::<google::StartQuery>()
            .redirect()
            .errors(GOOGLE_START_ERRORS)
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/auth/google/callback", "googleLoginCallback", Access::Public, get(google::callback::<S>))
            .doc("auth", "Google redirects back here; on success sets the session cookie and 302s to /panel/login/done (or back to the profile after a link); every failure is a 302 with an error code in the query, never a token")
            .query::<google::CallbackQuery>()
            .redirect()
            .errors(GOOGLE_START_ERRORS)
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/auth/google/link", "startGoogleLink", Access::Authenticated, get(google::link_start::<S>))
            .doc("auth", "Start linking a Google account to the signed-in customer: 302 to Google; the result returns to `next` (or the profile) with google=linked or google_error=<code>")
            .query::<google::StartQuery>()
            .redirect()
            .errors(GOOGLE_LINK_ERRORS)
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/me/google", "getMyGoogleLink", Access::Authenticated, get(google::status::<S>))
            .doc("auth", "Whether Google sign-in is on, whether a Google account is linked and whether it can be unlinked")
            .returns::<GoogleLinkStatus>(200, google::status_example)
            .errors(GOOGLE_STATUS_ERRORS),
        Route::new(Method::Delete, "/api/v1/me/google", "unlinkMyGoogle", Access::Authenticated, delete(google::unlink::<S>))
            .doc("auth", "Unlink the customer's Google account; 409 last_sign_in_method when it is the only way left to sign in")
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
            .describe("Revokes the cookie session the request came with and clears the session cookie. A request authenticated by an API token has no session to end: it still answers 204, and the token stays valid.")
            .no_content(),
        Route::new(Method::Get, "/api/v1/me/sessions", "listMySessions", Access::Authenticated, get(devices::list::<S>))
            .doc("auth", "The caller's signed-in devices (active sessions), current first")
            .describe("Needs a cookie session: a request with an API token is 401 not_authenticated. Unrevoked, unexpired sessions with device label, IP prefix and times; the current one first (`current: true`), then by last activity, at most 100.")
            .returns::<Vec<SessionView>>(200, devices::sessions_example),
        Route::new(Method::Post, "/api/v1/me/sessions/{id}/revoke", "revokeMySession", Access::Authenticated, post(devices::revoke::<S>))
            .doc("auth", "Sign out one of the caller's other devices (409 for the current one: use logout)")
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
            .describe("Needs a cookie session: a request with an API token is 401 not_authenticated. Revokes every other session of the caller and answers how many; the current session stays signed in and API tokens are not touched.")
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
        Route::new(Method::Post, "/api/v1/auth/staff/webauthn/begin", "staffWebauthnBegin", Access::Public, post(webauthn::login_begin::<S>))
            .doc("auth", "Staff step 2 with a passkey or security key instead of TOTP: send the password-step `challenge`; answers with the browser options for navigator.credentials.get (single use, 5 minutes)")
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
            .errors(PASSKEY_STEP_UP_ERRORS)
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
            .doc("auth", "Create an API token limited to a subset of your permissions; the secret is in this answer only (staff session only)")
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
