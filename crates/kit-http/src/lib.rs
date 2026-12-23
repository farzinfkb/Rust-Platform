//! HTTP contract primitives shared by every module.
//!
//! The contract with clients is `docs/contracts/http-api.md` in the repository. Its error envelope:
//! `{"error":{"code","message","fields","details"}}`, the last two only when set.

mod body;
mod client;
pub mod csv;
pub mod etag;
mod extract;
pub mod i18n;

pub use body::JsonBody;
pub use client::client_ip;
pub use extract::{Path, Query};

use std::{collections::BTreeMap, fmt};

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;

/// The error code of an [`ApiError`] response, kept in the response extensions so layers
/// (error reporting) can tell an expected refusal from a fault.
#[derive(Debug, Clone, Copy)]
pub struct ErrorCode(pub &'static str);

impl ErrorCode {
    /// Whether the code only says that something optional is switched off, not set up or not offered
    /// (`*_not_configured`, `*_unavailable`): expected, not a fault to report. It judges by the name;
    /// `kyc_unavailable`, `mail_unavailable`, `audience_unavailable` and `deletion_unavailable` say that
    /// something failed and do not count.
    pub fn is_feature_off(self) -> bool {
        ![
            "kyc_unavailable",
            "mail_unavailable",
            "audience_unavailable",
            "deletion_unavailable",
        ]
        .contains(&self.0)
            && (self.0.ends_with("_not_configured") || self.0.ends_with("_unavailable"))
    }
}

/// A stable, machine-readable error with an HTTP status. The message is resolved from the
/// i18n catalog by `code` in the request locale; `message` is only the fallback.
/// Field errors hold message codes too (resolved the same way, raw text as fallback).
#[derive(Debug, Clone)]
pub struct ApiError {
    /// HTTP status of the response.
    pub status: StatusCode,
    /// Stable identifier sent as `error.code`; clients branch on it, and it is the key into the
    /// message catalog.
    pub code: &'static str,
    /// Text sent only when the catalog has no message for `code`.
    pub message: String,
    /// Errors per input field, sent as `error.fields`; omitted from the body when empty.
    pub fields: BTreeMap<String, Vec<String>>,
    /// Seconds for `Retry-After` (429).
    pub retry_after: Option<u64>,
    /// Optional machine-readable extra data (e.g. ids that caused the error); sent as
    /// `error.details` only when set. Never put PII or secrets in it.
    pub details: Option<serde_json::Value>,
}

impl ApiError {
    /// An error with no field errors, `Retry-After` or details. A message registered for `code`
    /// takes precedence over `message`.
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            fields: BTreeMap::new(),
            retry_after: None,
            details: None,
        }
    }

    /// Attaches `error.details` (additive; absent from the body unless set).
    #[must_use]
    pub fn details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }

    /// Adds a field-level error (422 validation errors).
    #[must_use]
    pub fn field(mut self, name: impl Into<String>, message: impl Into<String>) -> Self {
        self.fields
            .entry(name.into())
            .or_default()
            .push(message.into());
        self
    }

    /// Sends a `Retry-After` header with this many seconds.
    #[must_use]
    pub fn retry_after(mut self, seconds: u64) -> Self {
        self.retry_after = Some(seconds);
        self
    }

    /// 422 `validation_failed`; name the offending inputs with [`field`](Self::field).
    pub fn validation() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
            "The submitted data is invalid.",
        )
    }

    /// 500 `internal_error`. It carries nothing about the cause, so log that before returning it.
    pub fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Internal error",
        )
    }

    /// Logs `error` under the message `what` and returns [`internal`](Self::internal): for faults the
    /// client can do nothing about. Pass a fixed `what` that names the module, for example
    /// `"orders database error"`, and an `error` whose text holds no personal data. (The text of an sqlx
    /// error leaves out the detail line of Postgres, which repeats values of the row.)
    ///
    /// ```
    /// use kit_http::ApiError;
    ///
    /// fn db_err(e: std::io::Error) -> ApiError {
    ///     ApiError::logged("orders database error", e)
    /// }
    /// # assert_eq!(db_err(std::io::Error::other("x")).code, "internal_error");
    /// ```
    pub fn logged(what: &'static str, error: impl fmt::Display) -> Self {
        tracing::error!(error = %error, "{what}");
        Self::internal()
    }

    /// 404 `not_found`.
    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", "Not found")
    }

    /// 405 `method_not_allowed`: the path exists, but not with this method.
    pub fn method_not_allowed() -> Self {
        Self::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "Method not allowed",
        )
    }

    /// 403 `account_deleted`: the user was erased; nothing new may start for it.
    pub fn account_deleted() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "account_deleted",
            "This account has been deleted.",
        )
    }
}

#[derive(Serialize)]
struct Envelope<'a> {
    error: Body<'a>,
}

#[derive(Serialize)]
struct Body<'a> {
    code: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    fields: &'a BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<&'a serde_json::Value>,
}

/// Status, code and fallback text, for logs.
impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}: {}",
            self.status.as_u16(),
            self.code,
            self.message
        )
    }
}

impl std::error::Error for ApiError {}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let locale = i18n::current();
        let message = i18n::lookup(self.code, locale).map_or(self.message.clone(), str::to_owned);
        let fields: BTreeMap<String, Vec<String>> = self
            .fields
            .iter()
            .map(|(k, v)| {
                let v = v
                    .iter()
                    .map(|m| i18n::lookup(m, locale).map_or(m.clone(), str::to_owned))
                    .collect();
                (k.clone(), v)
            })
            .collect();
        let body = Envelope {
            error: Body {
                code: self.code,
                message: &message,
                fields: &fields,
                details: self.details.as_ref(),
            },
        };
        let mut resp = (self.status, Json(body)).into_response();
        resp.extensions_mut().insert(ErrorCode(self.code));
        if let Some(s) = self.retry_after
            && let Ok(v) = axum::http::HeaderValue::from_str(&s.to_string())
        {
            resp.headers_mut()
                .insert(axum::http::header::RETRY_AFTER, v);
        }
        resp
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body as HttpBody, http::Request, middleware, routing::get};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[tokio::test]
    async fn localized_by_accept_language() {
        let app: Router = Router::new()
            .route("/", get(|| async { ApiError::not_found().retry_after(3) }))
            .layer(middleware::from_fn(i18n::localize));
        for (lang, want) in [
            ("en-US,en;q=0.9", "Not found."),
            ("ar", "غير موجود."),
            ("de", "پیدا نشد."),
        ] {
            let req = Request::get("/")
                .header("accept-language", lang)
                .body(HttpBody::empty())
                .expect("req");
            let resp = app.clone().oneshot(req).await.expect("resp");
            assert_eq!(resp.headers()["retry-after"], "3");
            assert_eq!(resp.headers()["vary"], "accept-language");
            let b = resp.into_body().collect().await.expect("body").to_bytes();
            let v: serde_json::Value = serde_json::from_slice(&b).expect("json");
            assert_eq!(v["error"]["message"], want, "{lang}");
        }
    }

    #[test]
    fn a_failed_lookup_is_not_a_feature_that_is_off() {
        for off in ["llm_not_configured", "google_unavailable"] {
            assert!(super::ErrorCode(off).is_feature_off(), "{off}");
        }
        for fault in [
            "kyc_unavailable",
            "mail_unavailable",
            "audience_unavailable",
            "deletion_unavailable",
            "internal",
            "unavailable",
        ] {
            assert!(!super::ErrorCode(fault).is_feature_off(), "{fault}");
        }
    }

    #[test]
    fn negotiate_q_values() {
        assert_eq!(
            i18n::Locale::negotiate("en;q=0.5, ar;q=0.8"),
            i18n::Locale::Ar
        );
        assert_eq!(i18n::Locale::negotiate("fa-IR"), i18n::Locale::Fa);
    }

    #[test]
    fn envelope_shape() {
        let e = ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "otp_invalid",
            "Wrong code",
        )
        .field("code", "Wrong code");
        let body = Envelope {
            error: Body {
                code: e.code,
                message: &e.message,
                fields: &e.fields,
                details: e.details.as_ref(),
            },
        };
        let v = serde_json::to_value(body).expect("serialize");
        assert_eq!(v["error"]["code"], "otp_invalid");
        assert_eq!(v["error"]["fields"]["code"][0], "Wrong code");
        assert!(v["error"].get("details").is_none());
        let e = e.details(serde_json::json!({"ids": [1]}));
        let body = Envelope {
            error: Body {
                code: e.code,
                message: &e.message,
                fields: &e.fields,
                details: e.details.as_ref(),
            },
        };
        let v = serde_json::to_value(body).expect("serialize");
        assert_eq!(v["error"]["details"]["ids"][0], 1);
    }
}
