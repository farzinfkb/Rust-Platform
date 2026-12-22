//! Port for delivering OTP codes (SMS via Kavenegar, e-mail via the relay: notify module).

use std::sync::Mutex;

use crate::Identifier;

/// Delivery of one-time codes by SMS or e-mail, implemented by the app.
///
/// A failed delivery is only logged, with the error text: the client gets the usual answer. The
/// error must therefore contain neither the code nor the identifier.
#[async_trait::async_trait]
pub trait OtpSender: Send + Sync {
    /// Delivers `code` to the identifier. Must never log the code or the identifier in clear.
    async fn send(&self, to: &Identifier, code: &str) -> Result<(), String>;
}

/// Keeps sent codes in memory (tests, and local dev together with a fixed code).
#[derive(Default)]
pub struct MemorySender {
    sent: Mutex<Vec<(Identifier, String)>>,
}

impl MemorySender {
    /// The last code sent to `to`.
    pub fn last_code(&self, to: &Identifier) -> Option<String> {
        let sent = self.sent.lock().ok()?;
        sent.iter()
            .rev()
            .find(|(i, _)| i == to)
            .map(|(_, c)| c.clone())
    }

    /// Number of codes sent so far, to all recipients.
    pub fn count(&self) -> usize {
        self.sent.lock().map(|s| s.len()).unwrap_or(0)
    }
}

#[async_trait::async_trait]
impl OtpSender for MemorySender {
    async fn send(&self, to: &Identifier, code: &str) -> Result<(), String> {
        if let Ok(mut s) = self.sent.lock() {
            s.push((to.clone(), code.to_string()));
        }
        Ok(())
    }
}
