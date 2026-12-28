//! One request and its answer as JSON.

use std::time::Duration;

use kit_egress::{
    BodyError, Egress, ErrorKind, Method, ResponseExt,
    header::{CONTENT_TYPE, HeaderName, HeaderValue},
};
use ports::llm_chat::ChatError;
use serde_json::Value;

pub(super) struct Call<'a> {
    pub(super) url: &'a str,
    pub(super) headers: Vec<(HeaderName, HeaderValue)>,
    /// With a body it is a POST, without one a GET.
    pub(super) body: Option<Vec<u8>>,
    /// For the whole of it, the answer included.
    pub(super) timeout: Duration,
    /// Largest answer.
    pub(super) max: usize,
}

/// Why there is no answer. Has no text of the provider and no address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Failure {
    Timeout,
    Transport,
    Status(u16),
    Unreadable,
}

impl Failure {
    /// Whether another model may do better: nothing says that the request is at fault.
    pub(super) fn is_passing(self) -> bool {
        match self {
            Failure::Timeout | Failure::Transport => true,
            Failure::Status(status) => status == 429 || status >= 500,
            Failure::Unreadable => false,
        }
    }
}

impl From<Failure> for ChatError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Timeout => ChatError::Timeout,
            Failure::Transport => ChatError::Transport,
            Failure::Status(status) => ChatError::Provider(status),
            Failure::Unreadable => ChatError::BadResponse,
        }
    }
}

/// Sends a request once and reads a good answer. Redirects are not followed: they are a [`Failure::Status`].
pub(super) async fn json(egress: &Egress, call: Call<'_>) -> Result<Value, Failure> {
    let method = if call.body.is_some() {
        Method::POST
    } else {
        Method::GET
    };
    let mut request = egress
        .request(method, call.url)
        .map_err(|_| Failure::Transport)?
        .timeout(call.timeout);
    for (name, value) in call.headers {
        request = request.header(name, value);
    }
    if let Some(body) = call.body {
        let json = HeaderValue::from_static("application/json");
        request = request.header(CONTENT_TYPE, json).body(body);
    }
    let response = request.send().await.map_err(|e| match e.kind() {
        ErrorKind::Timeout => Failure::Timeout,
        _ => Failure::Transport,
    })?;
    if !response.status().is_success() {
        return Err(Failure::Status(response.status().as_u16()));
    }
    let bytes = response.bytes_capped(call.max).await.map_err(|e| match e {
        BodyError::Read(e) if e.is_timeout() => Failure::Timeout,
        BodyError::Read(_) => Failure::Transport,
        BodyError::TooLarge { .. } => Failure::Unreadable,
    })?;
    serde_json::from_slice(&bytes).map_err(|_| Failure::Unreadable)
}
