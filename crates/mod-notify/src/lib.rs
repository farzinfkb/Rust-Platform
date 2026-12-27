//! Outbound notifications and their editable message templates. Provider errors never carry
//! recipients, codes or API keys: callers may log them as they are.
//!
//! * Adapters: Kavenegar SMS, Telegram, SMTP e-mail (login codes, and mails the host renders).
//! * Templates: the code owns the default text of every customisable message (event x channel x
//!   locale): the module's login-code mail ([`OWN_ENTRIES`]) and the app's messages in its
//!   [`NotifyCatalog`], with its preference categories. Staff may store an override in
//!   `notify.templates`; at render time an enabled override replaces the default, deleting it
//!   restores the default. Templates are plain text with `{{name}}` placeholders from a per-entry
//!   allow-list; nothing else is interpreted. A login-code template must contain `{{code}}` and may
//!   not use it in the subject.
//! * Staff API: `notifications.templates.view` (catalog, one template, audit) and
//!   `notifications.templates.manage` (save, delete; `If-Match` on the version, `0` creates),
//!   preview with sample values. Every change is audited and queues `notify.template_changed`.
//! * Preferences: `GET`/`PATCH /api/v1/me/notification-preferences`, the
//!   matrix of categories x channels; transactional categories are locked on. [`decide`] is the
//!   dispatcher's question before every customer message.
//! * Marketing campaigns: staff drafts, an audience of customers who
//!   switched the `marketing` e-mail preference on, a background job that sends in rate-limited
//!   batches with signed one-click unsubscribe links (RFC 8058), and counts-only stats.
//! * Logs carry event keys and actor ids only, never template texts, values or addresses.

mod account;
pub use account::AccountDataService;
mod audit_source;
pub use audit_source::AuditService;
mod admin;
mod campaign;
mod campaign_admin;
mod campaign_audience;
mod campaign_run;
mod campaign_trouble;
mod catalog;
mod kavenegar;
mod mail;
mod mail_failover;
mod markdown;
mod messages;
mod model;
mod preferences;
mod render;
mod smtp;
mod smtp_transport;
mod telegram;
mod transactional;
mod unsubscribe;
mod util;

use std::sync::Arc;

use axum::extract::FromRef;
use kit_api::{Access, ErrorSpec, Method, Route};
use kit_db::{Db, Migration, ModuleMigrations};
use ports::{orders::PaidCustomersPort, users::UserDirectoryPort};

pub use campaign::{
    MarketingAudience, MarketingAudienceCount, MarketingCampaign, MarketingCampaignInput,
    MarketingCampaignQuery, MarketingCampaignStats, MarketingCampaignSummary, MarketingFormat,
    MarketingSendBody, MarketingStatus, MarketingTestResult,
};
pub use campaign_audience::MAX_AUDIENCE;
pub use campaign_run::{CAMPAIGNS_JOB, RunConfig, TickReport};
pub use catalog::{
    AUTH_OTP, Channel, Entry, MAX_BODY_CHARS, MAX_SUBJECT_CHARS, MAX_TELEGRAM_BODY_CHARS,
    NotifyCatalog, OWN_ENTRIES, Text, Var, check_catalog, text, var,
};
pub use kavenegar::{DEFAULT_BASE_URL, Kavenegar, KavenegarConfig};
pub use mail::{CustomerMail, MailSink, escape_html, html_shell, text_to_html};
pub use mail_failover::{
    DEFAULT_BREAKER_COOLDOWN, DEFAULT_BREAKER_THRESHOLD, FailoverPolicy, Lane,
    MailTransportSnapshot, MailTransportStats,
};
pub use messages::MESSAGES;
pub use model::{
    AuditAction, PreviewBody, PutTemplateBody, TemplateAuditEntry, TemplateAuditQuery,
    TemplateOverride, TemplatePreview, TemplateText, TemplateVariable, TemplateView,
};
pub use preferences::{
    CAT_MARKETING, CAT_SECURITY, CategoryDef, ChannelInfo, Decision, DeliveryChannel,
    PreferenceCategory, PreferenceCell, PreferenceChange, PreferenceMatrix, PreferencesPatch,
    Providers, claim_delivery, decide, is_enabled, release_delivery,
};
pub use render::{Overrides, Rendered, StoredOverride};
pub use smtp::{
    DEFAULT_SUBMISSION_PORT, OtpMail, SMTPS_PORT, Smtp, SmtpConfig, SmtpFallback, SmtpTls,
    render_otp, render_otp_with,
};
pub use telegram::{DEFAULT_TELEGRAM_BASE_URL, Telegram, TelegramConfig};
pub use transactional::TransactionalMail;
pub use unsubscribe::{SignerLabels, UnsubscribeResult, UnsubscribeSigner};

/// Outbox event after a template was created, changed or deleted: `{event, channel, locale,
/// action}` (no text, no actor), dedupe `notify.template_changed:<audit id>`.
pub const CHANGED_EVENT: &str = "notify.template_changed";

/// Forward-only migrations of the `notify` Postgres schema.
pub static MIGRATIONS: ModuleMigrations = ModuleMigrations {
    schema: "notify",
    baseline: None,
    items: &[
        Migration {
            version: 1,
            name: "templates",
            sql: include_str!("../migrations/0001_templates.sql"),
        },
        Migration {
            version: 2,
            name: "preferences",
            sql: include_str!("../migrations/0002_preferences.sql"),
        },
        Migration {
            version: 3,
            name: "campaigns",
            sql: include_str!("../migrations/0003_campaigns.sql"),
        },
        Migration {
            version: 4,
            name: "campaign_delivery",
            sql: include_str!("../migrations/0004_campaign_delivery.sql"),
        },
        Migration {
            version: 5,
            name: "campaign_recipients_user",
            sql: include_str!("../migrations/0005_campaign_recipients_user.sql"),
        },
    ],
};

/// Permissions this module checks (independent: manage does not imply view).
pub const PERMISSIONS: &[&str] = &[
    "notifications.templates.view",
    "notifications.templates.manage",
    // Marketing campaigns, seeded for no role: drafts, counts and test mails;
    // sending and cancelling.
    "campaigns.manage",
    "campaigns.send",
];

/// Module state: the database (template overrides and their audit), the app's catalog and the
/// optional staff-name lookup.
#[derive(Clone)]
pub struct Notify(
    Arc<Db>,
    Option<Arc<dyn UserDirectoryPort>>,
    Providers,
    Option<Arc<CampaignDeps>>,
    &'static NotifyCatalog,
);

/// What marketing campaigns need besides the database and the user directory.
#[derive(Clone)]
pub struct CampaignDeps {
    pub(crate) sink: Option<Arc<dyn MailSink>>,
    pub(crate) signer: UnsubscribeSigner,
    /// Public origin of the API without a trailing slash (`APP_PUBLIC_URL`); unsubscribe links
    /// are built on it.
    pub(crate) public_url: String,
    pub(crate) paid: Option<Arc<dyn PaidCustomersPort>>,
    pub(crate) run: RunConfig,
}

impl CampaignDeps {
    /// Dependencies for drafting and counting only: add [`CampaignDeps::with_sink`] to test or
    /// send. Trailing slashes of `public_url` are removed.
    pub fn new(signer: UnsubscribeSigner, public_url: impl Into<String>) -> Self {
        CampaignDeps {
            sink: None,
            signer,
            public_url: public_url.into().trim_end_matches('/').to_owned(),
            paid: None,
            run: RunConfig::default(),
        }
    }

    /// The e-mail provider. Without it a campaign cannot be tested or sent (409
    /// `mail_not_configured`).
    #[must_use]
    pub fn with_sink(mut self, sink: Arc<dyn MailSink>) -> Self {
        self.sink = Some(sink);
        self
    }

    /// The lookup behind the "paid an invoice in the last N days" filter.
    #[must_use]
    pub fn with_paid_customers(mut self, port: Arc<dyn PaidCustomersPort>) -> Self {
        self.paid = Some(port);
        self
    }

    /// Replaces the default send pacing and retry limit of the campaigns job.
    #[must_use]
    pub fn with_run_config(mut self, run: RunConfig) -> Self {
        self.run = run;
        self
    }
}

impl Notify {
    /// `catalog`: the app's messages and preference categories (check it with
    /// [`check_catalog`] in a test).
    pub fn new(db: Db, catalog: &'static NotifyCatalog) -> Self {
        Notify(Arc::new(db), None, Providers::default(), None, catalog)
    }

    /// The app's catalog this module serves.
    pub fn catalog(&self) -> &'static NotifyCatalog {
        self.4
    }

    /// Adds the lookup that fills `actor_name` in the audit trail. Without it the field is
    /// simply absent.
    #[must_use]
    pub fn with_user_directory(mut self, users: Arc<dyn UserDirectoryPort>) -> Self {
        self.1 = Some(users);
        self
    }

    /// Which customer channels have a provider (shown as `available` in the preference matrix).
    #[must_use]
    pub fn with_providers(mut self, providers: Providers) -> Self {
        self.2 = providers;
        self
    }

    /// Enables marketing campaigns (testing, sending, the unsubscribe link).
    #[must_use]
    pub fn with_campaigns(mut self, deps: CampaignDeps) -> Self {
        self.3 = Some(Arc::new(deps));
        self
    }

    pub(crate) fn providers(&self) -> Providers {
        self.2
    }

    pub(crate) fn campaign_deps(&self) -> Option<&CampaignDeps> {
        self.3.as_deref()
    }

    /// The database handle holding the `notify` schema.
    pub fn db(&self) -> &Db {
        &self.0
    }

    pub(crate) fn users(&self) -> Option<&dyn UserDirectoryPort> {
        self.1.as_deref()
    }
}

const fn err(status: u16, code: &'static str) -> ErrorSpec {
    ErrorSpec { status, code }
}

const GET_ERRORS: &[ErrorSpec] = &[err(404, "not_found")];
const PUT_ERRORS: &[ErrorSpec] = &[
    err(404, "not_found"),
    err(412, "precondition_failed"),
    err(422, "validation_failed"),
    err(428, "precondition_required"),
];
const DELETE_ERRORS: &[ErrorSpec] = &[
    err(404, "not_found"),
    err(412, "precondition_failed"),
    err(428, "precondition_required"),
];
const PREVIEW_ERRORS: &[ErrorSpec] = &[err(404, "not_found"), err(422, "validation_failed")];
const PREFERENCES_ERRORS: &[ErrorSpec] = &[
    err(403, "account_deleted"),
    err(422, "validation_failed"),
    err(422, "notification_locked"),
    err(422, "notification_channel_not_linked"),
];
const LIST_ERRORS: &[ErrorSpec] = &[err(404, "not_found"), err(422, "validation_failed")];
const CAMPAIGN_CREATE_ERRORS: &[ErrorSpec] = &[err(422, "validation_failed")];
const CAMPAIGN_UPDATE_ERRORS: &[ErrorSpec] = &[
    err(404, "not_found"),
    err(409, "campaign_not_draft"),
    err(412, "precondition_failed"),
    err(422, "validation_failed"),
    err(428, "precondition_required"),
];
const CAMPAIGN_COUNT_ERRORS: &[ErrorSpec] = &[
    err(404, "not_found"),
    err(409, "audience_unavailable"),
    err(422, "validation_failed"),
    err(429, "rate_limited"),
];
const CAMPAIGN_TEST_ERRORS: &[ErrorSpec] = &[
    err(404, "not_found"),
    err(409, "mail_not_configured"),
    err(409, "no_test_address"),
    err(429, "rate_limited"),
    err(503, "mail_unavailable"),
];
const CAMPAIGN_SEND_ERRORS: &[ErrorSpec] = &[
    err(404, "not_found"),
    err(409, "campaign_not_draft"),
    err(409, "mail_not_configured"),
    err(409, "audience_unavailable"),
    err(412, "precondition_failed"),
    err(422, "validation_failed"),
    err(428, "precondition_required"),
    err(429, "rate_limited"),
];
const CAMPAIGN_CANCEL_ERRORS: &[ErrorSpec] =
    &[err(404, "not_found"), err(409, "campaign_not_cancelable")];
const UNSUBSCRIBE_ERRORS: &[ErrorSpec] = &[err(400, "invalid_unsubscribe_link")];

/// The module's routes. Register last in the app-server list (the TS generator numbers clashing
/// type names in route order).
#[allow(clippy::too_many_lines, reason = "a flat table, one entry per route")]
pub fn routes<S>() -> Vec<Route<S>>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::{get, patch, post};
    vec![
        Route::new(
            Method::Get,
            "/api/v1/me/notification-preferences",
            "getNotificationPreferences",
            Access::Authenticated,
            get(preferences::get::<S>),
        )
        .doc(
            "notification-preferences",
            "The caller's matrix of notification categories x channels, each cell with enabled, locked and available; transactional categories are locked on; Telegram is listed only when linked; SMS is unavailable while there is no provider",
        )
        .returns::<PreferenceMatrix>(200, preferences::matrix_example),
        Route::new(
            Method::Patch,
            "/api/v1/me/notification-preferences",
            "updateNotificationPreferences",
            Access::Authenticated,
            patch(preferences::patch::<S>),
        )
        .doc(
            "notification-preferences",
            "Change cells of the matrix ({category, channel, enabled}, at most 64, applied together); switching a locked category off is 422 notification_locked, Telegram without a link 422 notification_channel_not_linked; returns the full matrix",
        )
        .body::<PreferencesPatch>()
        .returns::<PreferenceMatrix>(200, preferences::matrix_example)
        .errors(PREFERENCES_ERRORS)
        .no_mcp(),
        Route::new(
            Method::Get,
            "/api/v1/admin/notification-templates",
            "adminListNotificationTemplates",
            Access::Perm("notifications.templates.view"),
            get(admin::list::<S>),
        )
        .doc(
            "admin-notification-templates",
            "Catalog of customisable messages (event, channel, locale) with the default text, the override if any, the allowed variables and the version",
        )
        .returns::<kit_api::Page<TemplateView>>(200, model::list_example),
        // Literal path registered before the `{event}` routes; it has a different depth anyway.
        Route::new(
            Method::Get,
            "/api/v1/admin/notification-templates/audit",
            "adminListNotificationTemplateAudit",
            Access::Perm("notifications.templates.view"),
            get(admin::audit::<S>),
        )
        .doc(
            "admin-notification-templates",
            "Template change trail (create, update, delete with before and after); filters event, channel, locale, actor_id",
        )
        .query::<TemplateAuditQuery>()
        .returns::<kit_api::Page<TemplateAuditEntry>>(200, model::audit_example)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/admin/notification-templates/{event}/{channel}/{locale}",
            "adminGetNotificationTemplate",
            Access::Perm("notifications.templates.view"),
            get(admin::get_one::<S>),
        )
        .doc(
            "admin-notification-templates",
            "One message: default text, override, variables; ETag is the version (0 = no override)",
        )
        .returns::<TemplateView>(200, model::view_example)
        .errors(GET_ERRORS),
        Route::new(
            Method::Put,
            "/api/v1/admin/notification-templates/{event}/{channel}/{locale}",
            "adminPutNotificationTemplate",
            Access::Perm("notifications.templates.manage"),
            axum::routing::put(admin::put_one::<S>),
        )
        .doc(
            "admin-notification-templates",
            "Create or replace the override of one message; If-Match carries the version (0 creates); placeholders are checked against the allow-list; audited, queues notify.template_changed",
        )
        .body::<PutTemplateBody>()
        .returns::<TemplateView>(200, model::view_example)
        .errors(PUT_ERRORS)
        .if_match()
        .dangerous(true),
        Route::new(
            Method::Delete,
            "/api/v1/admin/notification-templates/{event}/{channel}/{locale}",
            "adminDeleteNotificationTemplate",
            Access::Perm("notifications.templates.manage"),
            axum::routing::delete(admin::delete_one::<S>),
        )
        .doc(
            "admin-notification-templates",
            "Remove the override so the default text is sent again; If-Match carries the version; audited",
        )
        .returns::<TemplateView>(200, model::view_example)
        .errors(DELETE_ERRORS)
        .if_match()
        .dangerous(true),
        Route::new(
            Method::Post,
            "/api/v1/admin/notification-templates/{event}/{channel}/{locale}/preview",
            "adminPreviewNotificationTemplate",
            Access::Perm("notifications.templates.view"),
            post(admin::preview::<S>),
        )
        .doc(
            "admin-notification-templates",
            "Validate and render a draft with the sample values; nothing is saved or sent",
        )
        .body::<PreviewBody>()
        .returns::<TemplatePreview>(200, model::preview_example)
        .errors(PREVIEW_ERRORS),

        // Marketing campaigns.
        Route::new(
            Method::Get,
            "/api/v1/admin/campaigns",
            "adminListMarketingCampaigns",
            Access::Perm("campaigns.manage"),
            get(campaign_admin::list::<S>),
        )
        .doc(
            "admin-campaigns",
            "Marketing e-mail campaigns, newest first, with delivery counts; filter status",
        )
        .query::<MarketingCampaignQuery>()
        .returns::<kit_api::Page<MarketingCampaignSummary>>(200, campaign::list_example)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Post,
            "/api/v1/admin/campaigns",
            "adminCreateMarketingCampaign",
            Access::Perm("campaigns.manage"),
            post(campaign_admin::create::<S>),
        )
        .doc(
            "admin-campaigns",
            "Create a draft: subject, body (markdown or plain text), text language and an audience filter (language, paid in the last N days) over the customers who opted in to marketing e-mail; nothing is sent",
        )
        .body::<MarketingCampaignInput>()
        .returns::<MarketingCampaign>(201, campaign::campaign_example)
        .errors(CAMPAIGN_CREATE_ERRORS),
        // Literal path before the `{id}` routes.
        Route::new(
            Method::Post,
            "/api/v1/admin/campaigns/audience-count",
            "adminCountMarketingAudience",
            Access::Perm("campaigns.manage"),
            post(campaign_admin::count_filter::<S>),
        )
        .doc(
            "admin-campaigns",
            "How many customers an audience filter reaches right now (opted in, active, with a verified e-mail); a count only, never a list of people",
        )
        .body::<MarketingAudience>()
        .returns::<MarketingAudienceCount>(200, campaign::count_example)
        .errors(CAMPAIGN_COUNT_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/admin/campaigns/{id}",
            "adminGetMarketingCampaign",
            Access::Perm("campaigns.manage"),
            get(campaign_admin::get_one::<S>),
        )
        .doc(
            "admin-campaigns",
            "One campaign with its delivery counts; ETag is the version",
        )
        .returns::<MarketingCampaign>(200, campaign::campaign_example)
        .errors(GET_ERRORS),
        Route::new(
            Method::Put,
            "/api/v1/admin/campaigns/{id}",
            "adminUpdateMarketingCampaign",
            Access::Perm("campaigns.manage"),
            axum::routing::put(campaign_admin::update::<S>),
        )
        .doc(
            "admin-campaigns",
            "Replace the content of a draft; If-Match carries the version; a campaign that is no longer a draft is 409 campaign_not_draft",
        )
        .body::<MarketingCampaignInput>()
        .returns::<MarketingCampaign>(200, campaign::campaign_example)
        .errors(CAMPAIGN_UPDATE_ERRORS)
        .if_match(),
        Route::new(
            Method::Get,
            "/api/v1/admin/campaigns/{id}/audience-count",
            "adminCountMarketingCampaignAudience",
            Access::Perm("campaigns.manage"),
            get(campaign_admin::count_saved::<S>),
        )
        .doc(
            "admin-campaigns",
            "How many customers the saved audience filter reaches right now; a count only",
        )
        .returns::<MarketingAudienceCount>(200, campaign::count_example)
        .errors(CAMPAIGN_COUNT_ERRORS),
        Route::new(
            Method::Post,
            "/api/v1/admin/campaigns/{id}/test",
            "adminTestMarketingCampaign",
            Access::Perm("campaigns.manage"),
            post(campaign_admin::test_send::<S>),
        )
        .doc(
            "admin-campaigns",
            "Send the campaign, marked as a test, to the caller's own verified e-mail address (never to another address); at most 10 an hour per staff member",
        )
        .returns::<MarketingTestResult>(200, campaign::test_example)
        .errors(CAMPAIGN_TEST_ERRORS),
        Route::new(
            Method::Post,
            "/api/v1/admin/campaigns/{id}/send",
            "adminSendMarketingCampaign",
            Access::Perm("campaigns.send"),
            post(campaign_admin::send::<S>),
        )
        .doc(
            "admin-campaigns",
            "Send a draft to its audience now or at body.scheduled_at (at most 90 days ahead); If-Match carries the version the staff member reviewed, Idempotency-Key is required and a repeat answers the same campaign; the audience is frozen when the send starts",
        )
        .optional_body::<MarketingSendBody>()
        .returns::<MarketingCampaign>(200, campaign::campaign_example)
        .errors(CAMPAIGN_SEND_ERRORS)
        .if_match()
        .idempotent_required()
        .dangerous(true)
        .no_mcp(),
        Route::new(
            Method::Post,
            "/api/v1/admin/campaigns/{id}/cancel",
            "adminCancelMarketingCampaign",
            Access::Perm("campaigns.send"),
            post(campaign_admin::cancel::<S>),
        )
        .doc(
            "admin-campaigns",
            "Cancel a draft, scheduled or running campaign: nothing more is sent after this; cancelling a canceled one answers the same, a finished one is 409 campaign_not_cancelable",
        )
        .returns::<MarketingCampaign>(200, campaign::campaign_example)
        .errors(CAMPAIGN_CANCEL_ERRORS)
        .dangerous(true),
        Route::new(
            Method::Get,
            "/api/v1/public/unsubscribe/{token}",
            "getMarketingUnsubscribePage",
            Access::Public,
            get(unsubscribe::confirm_page::<S>),
        )
        .doc(
            "public-unsubscribe",
            "HTML page asking the customer to confirm leaving marketing e-mail (changes nothing; link scanners may open it); 400 page for a bad token",
        )
        .html_page()
        .errors(UNSUBSCRIBE_ERRORS)
        .no_mcp(),
        Route::new(
            Method::Post,
            "/api/v1/public/unsubscribe/{token}",
            "unsubscribeMarketing",
            Access::Public,
            post(unsubscribe::unsubscribe::<S>),
        )
        .doc(
            "public-unsubscribe",
            "One-click unsubscribe (RFC 8058): the signed token switches the customer's marketing e-mail consent off; idempotent; mail clients send `List-Unsubscribe=One-Click`, and the page behind the link sends `confirm=1`, which is answered with a page",
        )
        .no_csrf()
        .returns::<UnsubscribeResult>(200, unsubscribe::result_example)
        .html_page()
        .errors(UNSUBSCRIBE_ERRORS)
        .no_mcp(),
    ]
}

/// Why a message was not delivered (safe to log).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotifyError {
    /// Recipient not acceptable for this channel (e.g. not an Iranian mobile).
    BadRecipient,
    /// Network/relay failure or timeout; retrying may help.
    Unreachable,
    /// The provider answered with an error status (its numeric code).
    Provider(i64),
    /// The response could not be understood.
    BadResponse,
    /// The connection broke, or the server fell silent, after the text of a message was sent: it
    /// may have been delivered.
    /// Only [`MailSink::send_marketing`] reports this; elsewhere it is [`NotifyError::Unreachable`],
    /// because a second login code does no harm and a missing one does.
    Uncertain,
    /// The provider asks to wait before the next call (HTTP 429).
    RateLimited {
        /// Seconds to wait, as the provider asked (or a default when it named none).
        retry_after_secs: u64,
    },
}

impl std::fmt::Display for NotifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotifyError::BadRecipient => f.write_str("recipient not deliverable on this channel"),
            NotifyError::Unreachable => f.write_str("provider unreachable"),
            NotifyError::Provider(code) => write!(f, "provider error status {code}"),
            NotifyError::BadResponse => f.write_str("unreadable provider response"),
            NotifyError::Uncertain => f.write_str("connection lost while sending"),
            NotifyError::RateLimited { retry_after_secs } => {
                write!(f, "provider rate limit, retry after {retry_after_secs}s")
            }
        }
    }
}

impl std::error::Error for NotifyError {}

/// `+989121234567` / `00989121234567` / `989121234567` / `09121234567` / `9121234567` →
/// `09121234567` (Kavenegar receptor form). Spaces, dashes and brackets are ignored. `None` for
/// anything else, other characters included: a number written with `+` or `00` must be Iranian, whatever its digits look like.
pub fn iran_mobile_local(phone: &str) -> Option<String> {
    let digits: String = phone.chars().filter(char::is_ascii_digit).collect();
    let separator = |c: char| c.is_whitespace() || matches!(c, '-' | '(' | ')' | '[' | ']');
    let odd = |c: char| !c.is_ascii_digit() && !separator(c);
    // One `+` may come before the first digit.
    let rest = phone.trim_start_matches(separator);
    if rest.strip_prefix('+').unwrap_or(rest).contains(odd) {
        return None;
    }
    let plus = phone.chars().find(|c| *c == '+' || c.is_ascii_digit()) == Some('+');
    let abroad = if plus {
        Some(digits.as_str())
    } else {
        digits.strip_prefix("00")
    };
    let national = match abroad {
        Some(number) => number.strip_prefix("98")?,
        None => digits
            .strip_prefix("98")
            .or_else(|| digits.strip_prefix('0'))
            .unwrap_or(&digits),
    };
    (national.len() == 10 && national.starts_with('9')).then(|| format!("0{national}"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn mobile_forms() {
        for p in [
            "+989121234567",
            "+98 912 123 4567",
            "(+98) 912-123-4567",
            "00989121234567",
            "989121234567",
            "09121234567",
            "9121234567",
        ] {
            assert_eq!(
                super::iran_mobile_local(p).as_deref(),
                Some("09121234567"),
                "{p}"
            );
        }
        for p in [
            // Ten digits that start with 9, but of another country.
            "+9613123456",
            "009613123456",
            "+9121234567",
            "+09121234567",
            "+12025550123",
            "0012025550123",
            "0212223344",
            "+",
            "",
            "0912abc1234567",
            "09121234567\u{06F8}",
            "0912+1234567",
            "++989121234567",
        ] {
            assert_eq!(super::iran_mobile_local(p), None, "{p}");
        }
    }

    /// `mod_auth::csrf_layer` lets this path prefix through; it goes by the path alone.
    #[test]
    fn the_unsubscribe_post_needs_no_csrf_header() {
        let route = super::routes::<super::Notify>()
            .into_iter()
            .find(|r| r.operation_id == "unsubscribeMarketing")
            .map(|r| (r.path, r.csrf));
        assert_eq!(route, Some(("/api/v1/public/unsubscribe/{token}", false)));
    }
}
