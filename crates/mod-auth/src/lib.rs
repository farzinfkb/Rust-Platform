//! Auth module: users and identities, OTP sign-in (first verify creates the account), cookie
//! sessions with double-submit CSRF, staff password + second factor, roles and permissions.
//!
//! Security notes:
//! - OTP codes are HMAC'ed with the server key, expire, are attempt-capped and rate limited; the
//!   request answer is the same for known and unknown identifiers (except once the limit over all
//!   networks is used up: a network the account was used from still gets a code).
//! - Staff API tokens (`pat_...`) authenticate as scopes ∩ the owner's current
//!   permissions and can never manage tokens.
//! - Session tokens are stored as SHA-256 only. Customer sessions never carry staff-role
//!   permissions; staff permissions need a session opened with a password and a
//!   second factor (TOTP or passkey), or by a host that was allowed to
//!   ([`Auth::with_host_staff_sessions`]).
//! - TOTP secrets are sealed (ChaCha20-Poly1305) with a key derived from the server key and bound
//!   to their account; used steps cannot be replayed.
//! - A session ends after some days without use and, in any case, at its maximum age
//!   ([`SessionLimits`]).
//! - Rate-limit keys hold keyed hashes, never an address, a phone number or an e-mail.
//! - Hosts schedule [`prune`] (daily) to delete what is dead.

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
mod member;
mod messages;
mod model;
mod otp;
mod prune;
mod ratelimit;
mod roles;
mod routes;
mod search;
mod sender;
mod session;
mod staff;
mod staff_code;
mod staff_email;
mod staff_first_factor;
mod staff_link;
mod staff_password;
mod staff_totp;
mod telegram;
mod webauthn;

use std::collections::BTreeMap;
use std::sync::Arc;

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
    CLI_ACTOR, StaffUnlocked, TotpReset, change_staff_email, grant_staff_role, reset_staff_totp,
    revoke_staff_sessions, set_staff_password, unlock_staff,
};
pub use google::{
    CALLBACK_PATH as GOOGLE_CALLBACK_PATH, EgressGoogleHttp, GoogleConfig, GoogleHttp,
    GoogleLinkStatus, HttpReply,
};
pub use ident::{Identifier, normalize_email, normalize_phone};
pub use me::AVATAR_RETIRE_JOB;
pub use member::{
    BackupCodes, MEMBER_DEVICE_COOKIE, MEMBER_PASSWORD_RESET_REQUESTED, MEMBER_SECOND_STEP_LOCKED,
    MemberAuth, MemberPassword, MemberPasswordMail, MemberSession, MemberSignIn,
    MemberTotpEnrolment, MemberTotpStatus, SecondProof,
};
pub use messages::MESSAGES;
pub use model::*;
pub use prune::{Pruned, prune};
pub use ratelimit::hit as rate_limit_hit;
pub use roles::{DefaultRole, RoleService, apply_default_roles};
pub use routes::routes;
pub use sender::{MemorySender, OtpSender};
pub use session::{CSRF_COOKIE, SESSION_COOKIE, SessionInfo, csrf_layer, session_layer};
pub use staff::{SECOND_FACTOR_LOCKED, StaffCreated, create_staff};
pub use staff_code::{STAFF_CODE_REQUESTED, StaffCodeMail, StaffCodeMailer, send_staff_code};
pub use staff_first_factor::{
    StaffSession, end_staff_sessions, open_staff_session, open_staff_sign_in,
    staff_credentials_changed_at,
};
pub use staff_link::{
    OpenStaffSession, confirm_staff_password, confirm_staff_totp, lock_open_staff_session,
};
pub use staff_password::{
    STAFF_PASSWORD_CHANGED, STAFF_PASSWORD_RESET_REQUESTED, StaffPasswordMail, StaffPasswordMailer,
    send_staff_password_reset,
};
pub use staff_totp::STAFF_TOTP_RESET;
pub use telegram::{TelegramConfig, TelegramStarted, TelegramStatus};
pub use webauthn::WebauthnConfig;

/// Permissions this module checks or grants in the panel.
pub const PERMISSIONS: &[&str] = &[
    "admin.access",
    "users.view",
    "users.manage",
    // Replace a customer's phone or e-mail; in no seeded role.
    "users.contact.manage",
    // Approve or reject account deletion requests; in no seeded role.
    "users.delete.manage",
    "staff.manage",
    "roles.manage",
];

/// Migrations of the `auth` schema, to be registered with the app's migration runner. A new
/// database starts from a baseline snapshot and applies only the migrations after it.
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
        Migration {
            version: 15,
            name: "sessions_last_seen",
            sql: include_str!("../migrations/0015_sessions_last_seen.sql"),
        },
        Migration {
            version: 16,
            name: "sign_in_hardening",
            sql: include_str!("../migrations/0016_sign_in_hardening.sql"),
        },
        Migration {
            version: 17,
            name: "sessions_expiry",
            sql: include_str!("../migrations/0017_sessions_expiry.sql"),
        },
        Migration {
            version: 18,
            name: "otp_challenges_user",
            sql: include_str!("../migrations/0018_otp_challenges_user.sql"),
        },
        Migration {
            version: 19,
            name: "otp_challenges_expiry",
            sql: include_str!("../migrations/0019_otp_challenges_expiry.sql"),
        },
        Migration {
            version: 20,
            name: "rate_limits_window",
            sql: include_str!("../migrations/0020_rate_limits_window.sql"),
        },
        Migration {
            version: 21,
            name: "users_name_words",
            sql: include_str!("../migrations/0021_users_name_words.sql"),
        },
        Migration {
            version: 22,
            name: "identities_email_words",
            sql: include_str!("../migrations/0022_identities_email_words.sql"),
        },
        Migration {
            version: 23,
            name: "identities_phone_start",
            sql: include_str!("../migrations/0023_identities_phone_start.sql"),
        },
        Migration {
            version: 24,
            name: "identities_phone_end",
            sql: include_str!("../migrations/0024_identities_phone_end.sql"),
        },
        Migration {
            version: 25,
            name: "admin_audit_actor",
            sql: include_str!("../migrations/0025_admin_audit_actor.sql"),
        },
        Migration {
            version: 26,
            name: "users_recent",
            sql: include_str!("../migrations/0026_users_recent.sql"),
        },
        Migration {
            version: 27,
            name: "admin_audit_action",
            sql: include_str!("../migrations/0027_admin_audit_action.sql"),
        },
        Migration {
            version: 28,
            name: "rate_limits_prefix",
            sql: include_str!("../migrations/0028_rate_limits_prefix.sql"),
        },
        Migration {
            version: 29,
            name: "user_roles_role",
            sql: include_str!("../migrations/0029_user_roles_role.sql"),
        },
        Migration {
            version: 30,
            name: "users_not_active",
            sql: include_str!("../migrations/0030_users_not_active.sql"),
        },
        Migration {
            version: 31,
            name: "google_logins_user",
            sql: include_str!("../migrations/0031_google_logins_user.sql"),
        },
        Migration {
            version: 32,
            name: "staff_password_reset",
            sql: include_str!("../migrations/0032_staff_password_reset.sql"),
        },
        Migration {
            version: 33,
            name: "sign_in_method",
            sql: include_str!("../migrations/0033_sign_in_method.sql"),
        },
        Migration {
            version: 34,
            name: "staff_password_changed",
            sql: include_str!("../migrations/0034_staff_password_changed.sql"),
        },
        Migration {
            version: 35,
            name: "users_avatar",
            sql: include_str!("../migrations/0035_users_avatar.sql"),
        },
        Migration {
            version: 36,
            name: "member_passwords",
            sql: include_str!("../migrations/0036_member_passwords.sql"),
        },
        Migration {
            version: 37,
            name: "staff_code",
            sql: include_str!("../migrations/0037_staff_code.sql"),
        },
    ],
    // New databases get today's schema with only the module's own roles (owner, customer).
    baseline: Some(kit_db::Baseline {
        upto: 14,
        sql: include_str!("../migrations/baseline_0014.sql"),
    }),
};

/// OTP policy. Besides these limits, a network unknown to the account gets 10 wrong codes a day for one
/// identifier, and all such networks together 100 comparisons with an open code.
#[derive(Debug, Clone)]
pub struct OtpPolicy {
    /// Number of digits of a generated code.
    pub length: usize,
    /// Seconds a code stays valid.
    pub ttl_seconds: i64,
    /// Seconds before another code can be requested for the same identifier from the same network.
    pub cooldown_seconds: i64,
    /// Wrong entries after which a code is dead. Entries from the network that asked for the code
    /// and entries from all others are counted apart, so a stranger cannot use up the owner's.
    pub max_attempts: i32,
    /// Code requests allowed for one identifier per one-hour window from one network (IPv4 `/24`,
    /// IPv6 `/48`); from all networks but those the account's stored sessions were last used from, three times as many
    /// together.
    pub per_identifier_per_hour: i64,
    /// Code requests allowed from one client IP per one-hour window. Code checks get their own
    /// limit of four times this value.
    pub per_ip_per_hour: i64,
    /// Development only: every code is this value (refused when `production`).
    pub fixed_code: Option<String>,
}

/// Fewer digits can be guessed within the attempt limits; zero would accept an empty code.
const MIN_CODE_DIGITS: usize = 4;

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
    /// Enables the startup checks for a live deployment: a fixed OTP code and non-`Secure` cookies
    /// are refused, and Google sign-in and passkeys require https URLs.
    pub production: bool,
    /// `Secure` attribute on cookies (off only for plain-http local dev).
    pub secure_cookies: bool,
    /// Days a session lives without being used. The expiry moves forward while the session is in use, up
    /// to its maximum age ([`SessionLimits`]), which is also the `Max-Age` of the cookie.
    pub session_days: i64,
    /// One-time code rules.
    pub otp: OtpPolicy,
    /// Customer OTP channels in priority order (`email`, `sms`); others answer 422
    /// `channel_unavailable`.
    pub otp_channels: Vec<String>,
    /// Name and version reported to clients in `/public/config` and `/me`.
    pub app: AppMeta,
    /// Name and logo reported to clients; the name is also the issuer shown in authenticator apps.
    pub branding: Branding,
    /// Languages reported to clients, the default first. `PATCH /me` accepts `fa`, `en` and `ar`
    /// whatever is listed here.
    pub locales: Vec<String>,
    /// Feature flags passed to clients in `/me`; the module does not act on them.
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

/// The longest a session can live after its sign-in, however busy it is. Without it a stolen cookie
/// that is used once a month never dies. See [`Auth::with_session_limits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionLimits {
    /// Days for a customer session; default 90.
    pub customer_max_days: i64,
    /// Days for a staff session; default 7.
    pub staff_max_days: i64,
}

impl Default for SessionLimits {
    fn default() -> Self {
        Self {
            customer_max_days: 90,
            staff_max_days: 7,
        }
    }
}

impl SessionLimits {
    pub(crate) fn max_days(self, kind: &str) -> i64 {
        if kind == "staff" {
            self.staff_max_days
        } else {
            self.customer_max_days
        }
    }
}

pub(crate) struct Inner {
    pub db: Db,
    pub cfg: AuthConfig,
    pub sender: Arc<dyn OtpSender>,
    pub session_limits: SessionLimits,
    pub kyc: Option<Arc<dyn ports::kyc::KycPort>>,
    /// Google sign-in; off when `None`.
    pub google: Option<google::GoogleState>,
    /// Modules that hold customer data: deletion blockers, anonymisation, export.
    pub account_data: Vec<Arc<dyn ports::account::AccountDataPort>>,
    /// Checks and resolves the profile avatar; without it avatars cannot be set
    /// and `/me` shows none.
    pub media: Option<Arc<dyn ports::media::MediaLookupPort>>,
    /// Staff passkeys; off when `None`.
    pub webauthn: Option<webauthn_rs::Webauthn>,
    /// Sends the link for a new staff password; the routes are off when `None`.
    pub staff_password_mailer: Option<Arc<dyn StaffPasswordMailer>>,
    /// Sends the sign-in codes of staff; the routes are off when `None`.
    pub staff_code_mailer: Option<Arc<dyn StaffCodeMailer>>,
    /// The host may open staff sessions without a second factor.
    pub host_staff_sessions: bool,
    /// The bot is there for support only.
    pub telegram_sign_in_off: bool,
    /// Telegram support channel; off when `None`.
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
    /// Builds the module state with every optional integration off; add them with the `with_*`
    /// methods before the state is cloned. `sender` delivers the one-time codes.
    ///
    /// # Errors
    /// When `cfg` is unsafe: a fixed OTP code or non-secure cookies in production, codes of fewer
    /// than four digits, a code lifetime, attempt limit or session length below one, or a
    /// Telegram configuration with an empty webhook secret.
    pub fn new(db: Db, cfg: AuthConfig, sender: Arc<dyn OtpSender>) -> Result<Self, String> {
        if cfg.production && cfg.otp.fixed_code.is_some() {
            return Err("fixed OTP code is not allowed in production".into());
        }
        if cfg.otp.length < MIN_CODE_DIGITS {
            return Err(format!(
                "one-time codes need at least {MIN_CODE_DIGITS} digits"
            ));
        }
        if cfg.otp.ttl_seconds < 1 || cfg.otp.max_attempts < 1 {
            return Err("the OTP lifetime and attempt limit must be at least 1".into());
        }
        if cfg.session_days < 1 {
            return Err("sessions must last at least one day".into());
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
            session_limits: SessionLimits::default(),
            telegram_sign_in_off: false,
            kyc: None,
            google: None,
            account_data: Vec::new(),
            media: None,
            webauthn: None,
            staff_password_mailer: None,
            staff_code_mailer: None,
            host_staff_sessions: false,
            support: None,
            permission_descriptions: Vec::new(),
            not_delegable: Vec::new(),
        })))
    }

    /// Descriptions the permission catalogue shows for the app's permissions (auth's own are
    /// built in). Call while building the state, before cloning.
    ///
    /// # Panics
    /// When the state was already cloned (the setting would not reach the clones).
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

    /// Replaces the maximum session ages ([`SessionLimits`]; 90 days for customers and 7 for staff
    /// without this call). A session past its age is refused at once, also one opened before the
    /// limit was lowered. Call while building the state, before cloning.
    ///
    /// # Errors
    /// When a value is below one day.
    ///
    /// # Panics
    /// When the state was already cloned (the setting would not reach the clones).
    pub fn with_session_limits(mut self, limits: SessionLimits) -> Result<Self, String> {
        if limits.customer_max_days < 1 || limits.staff_max_days < 1 {
            return Err("a session must be allowed to live for at least one day".into());
        }
        self.building("with_session_limits").session_limits = limits;
        Ok(self)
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
    ///
    /// # Panics
    /// When the state was already cloned (the setting would not reach the clones).
    pub fn with_kyc(mut self, kyc: Arc<dyn ports::kyc::KycPort>) -> Self {
        self.building("with_kyc").kyc = Some(kyc);
        self
    }

    /// Turns on Google sign-in (customers only). `http` reaches Google: kit-egress
    /// in production ([`EgressGoogleHttp`]), a fake IdP in tests. Without this call start and link
    /// redirect back with `google_unavailable`, the callback and the unlink answer 503 with that
    /// code, `GET /me/google` says `enabled: false` and `GET /public/config` `auth.google = false`.
    /// Call while building the state, before cloning.
    ///
    /// # Errors
    /// When `cfg` is not valid ([`GoogleConfig::validate`]) or the state was already cloned.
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

    /// Turns on the profile avatar: `PATCH /me` may set an `avatar` upload of the
    /// caller and `/me` shows its public URL. Call while building the state, before cloning.
    ///
    /// # Panics
    /// When the state was already cloned (the setting would not reach the clones).
    pub fn with_media(mut self, media: Arc<dyn ports::media::MediaLookupPort>) -> Self {
        self.building("with_media").media = Some(media);
        self
    }

    /// Turns on the Telegram support channel: private bot messages other than
    /// the `/start <token>` sign-in go to `port` (the ticket module). `login_url` is the page where
    /// a customer signs in with Telegram; the bot sends it to a sender whose Telegram is not linked.
    /// Needs `AuthConfig.telegram`; without it the webhook does not exist. Call while building
    /// the state, before cloning.
    ///
    /// # Panics
    /// When the state was already cloned (the setting would not reach the clones).
    pub fn with_support(
        mut self,
        port: Arc<dyn ports::support::SupportChannelPort>,
        login_url: Option<String>,
    ) -> Self {
        self.building("with_support").support = Some(telegram::SupportHook { port, login_url });
        self
    }

    /// Keeps the bot of `AuthConfig.telegram` for the support channel ([`Auth::with_support`]) and turns
    /// signing in with it off: its two routes answer 503 `telegram_unavailable` and the public
    /// configuration does not offer it. Call while building the state, before cloning.
    ///
    /// # Panics
    /// When the state was already cloned (the setting would not reach the clones).
    pub fn without_telegram_sign_in(mut self) -> Self {
        self.building("without_telegram_sign_in")
            .telegram_sign_in_off = true;
        self
    }

    /// The bot, when people may sign in with it.
    pub(crate) fn sign_in_bot(&self) -> Option<&TelegramConfig> {
        let bot = self.0.cfg.telegram.as_ref();
        bot.filter(|_| !self.0.telegram_sign_in_off)
    }

    /// Turns on staff passkeys. Without this call every passkey route answers 503
    /// `webauthn_unavailable` and staff sign in with TOTP only. Call while building the state,
    /// before cloning.
    ///
    /// # Errors
    /// When `cfg` is not valid ([`WebauthnConfig::validate`]) or the state was already cloned.
    pub fn with_webauthn(mut self, cfg: &WebauthnConfig) -> Result<Self, String> {
        let wa = cfg.build(self.0.cfg.production)?;
        let inner = Arc::get_mut(&mut self.0)
            .ok_or("with_webauthn must be called before the state is cloned")?;
        inner.webauthn = Some(wa);
        Ok(self)
    }

    /// Lets staff ask for a new password by e-mail. Without this call the two routes answer 503
    /// `password_reset_unavailable`. The host also handles [`STAFF_PASSWORD_RESET_REQUESTED`]. Call while
    /// building the state, before cloning.
    ///
    /// # Panics
    /// When the state was already cloned (the setting would not reach the clones).
    #[must_use]
    pub fn with_staff_password_reset(mut self, mailer: Arc<dyn StaffPasswordMailer>) -> Self {
        self.building("with_staff_password_reset")
            .staff_password_mailer = Some(mailer);
        self
    }

    /// Lets staff sign in with a code by e-mail in place of the password; the second factor stays. Without this call
    /// the two routes answer 503 `staff_code_unavailable`. The host also handles [`STAFF_CODE_REQUESTED`]. The sign-in
    /// with a password goes on beside it. Call while building the state, before cloning.
    ///
    /// # Panics
    /// When the state was already cloned (the setting would not reach the clones).
    #[must_use]
    pub fn with_staff_email_code(mut self, mailer: Arc<dyn StaffCodeMailer>) -> Self {
        self.building("with_staff_email_code").staff_code_mailer = Some(mailer);
        self
    }

    /// Lets the host sign staff in without a password and a second factor ([`open_staff_session`]). Off without
    /// this call. Turn it on only when the host's own check is worth as much: whoever passes it, for example by
    /// taking over a linked Telegram account, has the staff account. Taking it away again
    /// does not end open sessions; [`end_staff_sessions`] does.
    ///
    /// Turn it on after every instance runs v0.5.1 or later. An older one does not note when an account was recovered, so
    /// links from before then to an account that was recovered have to be made anew.
    ///
    /// Call while building the state, before cloning.
    ///
    /// # Panics
    /// When the state was already cloned (the setting would not reach the clones).
    #[must_use]
    pub fn with_host_staff_sessions(mut self) -> Self {
        self.building("with_host_staff_sessions")
            .host_staff_sessions = true;
        self
    }

    /// The database the module was built with.
    pub fn db(&self) -> &Db {
        &self.0.db
    }

    /// The configuration the module was built with.
    pub fn config(&self) -> &AuthConfig {
        &self.0.cfg
    }
}
