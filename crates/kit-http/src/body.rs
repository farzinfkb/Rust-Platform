//! `JsonBody<T>`: like `axum::Json` but rejections use the error envelope (422 `validation_failed`).

use axum::{
    Json,
    body::Bytes,
    extract::{
        FromRequest, Request,
        rejection::{BytesRejection, JsonRejection},
    },
    http::{HeaderMap, StatusCode, header::CONTENT_TYPE},
};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::ApiError;

/// The JSON request body. A body over the router's limit (axum's default is 2 MB) is 413
/// `payload_too_large`; every other rejection is 422 `validation_failed` with one of these codes on
/// `body`: `body_content_type` (not sent as JSON), `body_malformed` (not JSON), `body_fields_invalid`
/// (a field is missing or of the wrong type; which one is not told), else `field_invalid`. A text with
/// a NUL character is `field_invalid` on its top-level field: JSON allows it and Postgres refuses it, which
/// would be a 500.
pub struct JsonBody<T>(pub T);

impl<S, T> FromRequest<S> for JsonBody<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        // Not `Json::from_request`: it keeps the bytes to itself, and the check for NUL reads them.
        let is_json = sent_as_json(req.headers());
        let bytes = Bytes::from_request(req, state).await?;
        if !is_json {
            return Err(ApiError::validation().field("body", "body_content_type"));
        }
        match Json::<T>::from_bytes(&bytes) {
            Ok(Json(v)) => match field_with_nul(&bytes) {
                Some(field) => Err(ApiError::validation().field(field, "field_invalid")),
                None => Ok(JsonBody(v)),
            },
            Err(e) => {
                let code = match &e {
                    JsonRejection::JsonSyntaxError(_) => "body_malformed",
                    JsonRejection::JsonDataError(_) => "body_fields_invalid",
                    _ => "field_invalid",
                };
                Err(ApiError::validation().field("body", code))
            }
        }
    }
}

/// Whether the content type is `application/json` or `application/...+json`: the rule of `axum::Json`.
fn sent_as_json(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<mime::Mime>().ok())
        .is_some_and(|m| {
            m.type_() == mime::APPLICATION
                && (m.subtype() == mime::JSON || m.suffix() == Some(mime::JSON))
        })
}

/// The top-level field of a JSON document that holds a NUL character, or `body`.
fn field_with_nul(json: &[u8]) -> Option<String> {
    // Only an escape can write one, so nearly every body is read once.
    if !json.windows(6).any(|w| w == br"\u0000") {
        return None;
    }
    // The type may skip an unknown field that does not parse here (a number out of range, say): then nobody
    // can tell where the NUL is.
    let Ok(value) = serde_json::from_slice(json) else {
        return Some("body".to_owned());
    };
    match value {
        Value::Object(fields) => fields.into_iter().find_map(|(name, v)| {
            if name.contains('\0') {
                Some("body".to_owned())
            } else {
                has_nul(&v).then_some(name)
            }
        }),
        other => has_nul(&other).then(|| "body".to_owned()),
    }
}

fn has_nul(v: &Value) -> bool {
    match v {
        Value::String(s) => s.contains('\0'),
        Value::Array(items) => items.iter().any(has_nul),
        Value::Object(o) => o.iter().any(|(k, v)| k.contains('\0') || has_nul(v)),
        _ => false,
    }
}

fn too_large() -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
        "The request body is too large",
    )
}

/// For handlers that read the raw body as `Result<Bytes, BytesRejection>`: `body?` answers like
/// [`JsonBody`], 413 `payload_too_large` or 422 on `body`.
impl From<BytesRejection> for ApiError {
    fn from(e: BytesRejection) -> Self {
        match e.status() {
            StatusCode::PAYLOAD_TOO_LARGE => too_large(),
            _ => ApiError::validation().field("body", "field_invalid"),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;

    use super::*;
    use crate::i18n::{self, Locale};
    use axum::{Router, extract::DefaultBodyLimit, middleware, routing::post};
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;

    async fn status(body: &str, content_type: &str) -> StatusCode {
        let app = Router::new()
            .route("/", post(|_: JsonBody<Vec<u8>>| async {}))
            .layer(DefaultBodyLimit::max(16));
        let req = Request::post("/")
            .header("content-type", content_type)
            .body(Body::from(body.to_owned()))
            .expect("request");
        app.oneshot(req).await.expect("response").status()
    }

    #[tokio::test]
    async fn rejections_map_to_413_and_422() {
        let json = "application/json";
        assert_eq!(status("[1,2]", json).await, StatusCode::OK);
        assert_eq!(
            status("[1,2,3,4,5,6,7,8,9]", json).await,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        for (body, ct) in [("[1,", json), ("{}", json), ("[1]", "text/plain")] {
            assert_eq!(status(body, ct).await, StatusCode::UNPROCESSABLE_ENTITY);
        }
    }

    #[test]
    fn a_nul_is_found_and_its_field_named() {
        let field = |json: &str| super::field_with_nul(json.as_bytes());
        assert_eq!(
            field(r#"{"a": "x", "b": "\\u0000"}"#),
            None,
            "an escaped backslash"
        );
        assert_eq!(field(r#"{"a": "x", "b": "y\u0000"}"#).as_deref(), Some("b"));
        assert_eq!(field(r#"{"b": [{"c": "\u0000"}]}"#).as_deref(), Some("b"));
        assert_eq!(field(r#"{"b": {"\u0000": 1}}"#).as_deref(), Some("b"));
        assert_eq!(field(r#"{"\u0000": 1}"#).as_deref(), Some("body"));
        assert_eq!(field(r#"["\u0000"]"#).as_deref(), Some("body"));
        // A type that ignores `x` takes this; the number is out of range for a generic value.
        let odd = r#"{"b": "\u0000", "x": 1e999}"#;
        assert_eq!(field(odd).as_deref(), Some("body"));
    }

    #[tokio::test]
    async fn a_nul_in_a_text_is_422() {
        let app = Router::new().route("/", post(|_: JsonBody<Value>| async {}));
        for (body, want) in [
            (r#"{"name": "a"}"#, StatusCode::OK),
            (r#"{"name": "a\u0000"}"#, StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            let req = Request::post("/")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .expect("request");
            let resp = app.clone().oneshot(req).await.expect("response");
            assert_eq!(resp.status(), want, "{body}");
        }
    }

    #[tokio::test]
    async fn the_field_text_is_in_the_callers_language() {
        let app = Router::new()
            .route("/", post(|_: JsonBody<Vec<u8>>| async {}))
            .layer(middleware::from_fn(i18n::localize));
        for (body, ct, code) in [
            ("[1]", "text/plain", "body_content_type"),
            ("[1,", "application/json", "body_malformed"),
            ("{}", "application/json", "body_fields_invalid"),
        ] {
            for locale in [Locale::Fa, Locale::Ar, Locale::En] {
                let req = Request::post("/")
                    .header("content-type", ct)
                    .header("accept-language", locale.code())
                    .body(Body::from(body))
                    .expect("request");
                let resp = app.clone().oneshot(req).await.expect("response");
                let bytes = resp.into_body().collect().await.expect("body").to_bytes();
                let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
                let want = i18n::lookup(code, locale).expect("registered");
                assert_eq!(v["error"]["fields"]["body"][0], want, "{code}");
            }
        }
    }
}
