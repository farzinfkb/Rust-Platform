//! Kavenegar `verify/lookup` (template messages: OTP `foweb`, welcome `newuser`, ...).

use std::{sync::Arc, time::Duration};

use kit_egress::{Egress, ResponseExt as _, Secret};
use serde_json::Value;

use crate::{NotifyError, iran_mobile_local};

/// Production origin of the Kavenegar API.
pub const DEFAULT_BASE_URL: &str = "https://api.kavenegar.com";

/// Largest answer read from the API.
const MAX_ANSWER: usize = 64 * 1024;

/// Settings of the Kavenegar adapter.
#[derive(Clone)]
pub struct KavenegarConfig {
    /// API key. It is part of the request path, so request URLs are secret too.
    pub api_key: Secret,
    /// Template used for login codes.
    pub otp_template: String,
    /// Overridable for tests.
    pub base_url: String,
}

/// Sends SMS template messages through Kavenegar.
#[derive(Clone)]
pub struct Kavenegar {
    cfg: KavenegarConfig,
    egress: Arc<Egress>,
}

impl Kavenegar {
    /// An adapter that sends its requests through `egress`.
    pub fn new(cfg: KavenegarConfig, egress: Arc<Egress>) -> Self {
        Kavenegar { cfg, egress }
    }

    /// Sends a login code with the OTP template.
    ///
    /// # Errors
    ///
    /// Those of [`Kavenegar::lookup`].
    pub async fn send_otp(&self, phone: &str, code: &str) -> Result<(), NotifyError> {
        self.lookup(phone, &self.cfg.otp_template, &[code]).await
    }

    /// Template message with up to three tokens (`token`, `token2`, `token3`).
    ///
    /// # Errors
    ///
    /// * [`NotifyError::BadRecipient`]: not an Iranian mobile number, no token, more than three, or
    ///   one that is empty or has white space.
    /// * [`NotifyError::Unreachable`]: no answer, a gateway's error page (also for too many requests),
    ///   or an answer over 64 KB.
    /// * [`NotifyError::Provider`]: the API's own status code.
    /// * [`NotifyError::BadResponse`]: an answer that is not the API's JSON.
    pub async fn lookup(
        &self,
        phone: &str,
        template: &str,
        tokens: &[&str],
    ) -> Result<(), NotifyError> {
        let receptor = iran_mobile_local(phone).ok_or(NotifyError::BadRecipient)?;
        if tokens.is_empty()
            || tokens.len() > 3
            || tokens
                .iter()
                .any(|t| t.is_empty() || t.contains(char::is_whitespace))
        {
            return Err(NotifyError::BadRecipient);
        }
        let mut form = vec![("receptor", receptor.as_str()), ("template", template)];
        for (name, t) in ["token", "token2", "token3"].iter().zip(tokens) {
            form.push((name, t));
        }
        let body = form_encode(&form);
        // The key is part of the path; never log this URL or errors that may contain it.
        let url = format!(
            "{}/v1/{}/verify/lookup.json",
            self.cfg.base_url.trim_end_matches('/'),
            self.cfg.api_key.expose()
        );
        let resp = self
            .egress
            .post(&url)
            .map_err(|_| NotifyError::Unreachable)?
            .header(
                kit_egress::header::CONTENT_TYPE,
                kit_egress::header::HeaderValue::from_static("application/x-www-form-urlencoded"),
            )
            .body(body)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|_| NotifyError::Unreachable)?;
        let status = resp.status();
        let try_again = status.is_server_error() || status.as_u16() == 429;
        let bytes = resp
            .bytes_capped(MAX_ANSWER)
            .await
            .map_err(|_| NotifyError::Unreachable)?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| {
            // A gateway's error page, not an answer of the API: trying again may help.
            if try_again {
                NotifyError::Unreachable
            } else {
                NotifyError::BadResponse
            }
        })?;
        match v.pointer("/return/status").and_then(Value::as_i64) {
            Some(200) => {
                tracing::info!(template, "sms sent");
                Ok(())
            }
            Some(code) => Err(NotifyError::Provider(code)),
            None => Err(NotifyError::BadResponse),
        }
    }
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    let enc = |s: &str| {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    };
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}
