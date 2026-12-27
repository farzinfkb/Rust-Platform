//! E-mail over SMTP (login codes). TLS is always on: port 465 uses implicit TLS, every other port
//! requires STARTTLS (no plaintext fallback). The mail goes straight to the SMTP host, not
//! through the egress relay. Errors never carry the recipient, the code or the password.

#[cfg(test)]
use std::time::Duration;

use kit_egress::Secret;
use lettre::{
    Message,
    message::{Body, Mailbox, MultiPart, SinglePart, header::ContentType},
    transport::smtp::authentication::Credentials,
};

use crate::{
    NotifyError,
    catalog::{AUTH_OTP, Channel},
    mail_failover::{
        FailoverPolicy, Lane, MailTransportStats, Route, is_about_address, is_recipient_rejection,
    },
    render::Overrides,
    smtp_transport::Transport,
};

/// Port that means implicit TLS (SMTPS).
pub const SMTPS_PORT: u16 = 465;
/// Mail submission port, secured with STARTTLS.
pub const DEFAULT_SUBMISSION_PORT: u16 = 587;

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

/// The optional second transport. Same TLS rules as the primary.
#[derive(Clone)]
pub struct SmtpFallback {
    /// SMTP server host name.
    pub host: String,
    /// SMTP server port.
    pub port: u16,
    /// How the connection is secured.
    pub tls: SmtpTls,
    /// Authentication is used only when both are set.
    pub username: Option<String>,
    /// Password for `username`.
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

/// Settings of the SMTP mailer.
#[derive(Clone)]
pub struct SmtpConfig {
    /// Host name of the primary SMTP server.
    pub host: String,
    /// Port of the primary SMTP server.
    pub port: u16,
    /// How the connection to the primary is secured.
    pub tls: SmtpTls,
    /// Authentication is used only when both are set.
    pub username: Option<String>,
    /// Password for `username`.
    pub password: Option<Secret>,
    /// Envelope and header sender address (`MAIL_FROM`).
    pub from_address: String,
    /// Default sender display name (`MAIL_FROM_NAME`); blank means none.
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

/// What a second copy of a message would mean.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Copies {
    /// Harmless: try the other transport whenever the outcome is unknown.
    Allowed,
    /// Not wanted: stop when the message may already have been delivered.
    Avoid,
}

#[derive(Clone)]
struct FallbackLane {
    transport: Transport,
    /// Set only when it differs from the primary address.
    from_address: Option<lettre::Address>,
}

/// SMTP mailer for login codes and customer mails, with an optional fallback transport. Clones
/// share the breaker and the counters.
#[derive(Clone)]
pub struct Smtp {
    cfg: SmtpConfig,
    from: Mailbox,
    transport: Transport,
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
    /// Builds the transports; the first send connects.
    ///
    /// # Errors
    ///
    /// A sentence naming the setting when a host name or a sender address is not valid; it never
    /// repeats the value.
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

    /// [`Smtp::try_lanes`]; an unknown outcome is only told apart when a copy would matter.
    pub(crate) async fn dispatch(
        &self,
        message: Message,
        copies: Copies,
    ) -> Result<Lane, NotifyError> {
        match self.try_lanes(message, copies).await {
            Err(NotifyError::Uncertain) if copies == Copies::Allowed => {
                Err(NotifyError::Unreachable)
            }
            r => r,
        }
    }

    /// Sends through the primary, or through the fallback when the primary fails for its own
    /// reasons (see `mail_failover.rs`). Returns the transport that accepted the mail. Errors
    /// never carry the recipient.
    async fn try_lanes(&self, message: Message, copies: Copies) -> Result<Lane, NotifyError> {
        let stats = &self.stats;
        let Some(fb) = &self.fallback else {
            return match self.transport.send(&message).await {
                Ok(()) => {
                    stats.sent(Lane::Primary);
                    Ok(Lane::Primary)
                }
                Err(e) => {
                    if is_about_address(&e) {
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
            let fallback_err = match self.send_fallback(fb, &message).await {
                Ok(()) => return Ok(Lane::Fallback),
                Err(e) if final_answer(&e, copies) => return Err(e),
                Err(e) => e,
            };
            stats.failover();
            return match self.send_primary(&message).await {
                Ok(()) => Ok(Lane::Primary),
                // What the fallback said about the address counts more than the primary's trouble.
                Err(e) if is_about_address(&fallback_err) && !settles(&e, copies) => {
                    Err(fallback_err)
                }
                Err(e) => Err(e),
            };
        }
        match self.send_primary(&message).await {
            Ok(()) => Ok(Lane::Primary),
            Err(e) if final_answer(&e, copies) => Err(e),
            Err(primary_err) => {
                stats.failover();
                tracing::warn!(error = %primary_err, "primary mail transport failed, trying the fallback");
                match self.send_fallback(fb, &message).await {
                    Ok(()) => Ok(Lane::Fallback),
                    // It is about the address: tell the caller that, not the provider trouble.
                    Err(e) if settles(&e, copies) => Err(e),
                    Err(_) => Err(primary_err),
                }
            }
        }
    }

    /// One try on the primary; feeds the breaker and the counters.
    async fn send_primary(&self, message: &Message) -> Result<(), NotifyError> {
        let breaker = &self.stats.shared().breaker;
        match self.transport.send(message).await {
            Ok(()) => {
                if breaker.primary_ok() {
                    tracing::info!("mail: primary transport is back");
                }
                self.stats.sent(Lane::Primary);
                Ok(())
            }
            Err(e) => {
                if is_about_address(&e) {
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
            None => fb.transport.send(message).await,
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
                fb.transport.send_raw(&envelope, &m.formatted()).await
            }
        };
        match result {
            Ok(()) => {
                self.stats.sent(Lane::Fallback);
                Ok(())
            }
            Err(e) => {
                if is_about_address(&e) {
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

    /// Reads the sender display name staff set in the brand settings on every send. The address
    /// always stays `MAIL_FROM`. When the port has no name or fails, the name from `MAIL_FROM_NAME`
    /// is used.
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
    pub(crate) fn set_from(message: &mut Message, from: Mailbox) {
        message
            .headers_mut()
            .set(lettre::message::header::From::from(
                lettre::message::Mailboxes::from(from),
            ));
    }

    /// Sends a login code. `valid_minutes` is how long the code stays valid; `locale` decides
    /// which language comes first (`en`, otherwise Persian first).
    ///
    /// A server that stays silent is given up: after 10 seconds before the message, 20 after it.
    /// The code then goes through the fallback, if there is one, even when the first may have
    /// arrived.
    ///
    /// # Errors
    ///
    /// * [`NotifyError::BadRecipient`]: not an e-mail address, or a code that is not letters and
    ///   digits.
    /// * [`NotifyError::Provider`] with 550 to 553: the address was refused; any other code is
    ///   about the account or the sender.
    /// * [`NotifyError::Provider`] with 450: the server could not check the address for now (its
    ///   domain has no answer); trying again may help.
    /// * [`NotifyError::Unreachable`]: no server took it; trying again may help.
    /// * [`NotifyError::BadResponse`]: TLS failed or the server lacks something the mail needs.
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
        let lane = self.dispatch(message, Copies::Allowed).await?;
        tracing::info!(transport = lane.as_str(), "otp e-mail sent");
        Ok(())
    }

    /// The complete message (headers, multipart text + HTML). Pure: no network.
    ///
    /// # Errors
    ///
    /// [`NotifyError::BadRecipient`] for a bad address or a code that is not letters and digits,
    /// [`NotifyError::BadResponse`] when the mail cannot be encoded.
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
    ///
    /// # Errors
    ///
    /// Those of [`Smtp::build_otp_message`].
    pub fn build_otp_message_with(
        &self,
        overrides: &Overrides,
        to_email: &str,
        code: &str,
        valid_minutes: u32,
        locale: &str,
    ) -> Result<Message, NotifyError> {
        let to = recipient(to_email)?;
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
    ///
    /// # Errors
    ///
    /// [`NotifyError::BadRecipient`] for a bad address, [`NotifyError::BadResponse`] for a refused
    /// URL or a mail that cannot be encoded.
    pub fn build_marketing_message(
        &self,
        to_email: &str,
        mail: &crate::mail::CustomerMail,
        unsubscribe_url: &str,
    ) -> Result<Message, NotifyError> {
        if !crate::markdown::safe_url(unsubscribe_url) {
            return Err(NotifyError::BadResponse);
        }
        let to = recipient(to_email)?;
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
            .subject(subject)
            // Set here, once per message: a copy sent through the second transport is recognised as the
            // same mail, and servers that do not add one themselves do not pass it on without.
            .message_id(Some(format!(
                "<{}@{}>",
                kit_db::new_id().simple(),
                self.from.email.domain()
            )));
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
        let to = recipient(to_email)?;
        let message =
            self.build_message(to, &mail.subject, mail.text.clone(), mail.html.clone())?;
        self.send_from(message, locale, Copies::Allowed).await
    }

    async fn send_marketing_in(
        &self,
        to_email: &str,
        mail: &crate::mail::CustomerMail,
        unsubscribe_url: &str,
        locale: &str,
    ) -> Result<(), NotifyError> {
        let message = self.build_marketing_message(to_email, mail, unsubscribe_url)?;
        self.send_from(message, locale, Copies::Avoid).await
    }
}

/// Sender-name locale of mails whose caller names none.
const DEFAULT_LOCALE: &str = "fa";

impl Smtp {
    /// Sends `message` under the sender name of `locale`.
    async fn send_from(
        &self,
        mut message: Message,
        locale: &str,
        copies: Copies,
    ) -> Result<(), NotifyError> {
        Self::set_from(&mut message, self.from_mailbox(locale).await);
        let lane = self.dispatch(message, copies).await?;
        tracing::debug!(transport = lane.as_str(), "mail sent");
        Ok(())
    }
}

#[cfg(test)]
impl Smtp {
    /// Test only: plaintext transports to local fake servers (production has none).
    pub(crate) fn plaintext_for_tests(mut self, primary: u16, fallback: Option<u16>) -> Self {
        let plain = |port: u16| Transport::plaintext_for_tests(port, Duration::from_secs(5));
        self.transport = plain(primary);
        if let (Some(lane), Some(port)) = (self.fallback.as_mut(), fallback) {
            lane.transport = plain(port);
        }
        self
    }

    /// Test only: a primary that is given up after `limit` per step.
    pub(crate) fn impatient_for_tests(mut self, primary: u16, limit: Duration) -> Self {
        self.transport = Transport::plaintext_for_tests(primary, limit);
        self
    }
}

/// Plaintext does not exist. `key` names the host variable in errors (never the value).
fn build_transport(
    key: &str,
    host: &str,
    port: u16,
    tls: SmtpTls,
    credentials: Option<(&String, &Secret)>,
) -> Result<Transport, String> {
    let credentials =
        credentials.map(|(user, pass)| Credentials::new(user.clone(), pass.expose().to_owned()));
    Transport::new(host, port, tls, credentials)
        .map_err(|_| format!("{key} is not a valid host name"))
}

/// The address alone: the `name<address>` form would let a caller write one mailbox in many ways,
/// past every limit that counts per address, and choose the name the mail shows.
pub(crate) fn recipient(to_email: &str) -> Result<Mailbox, NotifyError> {
    let address: lettre::Address = to_email.parse().map_err(|_| NotifyError::BadRecipient)?;
    Ok(Mailbox::new(None, address))
}

/// Whether the other transport must not be asked after this error.
fn final_answer(e: &NotifyError, copies: Copies) -> bool {
    is_recipient_rejection(e) || (copies == Copies::Avoid && *e == NotifyError::Uncertain)
}

/// Whether this error of the second transport tells more than the first one's trouble.
fn settles(e: &NotifyError, copies: Copies) -> bool {
    is_about_address(e) || final_answer(e, copies)
}

/// Subject, plain text and HTML of a login-code mail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtpMail {
    /// Subject line, taken from the template of the language shown first.
    pub subject: String,
    /// Plain-text part with both language blocks.
    pub text: String,
    /// HTML part with both language blocks, everything escaped.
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
    escape_html_into(&mut out, s.chars());
    out
}

/// [`escape_html`] appended to `out`, for text that arrives in small pieces.
pub(crate) fn escape_html_into(out: &mut String, text: impl IntoIterator<Item = char>) {
    for c in text {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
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
        let id = head.lines().find_map(|l| l.strip_prefix("Message-ID: "));
        assert!(
            id.is_some_and(|i| i.starts_with('<') && i.ends_with("@example.com>")),
            "{head}"
        );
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
        for named in [
            "x<user@example.org>",
            "X <user@example.org>",
            "<user@example.org>",
        ] {
            let built = s.build_otp_message(named, "123456", 2, "fa").map(|_| ());
            assert_eq!(built, Err(NotifyError::BadRecipient), "{named}");
        }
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
