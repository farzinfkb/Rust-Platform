//! One mail to one person about something they did or must know, written by the host.

use lettre::Message;
use lettre::message::header::{HeaderName, HeaderValue};

use crate::NotifyError;
use crate::smtp::{Copies, Smtp, recipient};

/// A mail the host has rendered itself, such as a password link. The parts go out as they are: escape
/// what people typed ([`escape_html`]).
///
/// [`escape_html`]: crate::escape_html
#[derive(Clone)]
#[non_exhaustive]
pub struct TransactionalMail {
    /// Address of the one recipient.
    pub to: String,
    /// Subject line, without line breaks.
    pub subject: String,
    /// Plain-text part.
    pub text: String,
    /// HTML part.
    pub html: String,
}

impl TransactionalMail {
    /// A mail with a plain-text and an HTML part of the same content.
    pub fn new(
        to: impl Into<String>,
        subject: impl Into<String>,
        text: impl Into<String>,
        html: impl Into<String>,
    ) -> Self {
        Self {
            to: to.into(),
            subject: subject.into(),
            text: text.into(),
            html: html.into(),
        }
    }
}

/// Shows nothing of the mail: it names a person and may hold a secret link.
impl std::fmt::Debug for TransactionalMail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransactionalMail").finish_non_exhaustive()
    }
}

impl Smtp {
    /// Sends `mail` through the primary or the fallback, marked `Auto-Submitted: auto-generated` so that
    /// no out-of-office answer comes back. `locale` picks the sender name only.
    ///
    /// A server that stays silent is given up as in [`Smtp::send_otp`]: the mail may then arrive twice.
    ///
    /// # Errors
    ///
    /// Those of [`Smtp::send_otp`], and [`NotifyError::BadResponse`] for a subject with a control
    /// character. None of them carries the recipient or the content.
    pub async fn send_transactional(
        &self,
        mail: &TransactionalMail,
        locale: &str,
    ) -> Result<(), NotifyError> {
        let mut message = self.build_transactional(mail)?;
        Self::set_from(&mut message, self.from_mailbox(locale).await);
        let lane = self.dispatch(message, Copies::Allowed).await?;
        tracing::info!(transport = lane.as_str(), "transactional e-mail sent");
        Ok(())
    }

    fn build_transactional(&self, mail: &TransactionalMail) -> Result<Message, NotifyError> {
        if mail.subject.chars().any(char::is_control) {
            return Err(NotifyError::BadResponse);
        }
        let to = recipient(&mail.to)?;
        let mut message =
            self.build_message(to, &mail.subject, mail.text.clone(), mail.html.clone())?;
        message.headers_mut().insert_raw(HeaderValue::new(
            HeaderName::new_from_ascii_str("Auto-Submitted"),
            "auto-generated".to_owned(),
        ));
        Ok(message)
    }
}
