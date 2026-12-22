//! What every customer mail shares: the rendered mail, the provider seam and the HTML wrapper.
//! The app's event mailers (which events, which texts) build on these.

use crate::NotifyError;
pub use crate::smtp::escape_html;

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

    /// [`MailSink::send_mail`] with the sender name of `locale` (`fa`, `en`, `ar`). The default
    /// ignores the locale.
    async fn send_mail_in(
        &self,
        to_email: &str,
        mail: &CustomerMail,
        _locale: &str,
    ) -> Result<(), NotifyError> {
        self.send_mail(to_email, mail).await
    }

    /// [`MailSink::send_marketing`] with the sender name of `locale`. The default ignores the
    /// locale.
    async fn send_marketing_in(
        &self,
        to_email: &str,
        mail: &CustomerMail,
        unsubscribe_url: &str,
        _locale: &str,
    ) -> Result<(), NotifyError> {
        self.send_marketing(to_email, mail, unsubscribe_url).await
    }
}

/// The shared mail page around ready-made (already escaped) HTML: font, padding and direction.
pub fn html_shell(inner: &str, locale: &str) -> String {
    let rtl = locale != "en";
    format!(
        "<!DOCTYPE html><html><body style=\"font-family:Tahoma,Arial,sans-serif;font-size:15px;color:#111111;padding:16px\"><div dir=\"{}\" style=\"text-align:{}\">{inner}</div></body></html>",
        if rtl { "rtl" } else { "ltr" },
        if rtl { "right" } else { "left" },
    )
}

/// Paragraphs split on blank lines, everything HTML-escaped, line breaks inside a paragraph kept.
pub fn text_to_html(body: &str, locale: &str) -> String {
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
