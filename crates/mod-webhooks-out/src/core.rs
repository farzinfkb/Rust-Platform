//! The rules as plain functions: signatures, when to try again, which addresses can be told.

use std::fmt;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use kit_crypto::webhook::{self, standard};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;
use zeroize::Zeroizing;

/// Longest address, in bytes.
pub const MAX_URL: usize = 2048;

/// Most of an answer that the log keeps, in bytes.
pub const MAX_RESPONSE: usize = 1024;

/// How long after each failed attempt the next one comes. After the last there is none.
pub const RETRIES: [Duration; 8] = [
    Duration::from_secs(30),
    Duration::from_mins(2),
    Duration::from_mins(10),
    Duration::from_mins(30),
    Duration::from_hours(2),
    Duration::from_hours(6),
    Duration::from_hours(12),
    Duration::from_hours(24),
];

/// Attempts of one delivery.
pub const MAX_ATTEMPTS: usize = RETRIES.len() + 1;

/// Failures in a row, of any deliveries, after which an endpoint gets a pause. Not those that [`turns_down`] is about.
pub const PATIENCE: u32 = 3;

/// Whether an answer turns down this one message rather than says that nothing arrives there: the receiver works, and
/// others may well be welcome. It is tried again but brings no pause.
#[must_use]
pub fn turns_down(status: u16) -> bool {
    (400..500).contains(&status) && !matches!(status, 408 | 410 | 429)
}

/// The pause after so many failures in a row: none before [`PATIENCE`], then from half a minute up to ten. Then one attempt
/// is made and decides about the next pause.
#[must_use]
pub fn pause(failures: u32) -> Option<Duration> {
    let more = failures.checked_sub(PATIENCE)?;
    Some(Duration::from_secs(30 << more.min(5)).min(Duration::from_mins(10)))
}

/// How requests to an endpoint are signed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scheme {
    /// Standard Webhooks (standardwebhooks.com), for which receivers find libraries.
    Standard,
    /// A hex signature over the time and the body, as in [`kit_crypto::webhook`], with the names of [`HeaderNames`].
    Timestamped,
}

impl Scheme {
    /// Its name in the database and an API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Timestamped => "timestamped",
        }
    }
}

/// The headers of [`Scheme::Timestamped`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderNames {
    /// The time in Unix seconds.
    pub timestamp: &'static str,
    /// The signature with the current secret.
    pub signature: &'static str,
    /// The one with the secret before, for a while after a rotation.
    pub previous: &'static str,
    /// The id of the event, by which a receiver knows one that comes twice.
    pub id: &'static str,
}

impl Default for HeaderNames {
    fn default() -> Self {
        Self {
            timestamp: webhook::TIMESTAMP_HEADER,
            signature: webhook::SIGNATURE_HEADER,
            previous: "X-Signature-Previous",
            id: "Idempotency-Key",
        }
    }
}

/// The secrets of an endpoint in their text form, `whsec_` and base64.
#[derive(Clone)]
pub struct Secrets {
    /// The current one.
    pub current: Zeroizing<String>,
    /// The one before, while it still counts.
    pub previous: Option<Zeroizing<String>>,
}

impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secrets(..)")
    }
}

/// The headers that sign `body`, or `None` when a secret is not one. `now` is in Unix seconds.
#[must_use]
pub fn signed_headers(
    scheme: Scheme,
    names: &HeaderNames,
    secrets: &Secrets,
    id: Uuid,
    now: i64,
    body: &[u8],
) -> Option<Vec<(&'static str, String)>> {
    let (id, time) = (id.to_string(), now.to_string());
    let texts = std::iter::once(&secrets.current).chain(&secrets.previous);
    let keys: Vec<_> = texts
        .map(|text| standard::Secret::parse(text).ok())
        .collect::<Option<_>>()?;
    Some(match scheme {
        Scheme::Standard => {
            let keys: Vec<_> = keys.iter().collect();
            let signature = standard::sign(&keys, &id, now, body);
            vec![
                (standard::ID_HEADER, id),
                (standard::TIMESTAMP_HEADER, time),
                (standard::SIGNATURE_HEADER, signature),
            ]
        }
        Scheme::Timestamped => {
            // The key is the text of the secret as it was shown, for that is what a receiver has.
            let sign = |secret: &str| webhook::sign(secret.as_bytes(), now, body);
            let mut headers = vec![
                (names.id, id),
                (names.timestamp, time),
                (names.signature, sign(&secrets.current)),
            ];
            if let Some(previous) = &secrets.previous {
                headers.push((names.previous, sign(previous)));
            }
            headers
        }
    })
}

/// The body of a request about an event.
#[must_use]
pub fn body(id: Uuid, kind: &str, at: DateTime<Utc>, data: &Value) -> String {
    #[derive(Serialize)]
    struct Body<'a> {
        id: Uuid,
        r#type: &'a str,
        timestamp: String,
        data: &'a Value,
    }
    let body = Body {
        id,
        r#type: kind,
        timestamp: at.to_rfc3339_opts(SecondsFormat::Millis, true),
        data,
    };
    // Cannot fail: every key is a text.
    serde_json::to_string(&body).unwrap_or_default()
}

/// Whether an address has the form of one that can be told: `https`, a host with a dot, no user name, not too long.
/// Whether it is public is for the [transport](crate::Transport) to say.
#[must_use]
pub fn url_is_valid(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or_default();
    url.len() <= MAX_URL
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
        && !authority.contains('@')
        && authority.trim_matches('.').contains('.')
}

/// The start of an answer as the log keeps it.
#[must_use]
pub fn excerpt(answer: &[u8]) -> String {
    let start = &answer[..answer.len().min(MAX_RESPONSE)];
    let mut text = String::from_utf8_lossy(start).replace('\0', "\u{fffd}");
    // Bytes that are no text became longer.
    text.truncate(text.floor_char_boundary(MAX_RESPONSE));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(byte: u8) -> Zeroizing<String> {
        standard::Secret::from_bytes(&[byte; 32]).to_text()
    }

    fn headers(scheme: Scheme, secrets: &Secrets) -> Vec<(&'static str, String)> {
        let id = Uuid::from_u128(7);
        signed_headers(
            scheme,
            &HeaderNames::default(),
            secrets,
            id,
            1_700_000_000,
            b"{}",
        )
        .unwrap()
    }

    #[test]
    fn pauses_grow() {
        let seconds = [0, 2, 3, 4, 5, 7, 8, 9, u32::MAX].map(|n| pause(n).map(|p| p.as_secs()));
        let expected = [None, None, Some(30), Some(60), Some(120), Some(480)];
        assert_eq!(seconds[..6], expected);
        assert_eq!(seconds[6..], [Some(600); 3]);
    }

    #[test]
    fn answers_about_one_message() {
        for status in [400, 401, 404, 413, 422] {
            assert!(turns_down(status), "{status}");
        }
        for status in [200, 302, 408, 410, 429, 500, 503] {
            assert!(!turns_down(status), "{status}");
        }
    }

    #[test]
    fn both_secrets_sign_while_they_rotate() {
        let (new, old) = (secret(1), secret(2));
        let secrets = Secrets {
            current: new.clone(),
            previous: Some(old.clone()),
        };
        let id = Uuid::from_u128(7).to_string();

        let [(_, sent_id), (_, time), (_, signature)] =
            <[_; 3]>::try_from(headers(Scheme::Standard, &secrets)).unwrap();
        assert_eq!(sent_id, id);
        for text in [&new, &old] {
            let key = standard::Secret::parse(text).unwrap();
            let checked = standard::verify(
                &[&key],
                Some(&sent_id),
                Some(&time),
                Some(&signature),
                b"{}",
                1_700_000_000,
            );
            assert_eq!(checked, Ok(()));
        }

        let sent = headers(Scheme::Timestamped, &secrets);
        let names: Vec<_> = sent.iter().map(|(name, _)| *name).collect();
        let expected = [
            "Idempotency-Key",
            "X-Timestamp",
            "X-Signature",
            "X-Signature-Previous",
        ];
        assert_eq!(names, expected);
        for (at, text) in [(2, &new), (3, &old)] {
            let (time, signature) = (Some(&*sent[1].1), Some(&*sent[at].1));
            let checked = webhook::verify(text.as_bytes(), time, signature, b"{}", 1_700_000_000);
            assert_eq!(checked, Ok(()));
        }
    }

    /// The vector of the specification.
    #[test]
    fn the_signature_of_standard_webhooks() {
        let key = standard::Secret::parse("whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw").unwrap();
        let body = br#"{"test": 2432232314}"#;
        assert_eq!(
            standard::sign(&[&key], "msg_p5jXN8AQM9LWM0D4loKWxJek", 1_614_265_330, body),
            "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE="
        );
    }

    #[test]
    fn what_is_no_secret_signs_nothing() {
        let secrets = Secrets {
            current: Zeroizing::new("whsec_".to_owned()),
            previous: None,
        };
        let (names, id) = (HeaderNames::default(), Uuid::nil());
        for scheme in [Scheme::Standard, Scheme::Timestamped] {
            assert!(signed_headers(scheme, &names, &secrets, id, 1, b"").is_none());
        }
        assert_eq!(format!("{secrets:?}"), "Secrets(..)");
    }

    #[test]
    fn bodies() {
        let text = body(
            Uuid::nil(),
            "order.paid",
            DateTime::UNIX_EPOCH,
            &serde_json::json!({"number": 17}),
        );
        assert_eq!(
            text,
            r#"{"id":"00000000-0000-0000-0000-000000000000","type":"order.paid","timestamp":"1970-01-01T00:00:00.000Z","data":{"number":17}}"#
        );
    }

    #[test]
    fn addresses() {
        for good in [
            "https://example.com",
            "https://example.com:8443/hook?key=1@2",
            "https://a.b.example/#x",
        ] {
            assert!(url_is_valid(good), "{good}");
        }
        let long = format!("https://example.com/{}", "a".repeat(MAX_URL));
        for bad in [
            "http://example.com",
            "https://localhost/hook",
            "https://localhost./hook",
            "https://me@example.com",
            "https://me:pw@example.com/",
            "https://example.com/a b",
            "https://exam\tple.com",
            "HTTPS//example.com",
            "",
            &long,
        ] {
            assert!(!url_is_valid(bad), "{bad}");
        }
    }

    #[test]
    fn excerpts() {
        assert_eq!(excerpt(b"ok\0"), "ok\u{fffd}");
        assert!(excerpt(&[0xff; 5000]).len() <= MAX_RESPONSE);
        assert_eq!(
            excerpt("é".repeat(MAX_RESPONSE).as_bytes()).len(),
            MAX_RESPONSE
        );
    }

    #[test]
    fn the_last_retry_is_two_days_later() {
        let all: Duration = RETRIES.iter().sum();
        assert_eq!(all.as_secs(), 44 * 3600 + 42 * 60 + 30);
        assert!(RETRIES.is_sorted());
    }
}
