//! E-mail over SMTP (login codes). TLS is always on: port 465 uses implicit TLS, every other port
//! requires STARTTLS (no plaintext fallback). The mail goes straight to the SMTP host, not
//! through the egress relay. Errors never carry the recipient, the code or the password.

use std::time::Duration;

use kit_egress::Secret;
use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    message::{Body, Mailbox, MultiPart, SinglePart, header::ContentType},
    transport::smtp::authentication::Credentials,
};

use crate::{
    NotifyError,
    catalog::{AUTH_OTP, Channel},
    mail_failover::{FailoverPolicy, Lane, MailTransportStats, Route, is_recipient_rejection},
    render::Overrides,
};

/// Port that means implicit TLS (SMTPS).
pub const SMTPS_PORT: u16 = 465;
pub const DEFAULT_SUBMISSION_PORT: u16 = 587;
const TIMEOUT: Duration = Duration::from_secs(10);

/// How the connection is secured. Plaintext does not exist on purpose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmtpTls {
    /// TLS from the first byte (port 465).
    Implicit,
    /// Plain greeting, then STARTTLS which must succeed.
    StartTls,
}

impl SmtpTls {
    /// 465 means implicit TLS; every other port requires STARTTLS.
    pub fn for_port(port: u16) -> Self {
        if port == SMTPS_PORT {
            SmtpTls::Implicit
        } else {
            SmtpTls::StartTls
        }
    }
}

/// The optional second transport (INT-06, decisions §111). Same TLS rules as the primary.
#[derive(Clone)]
pub struct SmtpFallback {
    pub host: String,
    pub port: u16,
    pub tls: SmtpTls,
    /// Authentication is used only when both are set.
    pub username: Option<String>,
    pub password: Option<Secret>,
    /// Envelope and header address when the fallback provider signs for another domain
    /// (SPF/DKIM). `None`: the primary `MAIL_FROM`.
    pub from_address: Option<String>,
}

impl std::fmt::Debug for SmtpFallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmtpFallback")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("tls", &self.tls)
            .field("username", &self.username.as_ref().map(|_| "[set]"))
            .field("password", &self.password)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct SmtpConfig {
    pub host: String,
    pub port: u16,
    pub tls: SmtpTls,
    /// Authentication is used only when both are set.
    pub username: Option<String>,
    pub password: Option<Secret>,
    pub from_address: String,
    pub from_name: String,
    /// Brand shown in the subject and the body.
    pub brand: String,
    /// Second transport used when the primary fails (none: today's single-transport behavior).
    pub fallback: Option<SmtpFallback>,
}

impl std::fmt::Debug for SmtpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmtpConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("tls", &self.tls)
            .field("username", &self.username.as_ref().map(|_| "[set]"))
            .field("password", &self.password)
            .field("fallback", &self.fallback)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct FallbackLane {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    /// Set only when it differs from the primary address.
    from_address: Option<lettre::Address>,
}

#[derive(Clone)]
pub struct Smtp {
    cfg: SmtpConfig,
    from: Mailbox,
    transport: AsyncSmtpTransport<Tokio1Executor>,
    fallback: Option<FallbackLane>,
    stats: MailTransportStats,
    /// Where template overrides are read per send (none: always the code defaults).
    templates: Option<sqlx::PgPool>,
    /// Where the staff-chosen sender name is read per send (none: always `MAIL_FROM_NAME`).
    sender: Option<(
        std::sync::Arc<dyn ports::settings::MailSenderPort>,
        sqlx::PgPool,
    )>,
}

impl Smtp {
    /// Builds the transport (no connection is made here). Fails on a bad host or from address.
    pub fn new(cfg: SmtpConfig) -> Result<Self, String> {
        let from_address = cfg
            .from_address
            .parse()
            .map_err(|_| "MAIL_FROM is not a valid e-mail address".to_string())?;
        let from = Mailbox::new(
            Some(cfg.from_name.clone()).filter(|n| !n.trim().is_empty()),
            from_address,
        );
        let transport = build_transport(
            "SMTP_HOST",
            &cfg.host,
            cfg.port,
            cfg.tls,
            cfg.username.as_ref().zip(cfg.password.as_ref()),
        )?;
        let fallback = match &cfg.fallback {
            None => None,
            Some(fb) => Some(FallbackLane {
                transport: build_transport(
                    "MAIL_FALLBACK_HOST",
                    &fb.host,
                    fb.port,
                    fb.tls,
                    fb.username.as_ref().zip(fb.password.as_ref()),
                )?,
                from_address: match &fb.from_address {
                    Some(a) => Some(
                        a.parse::<lettre::Address>()
                            .map_err(|_| "MAIL_FALLBACK_FROM is not a valid e-mail address")?,
                    )
                    .filter(|a| *a != from.email),
                    None => None,
                },
            }),
        };
        let stats = MailTransportStats::new(FailoverPolicy::default(), fallback.is_some());
        Ok(Smtp {
            cfg,
            from,
            transport,
            fallback,
            stats,
            templates: None,
            sender: None,
        })
    }

    /// Breaker tuning (tests shorten the cooldown). Resets the counters.
    #[must_use]
    pub fn with_failover_policy(mut self, policy: FailoverPolicy) -> Self {
        self.stats = MailTransportStats::new(policy, self.fallback.is_some());
        self
    }

    /// Counters and breaker state of the transports (for `/metrics`).
    pub fn transport_stats(&self) -> MailTransportStats {
        self.stats.clone()
    }

    /// Sends through the primary, or through the fallback when the primary fails for its own
    /// reasons (see `mail_failover.rs`). Returns the transport that accepted the mail. Errors
    /// never carry the recipient.
    async fn dispatch(&self, message: Message) -> Result<Lane, NotifyError> {
        let stats = &self.stats;
        let Some(fb) = &self.fallback else {
            return match self.transport.send(message).await {
                Ok(_) => {
                    stats.sent(Lane::Primary);
                    Ok(Lane::Primary)
                }
                Err(e) => {
                    let e = map_error(&e);
                    if is_recipient_rejection(&e) {
                        stats.rejected();
                    } else {
                        stats.failed(Lane::Primary);
                    }
                    Err(e)
                }
            };
        };
        let breaker = &stats.shared().breaker;
        let route = breaker.route(std::time::Instant::now());
        if route == Route::Probe {
            tracing::info!("mail: probing the primary transport again");
        }
        if route == Route::FallbackFirst {
            match self.send_fallback(fb, &message).await {
                Ok(()) => return Ok(Lane::Fallback),
                Err(e) if is_recipient_rejection(&e) => return Err(e),
                Err(_) => stats.failover(),
            }
            return match self.send_primary(&message).await {
                Ok(()) => Ok(Lane::Primary),
                Err(e) => Err(e),
            };
        }
        match self.send_primary(&message).await {
            Ok(()) => Ok(Lane::Primary),
            Err(e) if is_recipient_rejection(&e) => Err(e),
            Err(primary_err) => {
                stats.failover();
                tracing::warn!(error = %primary_err, "primary mail transport failed, trying the fallback");
                match self.send_fallback(fb, &message).await {
                    Ok(()) => Ok(Lane::Fallback),
                    // The address is bad: tell the caller that, not the provider trouble.
                    Err(e) if is_recipient_rejection(&e) => Err(e),
                    Err(_) => Err(primary_err),
                }
            }
        }
    }

    /// One try on the primary; feeds the breaker and the counters.
    async fn send_primary(&self, message: &Message) -> Result<(), NotifyError> {
        let breaker = &self.stats.shared().breaker;
        match self.transport.send(message.clone()).await {
            Ok(_) => {
                if breaker.primary_ok() {
                    tracing::info!("mail: primary transport is back");
                }
                self.stats.sent(Lane::Primary);
                Ok(())
            }
            Err(e) => {
                let e = map_error(&e);
                if is_recipient_rejection(&e) {
                    // The provider answered: it is alive, the address is the problem.
                    breaker.primary_ok();
                    self.stats.rejected();
                } else {
                    self.stats.failed(Lane::Primary);
                    if breaker.primary_failed(std::time::Instant::now()) {
                        self.stats.opened();
                        tracing::warn!("mail: primary transport failing, preferring the fallback");
                    }
                }
                Err(e)
            }
        }
    }

    /// One try on the fallback, under its own sender address when it has one.
    async fn send_fallback(&self, fb: &FallbackLane, message: &Message) -> Result<(), NotifyError> {
        let result = match &fb.from_address {
            None => fb.transport.send(message.clone()).await.map(|_| ()),
            Some(addr) => {
                let mut m = message.clone();
                let name = m
                    .headers()
                    .get::<lettre::message::header::From>()
                    .and_then(|h| lettre::message::Mailboxes::from(h).into_single())
                    .and_then(|mb| mb.name);
                Self::set_from(&mut m, Mailbox::new(name, addr.clone()));
                let envelope =
                    lettre::address::Envelope::new(Some(addr.clone()), m.envelope().to().to_vec())
                        .map_err(|_| NotifyError::BadResponse)?;
                fb.transport
                    .send_raw(&envelope, &m.formatted())
                    .await
                    .map(|_| ())
            }
        };
        match result {
            Ok(()) => {
                self.stats.sent(Lane::Fallback);
                Ok(())
            }
            Err(e) => {
                let e = map_error(&e);
                if is_recipient_rejection(&e) {
                    self.stats.rejected();
                } else {
                    self.stats.failed(Lane::Fallback);
                }
                Err(e)
            }
        }
    }

    /// Reads the staff-edited login-code templates (`notify.templates`) on every send.
    #[must_use]
    pub fn with_templates(mut self, pool: sqlx::PgPool) -> Self {
        self.templates = Some(pool);
        self
    }

    /// Reads the sender display name staff set in the brand settings on every send (decisions
    /// §108). The address always stays `MAIL_FROM`. When the port has no name or fails, the
    /// name from `MAIL_FROM_NAME` is used.
    #[must_use]
    pub fn with_sender_port(
        mut self,
        port: std::sync::Arc<dyn ports::settings::MailSenderPort>,
        pool: sqlx::PgPool,
    ) -> Self {
        self.sender = Some((port, pool));
        self
    }

    /// The `From` mailbox for a send: the staff-chosen name when there is one, else the default.
    pub async fn from_mailbox(&self, locale: &str) -> Mailbox {
        let Some((port, pool)) = &self.sender else {
            return self.from.clone();
        };
        let name = match pool.acquire().await {
            Ok(mut conn) => match port.sender_name(&mut conn, locale).await {
                Ok(n) => n,
                Err(_) => {
                    tracing::warn!("mail sender name unavailable, using the default");
                    None
                }
            },
            Err(_) => None,
        };
        self.mailbox_named(name)
    }

    /// The default mailbox, or the same address under `name` (blank names are ignored).
    pub(crate) fn mailbox_named(&self, name: Option<String>) -> Mailbox {
        match name.filter(|n| !n.trim().is_empty()) {
            Some(n) => Mailbox::new(Some(n), self.from.email.clone()),
            None => self.from.clone(),
        }
    }

    /// Replaces the `From` header of a built message (the envelope sender is unchanged: same
    /// address).
    fn set_from(message: &mut Message, from: Mailbox) {
        message
            .headers_mut()
            .set(lettre::message::header::From::from(
                lettre::message::Mailboxes::from(from),
            ));
    }

    /// Sends a login code. `valid_minutes` is how long the code stays valid; `locale` decides
    /// which language comes first (`en`, otherwise Persian first).
    pub async fn send_otp(
        &self,
        to_email: &str,
        code: &str,
        valid_minutes: u32,
        locale: &str,
    ) -> Result<(), NotifyError> {
        // One indexed query; a failure there means "defaults" (the login code must go out).
        let overrides = match &self.templates {
            Some(pool) => Overrides::load(pool, AUTH_OTP, Channel::Email).await,
            None => Overrides::none(),
        };
        let mut message =
            self.build_otp_message_with(&overrides, to_email, code, valid_minutes, locale)?;
        Self::set_from(&mut message, self.from_mailbox(locale).await);
        let lane = self.dispatch(message).await?;
        tracing::info!(transport = lane.as_str(), "otp e-mail sent");
        Ok(())
    }

    /// The complete message (headers, multipart text + HTML). Pure: no network.
    pub fn build_otp_message(
        &self,
        to_email: &str,
        code: &str,
        valid_minutes: u32,
        locale: &str,
    ) -> Result<Message, NotifyError> {
        self.build_otp_message_with(&Overrides::none(), to_email, code, valid_minutes, locale)
    }

    /// Like [`Smtp::build_otp_message`] with staff-edited templates applied.
    pub fn build_otp_message_with(
        &self,
        overrides: &Overrides,
        to_email: &str,
        code: &str,
        valid_minutes: u32,
        locale: &str,
    ) -> Result<Message, NotifyError> {
        let to: Mailbox = to_email.parse().map_err(|_| NotifyError::BadRecipient)?;
        if code.is_empty() || !code.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(NotifyError::BadRecipient);
        }
        let c = render_otp_with(overrides, &self.cfg.brand, code, valid_minutes, locale);
        self.build_message(to, &c.subject, c.text, c.html)
    }

    /// Headers plus a text and an HTML part (plain first). Pure: no network.
    pub(crate) fn build_message(
        &self,
        to: Mailbox,
        subject: &str,
        text: String,
        html: String,
    ) -> Result<Message, NotifyError> {
        self.build_message_with(to, subject, text, html, None)
    }

    /// A marketing message: the ordinary one plus `List-Unsubscribe`, `List-Unsubscribe-Post`
    /// (RFC 8058 one click) and `Precedence: bulk`. The URL must be an http(s) address without
    /// spaces, quotes or angle brackets, so it can never break out of the header. Pure.
    pub fn build_marketing_message(
        &self,
        to_email: &str,
        mail: &crate::mail::CustomerMail,
        unsubscribe_url: &str,
    ) -> Result<Message, NotifyError> {
        if !crate::markdown::safe_url(unsubscribe_url) {
            return Err(NotifyError::BadResponse);
        }
        let to: Mailbox = to_email.parse().map_err(|_| NotifyError::BadRecipient)?;
        self.build_message_with(
            to,
            &mail.subject,
            mail.text.clone(),
            mail.html.clone(),
            Some(unsubscribe_url),
        )
    }

    fn build_message_with(
        &self,
        to: Mailbox,
        subject: &str,
        text: String,
        html: String,
        unsubscribe_url: Option<&str>,
    ) -> Result<Message, NotifyError> {
        use lettre::message::header::{HeaderName, HeaderValue};
        let part = |ct: ContentType, body: String| -> Result<SinglePart, NotifyError> {
            // Quoted-printable keeps the code readable in the raw message and the parts small.
            let body = Body::new_with_encoding(
                body,
                lettre::message::header::ContentTransferEncoding::QuotedPrintable,
            )
            .map_err(|_| NotifyError::BadResponse)?;
            Ok(SinglePart::builder().header(ct).body(body))
        };
        let mut builder = Message::builder()
            .from(self.from.clone())
            .to(to)
            .subject(subject);
        if let Some(url) = unsubscribe_url {
            builder = builder
                .raw_header(HeaderValue::new(
                    HeaderName::new_from_ascii_str("List-Unsubscribe"),
                    format!("<{url}>"),
                ))
                .raw_header(HeaderValue::new(
                    HeaderName::new_from_ascii_str("List-Unsubscribe-Post"),
                    "List-Unsubscribe=One-Click".to_owned(),
                ))
                .raw_header(HeaderValue::new(
                    HeaderName::new_from_ascii_str("Precedence"),
                    "bulk".to_owned(),
                ));
        }
        builder
            .multipart(
                MultiPart::alternative()
                    .singlepart(part(ContentType::TEXT_PLAIN, text)?)
                    .singlepart(part(ContentType::TEXT_HTML, html)?),
            )
            .map_err(|_| NotifyError::BadResponse)
    }

    /// The brand shown in mails (`APP_BRAND_NAME`).
    pub fn brand(&self) -> &str {
        &self.cfg.brand
    }
}

#[async_trait::async_trait]
impl crate::mail::MailSink for Smtp {
    /// In the default locale (`fa`); see [`crate::mail::MailSink::send_mail_in`].
    async fn send_mail(
        &self,
        to_email: &str,
        mail: &crate::mail::CustomerMail,
    ) -> Result<(), NotifyError> {
        self.send_mail_in(to_email, mail, DEFAULT_LOCALE).await
    }

    async fn send_marketing(
        &self,
        to_email: &str,
        mail: &crate::mail::CustomerMail,
        unsubscribe_url: &str,
    ) -> Result<(), NotifyError> {
        self.send_marketing_in(to_email, mail, unsubscribe_url, DEFAULT_LOCALE)
            .await
    }

    async fn send_mail_in(
        &self,
        to_email: &str,
        mail: &crate::mail::CustomerMail,
        locale: &str,
    ) -> Result<(), NotifyError> {
        let to: Mailbox = to_email.parse().map_err(|_| NotifyError::BadRecipient)?;
        let message =
            self.build_message(to, &mail.subject, mail.text.clone(), mail.html.clone())?;
        self.send_from(message, locale).await
    }

    async fn send_marketing_in(
        &self,
        to_email: &str,
        mail: &crate::mail::CustomerMail,
        unsubscribe_url: &str,
        locale: &str,
    ) -> Result<(), NotifyError> {
        let message = self.build_marketing_message(to_email, mail, unsubscribe_url)?;
        self.send_from(message, locale).await
    }
}

/// Sender-name locale of mails whose caller names none.
const DEFAULT_LOCALE: &str = "fa";

impl Smtp {
    /// Sends `message` under the sender name of `locale`.
    async fn send_from(&self, mut message: Message, locale: &str) -> Result<(), NotifyError> {
        Self::set_from(&mut message, self.from_mailbox(locale).await);
        let lane = self.dispatch(message).await?;
        tracing::debug!(transport = lane.as_str(), "mail sent");
        Ok(())
    }
}

#[cfg(test)]
impl Smtp {
    /// Test only: plaintext transports to local fake servers (production has none).
    pub(crate) fn plaintext_for_tests(mut self, primary: u16, fallback: Option<u16>) -> Self {
        let plain = |port: u16| {
            AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous("127.0.0.1")
                .port(port)
                .timeout(Some(Duration::from_secs(5)))
                .build()
        };
        self.transport = plain(primary);
        if let (Some(lane), Some(port)) = (self.fallback.as_mut(), fallback) {
            lane.transport = plain(port);
        }
        self
    }
}

/// One lettre transport; plaintext does not exist. `key` names the host variable in errors
/// (never the value).
fn build_transport(
    key: &str,
    host: &str,
    port: u16,
    tls: SmtpTls,
    credentials: Option<(&String, &Secret)>,
) -> Result<AsyncSmtpTransport<Tokio1Executor>, String> {
    let builder = match tls {
        SmtpTls::Implicit => AsyncSmtpTransport::<Tokio1Executor>::relay(host),
        SmtpTls::StartTls => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host),
    }
    .map_err(|_| format!("{key} is not a valid host name"))?;
    let mut builder = builder.port(port).timeout(Some(TIMEOUT));
    if let Some((user, pass)) = credentials {
        builder = builder.credentials(Credentials::new(user.clone(), pass.expose().to_owned()));
    }
    Ok(builder.build())
}

/// Transient (4xx, connection, timeout) vs permanent (5xx) like the other adapters. The lettre
/// error text is never forwarded: it may echo the recipient.
fn map_error(e: &lettre::transport::smtp::Error) -> NotifyError {
    if e.is_permanent() {
        let code = e.status().map(|c| i64::from(u16::from(c))).unwrap_or(550);
        NotifyError::Provider(code)
    } else if e.is_transient() || e.is_timeout() || e.is_response() {
        NotifyError::Unreachable
    } else if e.is_client() || e.is_tls() {
        NotifyError::BadResponse
    } else {
        NotifyError::Unreachable
    }
}

/// Subject, plain text and HTML of a login-code mail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtpMail {
    pub subject: String,
    pub text: String,
    pub html: String,
}

/// Persian digits for the Persian text; the code itself stays ASCII (easy to copy).
fn fa_digits(n: u32) -> String {
    n.to_string()
        .chars()
        .map(|c| char::from_u32(0x06F0 + c as u32 - '0' as u32).unwrap_or(c))
        .collect()
}

/// HTML-escapes text for a mail body or attribute (`&`, `<`, `>`, `"`, `'`).
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// The default login-code mail (no overrides); see [`render_otp_with`].
pub fn render_otp(brand: &str, code: &str, valid_minutes: u32, locale: &str) -> OtpMail {
    render_otp_with(&Overrides::none(), brand, code, valid_minutes, locale)
}

/// Short, image-free, link-free, tracking-free body. Persian first by default, English below
/// (English first for locale `en`). Each language block comes from the `auth.otp` e-mail template
/// of that locale (override or default); the subject from the first block's template. The plain
/// text part is the rendered template; the HTML part is built from the rendered text with
/// **everything escaped**, so neither variable values nor template text can inject markup.
pub fn render_otp_with(
    overrides: &Overrides,
    brand: &str,
    code: &str,
    valid_minutes: u32,
    locale: &str,
) -> OtpMail {
    let english_first = locale.eq_ignore_ascii_case("en");
    let block = |loc: &str| -> (String, String) {
        // Persian digits for the Persian text; the code itself stays ASCII (easy to copy).
        let minutes = if loc == "fa" {
            fa_digits(valid_minutes)
        } else {
            valid_minutes.to_string()
        };
        let values = [
            ("brand", brand),
            ("code", code),
            ("valid_minutes", minutes.as_str()),
        ];
        // The catalog always has both locales; the fallback only guards a future catalog edit.
        let r = overrides
            .render_own(AUTH_OTP, Channel::Email, loc, &values)
            .unwrap_or(crate::render::Rendered {
                subject: Some(String::new()),
                body: String::new(),
            });
        (r.subject.unwrap_or_default(), r.body)
    };
    let (fa_subject, fa_body) = block("fa");
    let (en_subject, en_body) = block("en");

    let html_block = |body: &str, dir: &str| {
        let paragraphs: String = body
            .split("\n\n")
            .filter(|p| !p.trim().is_empty())
            .map(|p| {
                let p = p.trim();
                if p == code {
                    format!(
                        "<p style=\"margin:0 0 12px;font-size:28px;font-weight:bold;letter-spacing:6px;direction:ltr\">{}</p>",
                        escape_html(p)
                    )
                } else {
                    format!(
                        "<p style=\"margin:0 0 12px\">{}</p>",
                        escape_html(p).replace('\n', "<br>")
                    )
                }
            })
            .collect();
        format!(
            "<div dir=\"{dir}\" style=\"text-align:{align};margin:0 0 24px\">{paragraphs}</div>",
            align = if dir == "rtl" { "right" } else { "left" },
        )
    };

    let (first, second, first_dir, second_dir, subject) = if english_first {
        (&en_body, &fa_body, "ltr", "rtl", en_subject)
    } else {
        (&fa_body, &en_body, "rtl", "ltr", fa_subject)
    };
    let text = format!("{first}\n\n--\n\n{second}\n");
    let html = format!(
        "<!DOCTYPE html><html><body style=\"font-family:Tahoma,Arial,sans-serif;font-size:15px;color:#111111;padding:16px\">{}{}</body></html>",
        html_block(first, first_dir),
        html_block(second, second_dir),
    );
    OtpMail {
        subject,
        text,
        html,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn smtp(port: u16) -> Smtp {
        Smtp::new(SmtpConfig {
            host: "smtp.example.com".into(),
            port,
            tls: SmtpTls::for_port(port),
            username: Some("user".into()),
            password: Some(Secret::new("pw")),
            from_address: "no-reply@example.com".into(),
            from_name: "Acme".into(),
            brand: "Acme".into(),
            fallback: None,
        })
        .expect("config")
    }

    #[test]
    fn sender_name_override_keeps_the_address() {
        let s = smtp(587);
        let default = s.mailbox_named(None);
        assert_eq!(default.name.as_deref(), Some("Acme"));
        assert_eq!(s.mailbox_named(Some("  ".into())), default);
        let named = s.mailbox_named(Some("Support Team".into()));
        assert_eq!(named.name.as_deref(), Some("Support Team"));
        assert_eq!(named.email.to_string(), "no-reply@example.com");
        let mut msg = s
            .build_otp_message("to@example.org", "123456", 2, "en")
            .expect("message");
        Smtp::set_from(&mut msg, named);
        let raw = String::from_utf8(msg.formatted()).expect("utf8");
        assert!(
            raw.contains("From: \"Support Team\" <no-reply@example.com>"),
            "{raw}"
        );
        assert_eq!(
            msg.envelope().from().map(ToString::to_string).as_deref(),
            Some("no-reply@example.com")
        );
    }

    #[test]
    fn tls_mode_follows_port() {
        assert_eq!(SmtpTls::for_port(465), SmtpTls::Implicit);
        assert_eq!(SmtpTls::for_port(587), SmtpTls::StartTls);
        assert_eq!(SmtpTls::for_port(25), SmtpTls::StartTls);
        assert_eq!(SmtpTls::for_port(2525), SmtpTls::StartTls);
    }

    #[test]
    fn bad_from_or_host_is_rejected() {
        let mut cfg = SmtpConfig {
            host: "smtp.example.com".into(),
            port: 587,
            tls: SmtpTls::StartTls,
            username: None,
            password: None,
            from_address: "not an address".into(),
            from_name: String::new(),
            brand: "B".into(),
            fallback: None,
        };
        assert!(Smtp::new(cfg.clone()).is_err());
        cfg.from_address = "a@example.com".into();
        assert!(Smtp::new(cfg).is_ok());
    }

    #[test]
    fn persian_first_with_english_below() {
        let m = render_otp("Acme", "123456", 2, "fa");
        assert_eq!(m.subject, "کد ورود Acme");
        assert!(m.text.contains("123456"));
        assert!(m.html.contains("123456"));
        assert!(m.text.contains("۲ دقیقه"));
        assert!(m.text.contains("valid for 2 minutes"));
        assert!(m.text.contains("ignore this email"));
        assert!(m.text.contains("نادیده بگیرید"));
        let fa = m.text.find("کد ورود شما").expect("fa");
        let en = m.text.find("sign-in code").expect("en");
        assert!(fa < en);
        assert!(m.html.contains("dir=\"rtl\""));
        assert!(m.html.contains("dir=\"ltr\""));
    }

    #[test]
    fn english_first_for_en_locale() {
        let m = render_otp("Acme", "123456", 5, "en");
        assert_eq!(m.subject, "Acme sign-in code");
        assert!(m.text.find("sign-in code").expect("en") < m.text.find("کد ورود").expect("fa"));
    }

    #[test]
    fn no_links_images_or_tracking() {
        let m = render_otp("Acme", "123456", 2, "fa");
        for s in [&m.text, &m.html] {
            let l = s.to_lowercase();
            for bad in ["http", "<a ", "<img", "<script", "src=", "href"] {
                assert!(!l.contains(bad), "{bad}");
            }
        }
    }

    #[test]
    fn brand_is_html_escaped() {
        let m = render_otp("A<b>&Co", "123456", 2, "fa");
        assert!(!m.html.contains("<b>"));
        assert!(m.html.contains("A&lt;b&gt;&amp;Co"));
    }

    fn ov(locale: &str, subject: &str, body: &str) -> crate::render::StoredOverride {
        crate::render::StoredOverride {
            event: AUTH_OTP.into(),
            channel: "email".into(),
            locale: locale.into(),
            subject: Some(subject.into()),
            body: body.into(),
            enabled: true,
        }
    }

    #[test]
    fn override_replaces_its_block_and_subject() {
        let o = Overrides::from_rows(vec![ov(
            "fa",
            "موضوع {{brand}}",
            "کد: {{code}} برای {{valid_minutes}}",
        )]);
        let m = render_otp_with(&o, "Acme", "123456", 2, "fa");
        assert_eq!(m.subject, "موضوع Acme");
        assert!(
            m.text
                .starts_with("کد: 123456 برای ۲\n\n--\n\nYour Acme sign-in code")
        );
        // The English block keeps its default; English-first mails use the English subject.
        let m = render_otp_with(&o, "Acme", "123456", 2, "en");
        assert_eq!(m.subject, "Acme sign-in code");
        assert!(m.text.contains("کد: 123456 برای ۲"));
    }

    #[test]
    fn html_escapes_template_text_and_values() {
        let o = Overrides::from_rows(vec![ov(
            "en",
            "s",
            "<script>alert(1)</script> {{brand}}\n\n{{code}}",
        )]);
        let m = render_otp_with(&o, "A<b>&\"Co", "123456", 2, "en");
        assert!(!m.html.contains("<script>"));
        assert!(
            m.html
                .contains("&lt;script&gt;alert(1)&lt;/script&gt; A&lt;b&gt;&amp;&quot;Co")
        );
        assert!(!m.html.contains("<b>"));
        // The code paragraph keeps the big style.
        assert!(m.html.contains(
            "font-size:28px;font-weight:bold;letter-spacing:6px;direction:ltr\">123456</p>"
        ));
    }

    #[test]
    fn message_headers_and_multipart() {
        let msg = smtp(587)
            .build_otp_message("User@Example.org", "654321", 2, "fa")
            .expect("message");
        let raw = String::from_utf8(msg.formatted()).expect("utf8");
        let head = raw.split("\r\n\r\n").next().expect("head").to_owned();
        assert!(head.contains("From: Acme <no-reply@example.com>"), "{head}");
        assert!(head.contains("To: User@Example.org"), "{head}");
        assert!(head.contains("Subject: "), "{head}");
        assert!(head.contains("MIME-Version: 1.0"), "{head}");
        assert!(head.contains("multipart/alternative"), "{head}");
        assert!(raw.contains("text/plain"));
        assert!(raw.contains("text/html"));
        assert!(raw.contains("654321"));
        let plain = raw.find("text/plain").expect("plain");
        let html = raw.find("text/html").expect("html");
        assert!(plain < html, "plain part must come first");
        assert!(!raw.to_lowercase().contains("list-unsubscribe"));
    }

    #[test]
    fn marketing_message_has_one_click_unsubscribe_headers() {
        let mail = crate::mail::CustomerMail {
            subject: "Offers".into(),
            text: "hello".into(),
            html: "<p>hello</p>".into(),
        };
        let url = "https://app.example.com/api/v1/public/unsubscribe/u1.abc.def";
        let msg = smtp(587)
            .build_marketing_message("user@example.org", &mail, url)
            .expect("message");
        let raw = String::from_utf8(msg.formatted()).expect("utf8");
        let head = raw.split("\r\n\r\n").next().expect("head").to_owned();
        assert!(
            head.contains(&format!("List-Unsubscribe: <{url}>")),
            "{head}"
        );
        assert!(
            head.contains("List-Unsubscribe-Post: List-Unsubscribe=One-Click"),
            "{head}"
        );
        assert!(head.contains("Precedence: bulk"), "{head}");
        // An address that could break out of the header is refused.
        for bad in [
            "https://x.test/u>\r\nBcc: a@b.c",
            "https://x.test/ u",
            "javascript:alert(1)",
            "",
        ] {
            assert_eq!(
                smtp(587)
                    .build_marketing_message("user@example.org", &mail, bad)
                    .expect_err("must fail"),
                NotifyError::BadResponse,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn bad_recipient_or_code_is_refused() {
        let s = smtp(587);
        assert_eq!(
            s.build_otp_message("not-an-address", "123456", 2, "fa")
                .expect_err("must fail"),
            NotifyError::BadRecipient
        );
        assert_eq!(
            s.build_otp_message("a@example.org", "12 34\r\nBcc: x@y.z", 2, "fa")
                .expect_err("must fail"),
            NotifyError::BadRecipient
        );
    }
}
