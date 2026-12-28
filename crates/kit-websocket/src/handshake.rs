//! The HTTP request that becomes a WebSocket.

use std::time::{Duration, SystemTime};

use kit_egress::{
    Egress, EgressError, StatusCode, Url,
    header::{
        CONNECTION, HeaderValue, RETRY_AFTER, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY,
        SEC_WEBSOCKET_VERSION, UPGRADE,
    },
    reqwest::Upgraded,
};
use tokio_tungstenite::tungstenite::handshake::{client::generate_key, derive_accept_key};

use crate::{client::Opening, core::LostReason};

/// Longest wait that a server can ask for, as `connect` says.
const LONGEST_WAIT: Duration = Duration::from_secs(3_600);

/// Why no connection was opened.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub reason: LostReason,
    /// The wait the server asked for.
    pub wait: Option<Duration>,
}

impl From<LostReason> for Refusal {
    fn from(reason: LostReason) -> Self {
        Self { reason, wait: None }
    }
}

/// `ws` and `wss` as the schemes HTTP has for them; `None` for any other URL.
fn http_url(url: &str) -> Option<Url> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = match scheme.to_ascii_lowercase().as_str() {
        "ws" => "http",
        "wss" => "https",
        _ => return None,
    };
    let mut url = Url::parse(&format!("{scheme}://{rest}")).ok()?;
    // A fragment is for the reader of the URL and not for the server.
    url.set_fragment(None);
    Some(url)
}

/// The host in `url`, to name the connection in logs.
pub(crate) fn host(url: &str) -> String {
    http_url(url)
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The wait in a `Retry-After`, which is a number of seconds or a date.
fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    let wait = match value.parse() {
        Ok(seconds) => Duration::from_secs(seconds),
        Err(_) => {
            let at = httpdate::parse_http_date(value).ok()?;
            at.duration_since(now).unwrap_or_default()
        }
    };
    Some(wait.min(LONGEST_WAIT))
}

pub(crate) async fn open(egress: &Egress, opening: &Opening) -> Result<Upgraded, Refusal> {
    let url = http_url(&opening.url).ok_or(LostReason::NotOpened)?;
    let key = generate_key();
    let mut request = egress
        .get(url.as_str())
        .map_err(|_| LostReason::NotOpened)?
        .http1_only();
    for (name, value) in &opening.headers {
        request = request.header(name.clone(), value.clone());
    }
    let key_value = HeaderValue::from_str(&key).map_err(|_| LostReason::NotOpened)?;
    let response = request
        .header(CONNECTION, HeaderValue::from_static("Upgrade"))
        .header(UPGRADE, HeaderValue::from_static("websocket"))
        .header(SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"))
        .header(SEC_WEBSOCKET_KEY, key_value)
        .send()
        .await
        .map_err(|error| match error {
            EgressError::Transport { .. } => LostReason::Unreachable,
            _ => LostReason::NotOpened,
        })?;
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        let wait = response.headers().get(RETRY_AFTER);
        return Err(Refusal {
            reason: LostReason::Refused {
                status: response.status().as_u16(),
            },
            wait: wait.and_then(|wait| retry_after(wait.to_str().ok()?, SystemTime::now())),
        });
    }
    let accepted = response.headers().get(SEC_WEBSOCKET_ACCEPT);
    // Anything else is an answer to somebody else's request, such as one out of a cache.
    if accepted.is_none_or(|a| a.as_bytes() != derive_accept_key(key.as_bytes()).as_bytes()) {
        return Err(LostReason::Protocol.into());
    }
    let upgraded = response.upgrade().await;
    upgraded.map_err(|_| LostReason::Broken.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_is_a_number_or_a_date() {
        let now = httpdate::parse_http_date("Tue, 29 Dec 2026 10:00:00 GMT").unwrap();
        let wait = |value| retry_after(value, now).map(|wait| wait.as_secs());
        assert_eq!(wait(" 90 "), Some(90));
        assert_eq!(wait("999999"), Some(3_600));
        assert_eq!(wait("Tue, 29 Dec 2026 10:02:00 GMT"), Some(120));
        assert_eq!(wait("Tue, 29 Dec 2026 09:00:00 GMT"), Some(0));
        assert_eq!(wait("soon"), None);
    }

    #[test]
    fn only_websocket_urls_are_opened() {
        let http = |url| http_url(url).map(|url| url.to_string());
        assert_eq!(
            http("wss://example.com/a?b=c#d").as_deref(),
            Some("https://example.com/a?b=c")
        );
        assert_eq!(
            http("WS://localhost:81").as_deref(),
            Some("http://localhost:81/")
        );
        for bad in ["https://example.com", "example.com", "wss://", ""] {
            assert_eq!(http(bad), None, "{bad}");
        }
        assert_eq!(host("wss://user:pass@example.com/secret"), "example.com");
    }
}
