//! Kavenegar `verify/lookup` (template messages: OTP `foweb`, welcome `newuser`, ...).

use std::{sync::Arc, time::Duration};

use kit_egress::{Egress, Secret};
use serde_json::Value;

use crate::{NotifyError, iran_mobile_local};

pub const DEFAULT_BASE_URL: &str = "https://api.kavenegar.com";

#[derive(Clone)]
pub struct KavenegarConfig {
    pub api_key: Secret,
    /// Template used for login codes.
    pub otp_template: String,
    /// Overridable for tests.
    pub base_url: String,
}

#[derive(Clone)]
pub struct Kavenegar {
    cfg: KavenegarConfig,
    egress: Arc<Egress>,
}

impl Kavenegar {
    pub fn new(cfg: KavenegarConfig, egress: Arc<Egress>) -> Self {
        Kavenegar { cfg, egress }
    }

    /// Sends a login code with the OTP template.
    pub async fn send_otp(&self, phone: &str, code: &str) -> Result<(), NotifyError> {
        self.lookup(phone, &self.cfg.otp_template, &[code]).await
    }

    /// Template message with up to three tokens (`token`, `token2`, `token3`).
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
        let bytes = resp.bytes().await.map_err(|_| NotifyError::Unreachable)?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| NotifyError::BadResponse)?;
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
