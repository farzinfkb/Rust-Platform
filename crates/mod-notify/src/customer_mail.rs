//! E-mails to customers triggered by outbox events (decisions §43, §44 and §54): `kyc.verified`,
//! `kyc.rejected` and the FX request events `fx.request.paid|done|failed`. The recipient is the customer's current verified e-mail, read through
//! `UserDirectoryPort`; no e-mail means no send. Texts come from the catalog (staff-editable);
//! the only variables are the site name and, for a rejection, the staff reason. Logs carry the
//! event kind and an outcome, never an address, a name or a reason.

use std::sync::Arc;

use kit_jobs::JobError;
use ports::{
    Uuid,
    fx::FxRequestPort,
    kyc::KycPort,
    orders::ExpiryReminder,
    users::{ContactNoticePort, UserDirectoryPort},
};
use serde_json::Value;
use sqlx::PgPool;

use crate::{
    NotifyError,
    catalog::{
        CONTACT_CHANGED_BY_STAFF, Channel, FX_DONE, FX_FAILED, FX_PAID, KYC_REJECTED, KYC_VERIFIED,
        ORDER_COMPLETED, ORDER_EXPIRY_REMINDER, ORDER_IN_PROGRESS, ORDER_PAID, ORDER_REFUNDED,
        REFERRAL_REWARDED,
    },
    preferences::{self, Decision, DeliveryChannel},
    render::Overrides,
    smtp::escape_html,
};

/// A rendered customer mail: one-line subject, plain text and an HTML part built from the text
/// with everything escaped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomerMail {
    pub subject: String,
    pub text: String,
    pub html: String,
}

/// Where customer mails go (SMTP in production, a recorder in tests).
#[async_trait::async_trait]
pub trait MailSink: Send + Sync {
    async fn send_mail(&self, to_email: &str, mail: &CustomerMail) -> Result<(), NotifyError>;

    /// A marketing mail: like [`MailSink::send_mail`] plus the RFC 8058 one-click headers
    /// (`List-Unsubscribe: <unsubscribe_url>` and `List-Unsubscribe-Post: List-Unsubscribe=One-Click`).
    /// The default refuses, so a sink that cannot add the headers never sends marketing mail.
    async fn send_marketing(
        &self,
        _to_email: &str,
        _mail: &CustomerMail,
        _unsubscribe_url: &str,
    ) -> Result<(), NotifyError> {
        Err(NotifyError::BadResponse)
    }
}

/// What handling one event did (for tests and logs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailOutcome {
    Sent,
    /// The customer has no verified e-mail (or the account is gone).
    NoEmail,
    /// No e-mail provider is configured.
    NoSink,
    /// Not an event this mailer handles.
    Ignored,
    /// The provider refused the recipient for good; retrying would not help.
    Undeliverable,
    /// The customer switched this category off for e-mail (decisions §77).
    Disabled,
    /// This event was already mailed (a replayed job); nothing was sent.
    AlreadySent,
}

/// Fixed sentence for a rejection that has no staff text (a provider mismatch).
fn default_reason(locale: &str) -> &'static str {
    match locale {
        "en" => "The details you entered could not be matched.",
        "ar" => "تعذّرت مطابقة البيانات التي أدخلتها.",
        _ => "اطلاعات واردشده با هم مطابقت نداشت.",
    }
}

/// `fa`, `en` or `ar`; anything else is Persian.
fn normalize_locale(l: Option<&str>) -> &'static str {
    match l.map(|l| l.trim().to_ascii_lowercase()).as_deref() {
        Some("en") => "en",
        Some("ar") => "ar",
        _ => "fa",
    }
}

/// The shared mail page around ready-made (already escaped) HTML: font, padding and direction.
pub(crate) fn html_shell(inner: &str, locale: &str) -> String {
    let rtl = locale != "en";
    format!(
        "<!DOCTYPE html><html><body style=\"font-family:Tahoma,Arial,sans-serif;font-size:15px;color:#111111;padding:16px\"><div dir=\"{}\" style=\"text-align:{}\">{inner}</div></body></html>",
        if rtl { "rtl" } else { "ltr" },
        if rtl { "right" } else { "left" },
    )
}

/// Paragraphs split on blank lines, everything HTML-escaped, line breaks inside a paragraph kept.
fn html_of(body: &str, locale: &str) -> String {
    let paragraphs: String = body
        .split("\n\n")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| {
            format!(
                "<p style=\"margin:0 0 12px\">{}</p>",
                escape_html(p).replace('\n', "<br>")
            )
        })
        .collect();
    html_shell(&paragraphs, locale)
}

/// The mail for `event` (`kyc.verified` or `kyc.rejected`) in `locale`. `reason` is only used by
/// the rejection (a blank one becomes a fixed sentence). `None` for another event.
pub fn render_kyc_mail(
    overrides: &Overrides,
    event: &str,
    locale: &str,
    site_name: &str,
    reason: Option<&str>,
) -> Option<CustomerMail> {
    let locale = normalize_locale(Some(locale));
    let reason = reason
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| default_reason(locale));
    let values: Vec<(&str, &str)> = match event {
        KYC_VERIFIED => vec![("site_name", site_name)],
        KYC_REJECTED => vec![("site_name", site_name), ("reason", reason)],
        _ => return None,
    };
    let r = overrides.render(event, Channel::Email, locale, &values)?;
    Some(CustomerMail {
        subject: r.subject.unwrap_or_default(),
        html: html_of(&r.body, locale),
        text: r.body,
    })
}

/// The mail for an ordinary order event (`orders.invoice_paid`, `orders.in_progress`,
/// `orders.completed`, `orders.order_refunded`) in `locale`. `number` is the order number (the
/// invoice number for a payment); control characters are dropped so a subject stays one line.
/// `None` for another event.
pub fn render_order_mail(
    overrides: &Overrides,
    event: &str,
    locale: &str,
    site_name: &str,
    number: &str,
) -> Option<CustomerMail> {
    if ![
        ORDER_PAID,
        ORDER_IN_PROGRESS,
        ORDER_COMPLETED,
        ORDER_REFUNDED,
    ]
    .contains(&event)
    {
        return None;
    }
    let locale = normalize_locale(Some(locale));
    let number: String = number.chars().filter(|c| !c.is_control()).collect();
    let r = overrides.render(
        event,
        Channel::Email,
        locale,
        &[("site_name", site_name), ("number", &number)],
    )?;
    Some(CustomerMail {
        subject: r.subject.unwrap_or_default(),
        html: html_of(&r.body, locale),
        text: r.body,
    })
}

/// Fixed sentence for a failed FX request that has no staff text.
fn default_fx_reason(locale: &str) -> &'static str {
    match locale {
        "en" => "Please contact support for details.",
        "ar" => "يرجى التواصل مع الدعم لمعرفة التفاصيل.",
        _ => "برای جزئیات با پشتیبانی تماس بگیرید.",
    }
}

/// The mail for an FX request `event` (`fx.request.paid|done|failed`) in `locale`. `reason` is
/// only used by `failed` (a blank one becomes a fixed sentence). `None` for another event.
pub fn render_fx_mail(
    overrides: &Overrides,
    event: &str,
    locale: &str,
    site_name: &str,
    number: &str,
    reason: Option<&str>,
) -> Option<CustomerMail> {
    let locale = normalize_locale(Some(locale));
    let reason = reason
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| default_fx_reason(locale));
    let values: Vec<(&str, &str)> = match event {
        FX_PAID | FX_DONE => vec![("site_name", site_name), ("number", number)],
        FX_FAILED => vec![
            ("site_name", site_name),
            ("number", number),
            ("reason", reason),
        ],
        _ => return None,
    };
    let r = overrides.render(event, Channel::Email, locale, &values)?;
    Some(CustomerMail {
        subject: r.subject.unwrap_or_default(),
        html: html_of(&r.body, locale),
        text: r.body,
    })
}

/// The expiry reminder mail in `locale` (decisions §58). Everything is HTML-escaped; control
/// characters in the product name are dropped so a subject stays one line.
pub fn render_expiry_mail(
    overrides: &Overrides,
    locale: &str,
    site_name: &str,
    reminder: &ExpiryReminder,
) -> Option<CustomerMail> {
    let locale = normalize_locale(Some(locale));
    let product: String = reminder
        .product
        .get(locale)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let days = reminder.days_text(locale);
    let date = reminder.date_text(locale);
    let values: Vec<(&str, &str)> = vec![
        ("site_name", site_name),
        ("number", &reminder.number),
        ("product", &product),
        ("days", &days),
        ("date", &date),
    ];
    let r = overrides.render(ORDER_EXPIRY_REMINDER, Channel::Email, locale, &values)?;
    Some(CustomerMail {
        subject: r.subject.unwrap_or_default(),
        html: html_of(&r.body, locale),
        text: r.body,
    })
}

/// The mail to the inviter for `referral.rewarded` in `locale` (the only variable is the site
/// name: the event carries ids only). `None` for another event.
pub fn render_referral_mail(
    overrides: &Overrides,
    event: &str,
    locale: &str,
    site_name: &str,
) -> Option<CustomerMail> {
    if event != REFERRAL_REWARDED {
        return None;
    }
    let locale = normalize_locale(Some(locale));
    let r = overrides.render(event, Channel::Email, locale, &[("site_name", site_name)])?;
    Some(CustomerMail {
        subject: r.subject.unwrap_or_default(),
        html: html_of(&r.body, locale),
        text: r.body,
    })
}

/// The mail for `auth.contact_changed_by_staff` in `locale`: it names what changed (`phone` or
/// `email`) by a fixed phrase and never carries the old or the new value. `None` for another
/// event.
pub fn render_contact_notice_mail(
    overrides: &Overrides,
    event: &str,
    locale: &str,
    site_name: &str,
    kind: &str,
) -> Option<CustomerMail> {
    if event != CONTACT_CHANGED_BY_STAFF {
        return None;
    }
    let locale = normalize_locale(Some(locale));
    let contact = match (kind, locale) {
        ("phone", "en") => "phone number",
        ("phone", "ar") => "رقم الجوال",
        ("phone", _) => "شمارهٔ موبایل",
        (_, "en") => "e-mail address",
        (_, "ar") => "عنوان البريد الإلكتروني",
        (_, _) => "نشانی ایمیل",
    };
    let r = overrides.render(
        event,
        Channel::Email,
        locale,
        &[("site_name", site_name), ("contact", contact)],
    )?;
    Some(CustomerMail {
        subject: r.subject.unwrap_or_default(),
        html: html_of(&r.body, locale),
        text: r.body,
    })
}

/// Consumes `kyc.verified` and `kyc.rejected` (payload `{user_id}`) and the FX request events
/// (payload `{request_id, user_id}`) and mails the customer.
#[derive(Clone)]
pub struct CustomerMailer {
    pool: PgPool,
    users: Arc<dyn UserDirectoryPort>,
    kyc: Arc<dyn KycPort>,
    fx: Option<Arc<dyn FxRequestPort>>,
    contact_notices: Option<Arc<dyn ContactNoticePort>>,
    sink: Option<Arc<dyn MailSink>>,
    site_name: String,
}

impl CustomerMailer {
    /// `sink` is `None` when no e-mail provider is configured: events then complete without
    /// sending, so the queue drains.
    pub fn new(
        pool: PgPool,
        users: Arc<dyn UserDirectoryPort>,
        kyc: Arc<dyn KycPort>,
        sink: Option<Arc<dyn MailSink>>,
        site_name: impl Into<String>,
    ) -> Self {
        CustomerMailer {
            pool,
            users,
            kyc,
            fx: None,
            contact_notices: None,
            sink,
            site_name: site_name.into(),
        }
    }

    /// Enables the FX request mails (the request number and the failure reason come from the
    /// port). Without it those events complete without sending.
    #[must_use]
    pub fn with_fx(mut self, fx: Arc<dyn FxRequestPort>) -> Self {
        self.fx = Some(fx);
        self
    }

    /// Enables the contact-change notice (the address of the notice comes from the port, which
    /// erases it afterwards). Without it that event completes without sending.
    #[must_use]
    pub fn with_contact_notices(mut self, notices: Arc<dyn ContactNoticePort>) -> Self {
        self.contact_notices = Some(notices);
        self
    }

    /// The KYC outbox kinds this mailer handles (the app-server registers them for the mailer
    /// alone).
    pub const EVENTS: [&'static str; 2] = [KYC_VERIFIED, KYC_REJECTED];

    /// The FX request outbox kinds: the app-server registers one handler per kind that also
    /// writes the in-app item (kit-jobs keeps one handler per kind).
    pub const FX_EVENTS: [&'static str; 3] = [FX_PAID, FX_DONE, FX_FAILED];

    /// The outbox kinds behind the ordinary order mails (decisions §77): the invoice payment, a
    /// status change (only `in_progress` and `completed` are mailed) and a refund. The app-server
    /// registers one handler per kind that also writes the in-app item, and calls
    /// [`CustomerMailer::handle_order_event`].
    pub const ORDER_EVENTS: [&'static str; 3] =
        [ORDER_PAID, "orders.order_status_changed", ORDER_REFUNDED];

    /// The staff contact-change outbox kind (payload `{notice_id, user_id, kind}`): the
    /// app-server registers one handler that also writes the in-app item.
    pub const CONTACT_EVENTS: [&'static str; 1] = [CONTACT_CHANGED_BY_STAFF];

    /// The referral outbox kind: only the inviter is mailed (payload `{referee_id, inviter_id,
    /// invoice_id}`); the app-server registers one handler that also writes the in-app items.
    pub const REFERRAL_EVENTS: [&'static str; 1] = [REFERRAL_REWARDED];

    /// Mails the customer about an expiring order (decisions §58). The caller has already checked
    /// that the reminder is still current. No verified e-mail or no provider is a quiet success; a
    /// refused recipient is final; provider trouble retries.
    pub async fn send_expiry_reminder(
        &self,
        user: Uuid,
        reminder: &ExpiryReminder,
    ) -> Result<MailOutcome, JobError> {
        let kind = ORDER_EXPIRY_REMINDER;
        let Some(sink) = &self.sink else {
            tracing::info!(event = kind, "customer mail skipped: no e-mail provider");
            return Ok(MailOutcome::NoSink);
        };
        if !self.wanted(user, kind).await? {
            return Ok(MailOutcome::Disabled);
        }
        let (email, locale) = {
            let mut conn = self.pool.acquire().await?;
            let summary = self
                .users
                .summaries(&mut conn, &[user])
                .await
                .map_err(|_| JobError::retry("user lookup failed"))?
                .into_iter()
                .next();
            let email = summary
                .filter(|u| u.status != "deleted")
                .and_then(|u| u.verified_email)
                .filter(|e| !e.trim().is_empty());
            let Some(email) = email else {
                tracing::info!(event = kind, "customer mail skipped: no e-mail address");
                return Ok(MailOutcome::NoEmail);
            };
            let locale = self
                .users
                .locale(&mut conn, user)
                .await
                .map_err(|_| JobError::retry("locale lookup failed"))?;
            (email, normalize_locale(locale.as_deref()))
        };
        let overrides = Overrides::load(&self.pool, kind, Channel::Email).await;
        let mail = render_expiry_mail(&overrides, locale, &self.site_name, reminder)
            .ok_or_else(|| JobError::fatal("no template for the event"))?;
        match sink.send_mail(&email, &mail).await {
            Ok(()) => {
                tracing::info!(event = kind, locale, "customer mail sent");
                Ok(MailOutcome::Sent)
            }
            Err(NotifyError::BadRecipient | NotifyError::Provider(_)) => {
                tracing::warn!(event = kind, "customer mail refused for good");
                Ok(MailOutcome::Undeliverable)
            }
            Err(e) => Err(JobError::retry(e.to_string())),
        }
    }

    /// Handles one outbox job. Database or port trouble and a temporarily unreachable provider
    /// retry; a malformed payload is fatal; a customer without e-mail is a quiet success.
    pub async fn handle_event(&self, kind: &str, payload: &Value) -> Result<MailOutcome, JobError> {
        if kind == CONTACT_CHANGED_BY_STAFF {
            return self.send_contact_notice(payload).await;
        }
        let is_fx = Self::FX_EVENTS.contains(&kind);
        let is_referral = Self::REFERRAL_EVENTS.contains(&kind);
        if !is_fx && !is_referral && !Self::EVENTS.contains(&kind) {
            return Ok(MailOutcome::Ignored);
        }
        // The referral event names the inviter, every other one the customer as `user_id`.
        let user = payload
            .get(if is_referral { "inviter_id" } else { "user_id" })
            .and_then(Value::as_str)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| JobError::fatal("customer event payload has no user id"))?;
        let request = if is_fx {
            Some(
                payload
                    .get("request_id")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| JobError::fatal("fx event payload has no request_id"))?,
            )
        } else {
            None
        };
        let Some(sink) = &self.sink else {
            tracing::info!(event = kind, "customer mail skipped: no e-mail provider");
            return Ok(MailOutcome::NoSink);
        };

        if !self.wanted(user, kind).await? {
            return Ok(MailOutcome::Disabled);
        }
        // Reads on one pooled connection, released before the provider call.
        let (email, locale, reason, number) = {
            let mut conn = self.pool.acquire().await?;
            let summary = self
                .users
                .summaries(&mut conn, &[user])
                .await
                .map_err(|_| JobError::retry("user lookup failed"))?
                .into_iter()
                .next();
            let email = summary
                .filter(|u| u.status != "deleted")
                .and_then(|u| u.verified_email)
                .filter(|e| !e.trim().is_empty());
            let Some(email) = email else {
                tracing::info!(event = kind, "customer mail skipped: no e-mail address");
                return Ok(MailOutcome::NoEmail);
            };
            let locale = self
                .users
                .locale(&mut conn, user)
                .await
                .map_err(|_| JobError::retry("locale lookup failed"))?;
            let (mut reason, mut number) = (None, String::new());
            if kind == KYC_REJECTED {
                reason = self
                    .kyc
                    .rejection_reason(&mut conn, user)
                    .await
                    .map_err(|_| JobError::retry("kyc reason lookup failed"))?;
            } else if let Some(request) = request {
                let Some(fx) = &self.fx else {
                    tracing::info!(event = kind, "customer mail skipped: no fx port");
                    return Ok(MailOutcome::Ignored);
                };
                // The request must still be this customer's (a gone or foreign one sends nothing).
                let Some(found) = fx
                    .find_owned(&mut conn, user, request)
                    .await
                    .map_err(|_| JobError::retry("fx request lookup failed"))?
                else {
                    tracing::info!(event = kind, "customer mail skipped: request not found");
                    return Ok(MailOutcome::Ignored);
                };
                number = found.number;
                if kind == FX_FAILED {
                    reason = fx
                        .failure_reason(&mut conn, request)
                        .await
                        .map_err(|_| JobError::retry("fx reason lookup failed"))?;
                }
            }
            (email, normalize_locale(locale.as_deref()), reason, number)
        };

        let overrides = Overrides::load(&self.pool, kind, Channel::Email).await;
        let mail = if is_referral {
            render_referral_mail(&overrides, kind, locale, &self.site_name)
        } else if is_fx {
            render_fx_mail(
                &overrides,
                kind,
                locale,
                &self.site_name,
                &number,
                reason.as_deref(),
            )
        } else {
            render_kyc_mail(&overrides, kind, locale, &self.site_name, reason.as_deref())
        }
        .ok_or_else(|| JobError::fatal("no template for the event"))?;
        match sink.send_mail(&email, &mail).await {
            Ok(()) => {
                tracing::info!(event = kind, locale, "customer mail sent");
                Ok(MailOutcome::Sent)
            }
            Err(NotifyError::BadRecipient | NotifyError::Provider(_)) => {
                tracing::warn!(event = kind, "customer mail refused for good");
                Ok(MailOutcome::Undeliverable)
            }
            Err(e) => Err(JobError::retry(e.to_string())),
        }
    }
}

impl CustomerMailer {
    /// The dispatcher's preference check for an e-mail about `kind` to `user` (decisions §77):
    /// `false` when the customer switched the event's category off for e-mail. Locked categories
    /// and kinds without a category are always wanted. Database trouble retries.
    async fn wanted(&self, user: Uuid, kind: &str) -> Result<bool, JobError> {
        let Some(category) = preferences::category_of_event(kind) else {
            return Ok(true);
        };
        let decision =
            preferences::decide(&self.pool, user, category, DeliveryChannel::Email, true)
                .await
                .map_err(|_| JobError::retry("preference lookup failed"))?;
        if decision == Decision::Disabled {
            tracing::info!(
                event = kind,
                category,
                "customer mail skipped: switched off"
            );
        }
        Ok(decision == Decision::Send)
    }

    /// Handles one ordinary order event (decisions §77): `orders.invoice_paid`,
    /// `orders.order_status_changed` (only `to` = `in_progress` or `completed`) and
    /// `orders.order_refunded`; payload `{user_id, number | order_id, ...}` as mod-orders emits
    /// them. `job_id` is the outbox job: the delivery is claimed per `(job, e-mail)` so a replay
    /// never mails twice, and the claim is released when the provider is only temporarily
    /// unavailable. Preferences and a missing provider or address skip quietly.
    pub async fn handle_order_event(
        &self,
        job_id: Uuid,
        kind: &str,
        payload: &Value,
    ) -> Result<MailOutcome, JobError> {
        let template = match kind {
            ORDER_PAID | ORDER_REFUNDED => kind,
            "orders.order_status_changed" => match payload.get("to").and_then(Value::as_str) {
                Some("in_progress") => ORDER_IN_PROGRESS,
                Some("completed") => ORDER_COMPLETED,
                _ => return Ok(MailOutcome::Ignored),
            },
            _ => return Ok(MailOutcome::Ignored),
        };
        let user: Uuid = payload
            .get("user_id")
            .and_then(Value::as_str)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| JobError::fatal("order event payload has no user id"))?;
        let number = payload
            .get("number")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .ok_or_else(|| JobError::fatal("order event payload has no number"))?;
        let Some(sink) = &self.sink else {
            tracing::info!(
                event = template,
                "customer mail skipped: no e-mail provider"
            );
            return Ok(MailOutcome::NoSink);
        };
        if !self.wanted(user, template).await? {
            return Ok(MailOutcome::Disabled);
        }
        let (email, locale) = {
            let mut conn = self.pool.acquire().await?;
            let summary = self
                .users
                .summaries(&mut conn, &[user])
                .await
                .map_err(|_| JobError::retry("user lookup failed"))?
                .into_iter()
                .next();
            let email = summary
                .filter(|u| u.status != "deleted")
                .and_then(|u| u.verified_email)
                .filter(|e| !e.trim().is_empty());
            let Some(email) = email else {
                tracing::info!(event = template, "customer mail skipped: no e-mail address");
                return Ok(MailOutcome::NoEmail);
            };
            let locale = self
                .users
                .locale(&mut conn, user)
                .await
                .map_err(|_| JobError::retry("locale lookup failed"))?;
            (email, normalize_locale(locale.as_deref()))
        };
        let overrides = Overrides::load(&self.pool, template, Channel::Email).await;
        let mail = render_order_mail(&overrides, template, locale, &self.site_name, number)
            .ok_or_else(|| JobError::fatal("no template for the event"))?;
        let key = job_id.to_string();
        let claimed = preferences::claim_delivery(&self.pool, &key, DeliveryChannel::Email)
            .await
            .map_err(|_| JobError::retry("delivery claim failed"))?;
        if !claimed {
            tracing::info!(event = template, "customer mail skipped: already sent");
            return Ok(MailOutcome::AlreadySent);
        }
        match sink.send_mail(&email, &mail).await {
            Ok(()) => {
                tracing::info!(event = template, locale, "customer mail sent");
                Ok(MailOutcome::Sent)
            }
            Err(NotifyError::BadRecipient | NotifyError::Provider(_)) => {
                // Final: the claim stays so a replay does not try the refused address again.
                tracing::warn!(event = template, "customer mail refused for good");
                Ok(MailOutcome::Undeliverable)
            }
            Err(e) => {
                // Temporary trouble: free the claim so the retry can send.
                let _ =
                    preferences::release_delivery(&self.pool, &key, DeliveryChannel::Email).await;
                Err(JobError::retry(e.to_string()))
            }
        }
    }
}

impl CustomerMailer {
    /// Mails the address stored with the notice (the customer's OLD e-mail, or the e-mail on file
    /// after a phone change) and erases it. Every final outcome erases it (sent, no address, no
    /// provider, refused recipient); provider trouble retries and keeps it. A notice that is gone
    /// or already done is a quiet success.
    async fn send_contact_notice(&self, payload: &Value) -> Result<MailOutcome, JobError> {
        let kind = CONTACT_CHANGED_BY_STAFF;
        let id = |key: &str| {
            payload
                .get(key)
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<Uuid>().ok())
        };
        let (Some(notice_id), Some(user)) = (id("notice_id"), id("user_id")) else {
            return Err(JobError::fatal("contact notice payload has no ids"));
        };
        let what = match payload.get("kind").and_then(Value::as_str) {
            Some(k @ ("phone" | "email")) => k,
            _ => return Err(JobError::fatal("contact notice payload has no valid kind")),
        };
        let Some(notices) = &self.contact_notices else {
            tracing::info!(event = kind, "customer mail skipped: no notice port");
            return Ok(MailOutcome::Ignored);
        };
        let (email, locale) = {
            let mut conn = self.pool.acquire().await?;
            let Some(notice) = notices
                .pending(&mut conn, notice_id, user)
                .await
                .map_err(|_| JobError::retry("contact notice lookup failed"))?
            else {
                tracing::info!(event = kind, "customer mail skipped: notice not pending");
                return Ok(MailOutcome::Ignored);
            };
            let locale = self
                .users
                .locale(&mut conn, user)
                .await
                .map_err(|_| JobError::retry("locale lookup failed"))?;
            (
                notice.email.filter(|e| !e.trim().is_empty()),
                normalize_locale(locale.as_deref()),
            )
        };
        let done = |outcome: MailOutcome| async move {
            let mut conn = self.pool.acquire().await?;
            notices
                .complete(&mut conn, notice_id)
                .await
                .map_err(|_| JobError::retry("contact notice completion failed"))?;
            Ok::<MailOutcome, JobError>(outcome)
        };
        let Some(email) = email else {
            tracing::info!(event = kind, "customer mail skipped: no e-mail address");
            return done(MailOutcome::NoEmail).await;
        };
        let Some(sink) = &self.sink else {
            tracing::info!(event = kind, "customer mail skipped: no e-mail provider");
            return done(MailOutcome::NoSink).await;
        };
        let overrides = Overrides::load(&self.pool, kind, Channel::Email).await;
        let mail = render_contact_notice_mail(&overrides, kind, locale, &self.site_name, what)
            .ok_or_else(|| JobError::fatal("no template for the event"))?;
        match sink.send_mail(&email, &mail).await {
            Ok(()) => {
                tracing::info!(event = kind, locale, "customer mail sent");
                done(MailOutcome::Sent).await
            }
            Err(NotifyError::BadRecipient | NotifyError::Provider(_)) => {
                tracing::warn!(event = kind, "customer mail refused for good");
                done(MailOutcome::Undeliverable).await
            }
            Err(e) => Err(JobError::retry(e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn locale_fallbacks() {
        assert_eq!(normalize_locale(None), "fa");
        assert_eq!(normalize_locale(Some("EN")), "en");
        assert_eq!(normalize_locale(Some("ar")), "ar");
        assert_eq!(normalize_locale(Some("de")), "fa");
    }

    #[test]
    fn rejection_reason_is_escaped_in_html_and_never_in_the_subject_by_default() {
        let m = render_kyc_mail(
            &Overrides::none(),
            KYC_REJECTED,
            "en",
            "Acme",
            Some("<script>alert(1)</script> & \"x\""),
        )
        .unwrap();
        assert!(m.text.contains("<script>alert(1)</script>"));
        assert!(!m.html.contains("<script>"));
        assert!(
            m.html
                .contains("&lt;script&gt;alert(1)&lt;/script&gt; &amp; &quot;x&quot;")
        );
        assert!(!m.subject.contains("script"));
    }

    #[test]
    fn blank_reason_uses_the_fixed_sentence_and_other_events_are_none() {
        let m =
            render_kyc_mail(&Overrides::none(), KYC_REJECTED, "fa", "پایدار", Some("  ")).unwrap();
        assert!(m.text.contains(default_reason("fa")));
        assert!(render_kyc_mail(&Overrides::none(), "auth.otp", "fa", "x", None).is_none());
    }

    #[test]
    fn fx_mails_render_number_and_escaped_reason_in_every_locale() {
        for ev in [FX_PAID, FX_DONE, FX_FAILED] {
            for l in ["fa", "en", "ar"] {
                let m = render_fx_mail(
                    &Overrides::none(),
                    ev,
                    l,
                    "SITE",
                    "FX-100001",
                    Some("<b>no</b>"),
                )
                .unwrap();
                assert!(m.subject.contains("FX-100001"), "{ev} {l}");
                assert!(m.subject.contains("SITE"), "{ev} {l}");
                assert!(m.text.contains("FX-100001"), "{ev} {l}");
                assert!(
                    !m.subject.contains("{{") && !m.text.contains("{{"),
                    "{ev} {l}"
                );
                assert!(!m.html.contains("<b>"), "{ev} {l}");
                assert_eq!(m.text.contains("<b>no</b>"), ev == FX_FAILED, "{ev} {l}");
            }
        }
        let m =
            render_fx_mail(&Overrides::none(), FX_FAILED, "en", "S", "FX-1", Some(" ")).unwrap();
        assert!(m.text.contains(default_fx_reason("en")));
        assert!(
            render_fx_mail(&Overrides::none(), KYC_VERIFIED, "en", "S", "FX-1", None).is_none()
        );
    }

    fn reminder(product: &str) -> ExpiryReminder {
        use chrono::TimeZone;
        ExpiryReminder {
            order_id: Uuid::from_u128(1),
            number: "48213907".into(),
            product: ports::orders::LocalizedName {
                fa: "اسپاتیفای".into(),
                en: product.into(),
                ar: String::new(),
            },
            expires_at: chrono::Utc
                .with_ymd_and_hms(2026, 12, 17, 21, 0, 0)
                .single()
                .unwrap(),
            days_left: 3,
        }
    }

    #[test]
    fn expiry_mail_renders_every_locale_with_the_date_and_escapes_the_product() {
        for (l, subject, date) in [
            (
                "fa",
                "سفارش 48213907 در SITE 3 روز دیگر منقضی می‌شود",
                "1405/09/27",
            ),
            (
                "en",
                "Order 48213907 on SITE expires in 3 days",
                "2026-12-18",
            ),
            (
                "ar",
                "ينتهي الطلب 48213907 في SITE بعد 3 أيام",
                "2026-12-18",
            ),
        ] {
            let m =
                render_expiry_mail(&Overrides::none(), l, "SITE", &reminder("<b>X</b>")).unwrap();
            assert_eq!(m.subject, subject, "{l}");
            assert!(m.text.contains(date), "{l}");
            assert!(m.text.contains("48213907"), "{l}");
            assert!(!m.subject.contains("{{") && !m.text.contains("{{"), "{l}");
            assert!(!m.html.contains("<b>"), "{l}");
        }
        let en = render_expiry_mail(&Overrides::none(), "en", "S", &reminder("<b>X</b>")).unwrap();
        assert!(en.text.contains("<b>X</b>"));
        assert!(en.html.contains("&lt;b&gt;X&lt;/b&gt;"));
        // The Persian name is the fallback for an empty Arabic one; control characters never reach
        // the subject.
        let ar = render_expiry_mail(&Overrides::none(), "ar", "S", &reminder("x")).unwrap();
        assert!(ar.text.contains("اسپاتیفای"));
        let nl = render_expiry_mail(&Overrides::none(), "en", "S", &reminder("a\nb")).unwrap();
        assert!(!nl.subject.contains('\n') && nl.text.contains("(ab)"));
    }

    #[test]
    fn order_mails_render_in_every_locale_and_keep_the_subject_one_line() {
        for ev in [
            ORDER_PAID,
            ORDER_IN_PROGRESS,
            ORDER_COMPLETED,
            ORDER_REFUNDED,
        ] {
            for l in ["fa", "en", "ar"] {
                let m = render_order_mail(&Overrides::none(), ev, l, "SITE", "4821\n3907").unwrap();
                assert!(m.subject.contains("SITE"), "{ev} {l}");
                assert!(m.text.contains("48213907"), "{ev} {l}");
                assert!(
                    !m.subject.contains('\n') && !m.subject.contains("{{"),
                    "{ev} {l}"
                );
                assert!(!m.text.contains("{{"), "{ev} {l}");
            }
        }
        assert!(render_order_mail(&Overrides::none(), KYC_VERIFIED, "en", "S", "1").is_none());
    }

    #[test]
    fn all_locales_render_the_site_name() {
        for ev in [KYC_VERIFIED, KYC_REJECTED] {
            for l in ["fa", "en", "ar"] {
                let m = render_kyc_mail(&Overrides::none(), ev, l, "SITE", Some("r")).unwrap();
                assert!(m.subject.contains("SITE"), "{ev} {l}");
                assert!(m.text.contains("SITE"), "{ev} {l}");
                assert!(!m.subject.contains("{{"), "{ev} {l}");
            }
        }
    }
}
