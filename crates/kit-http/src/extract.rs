//! `Query<T>` and `Path<T>`: like the axum extractors, but rejections use the error envelope.

use axum::{
    extract::{FromRequestParts, path::ErrorKind, rejection::PathRejection},
    http::{Uri, request::Parts},
};
use serde::de::DeserializeOwned;

use crate::ApiError;

/// The query string. One that does not fit `T` is 422 `validation_failed` with `field_invalid` on
/// `query`; the parameter at fault is not named. Only a NUL character (`%00`), which Postgres refuses, is
/// `field_invalid` on its own parameter.
///
/// ```
/// use kit_http::Query;
///
/// #[derive(serde::Deserialize)]
/// struct Filter {
///     page: Option<u32>,
/// }
///
/// async fn list(Query(filter): Query<Filter>) -> String {
///     format!("page {}", filter.page.unwrap_or(1))
/// }
/// # let _: axum::Router = axum::Router::new().route("/", axum::routing::get(list));
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct Query<T>(pub T);

impl<T: DeserializeOwned> Query<T> {
    /// What the extractor does, with the field code `invalid` in place of `field_invalid`: for a module
    /// that has a message of its own for it.
    ///
    /// # Errors
    ///
    /// 422 `validation_failed` as described for [`Query`].
    pub fn from_uri(uri: &Uri, invalid: &'static str) -> Result<Self, ApiError> {
        // No stored text holds a NUL and Postgres refuses it as a parameter, which would be a 500.
        if uri.query().is_some_and(|q| q.contains("%00")) {
            let pairs = axum::extract::Query::<Vec<(String, String)>>::try_from_uri(uri);
            let name = pairs.ok().and_then(|p| {
                let mut bad = p.0.into_iter().filter(|(_, v)| v.contains('\0'));
                bad.next().map(|(name, _)| name)
            });
            let name = name.unwrap_or_else(|| "query".to_owned());
            return Err(ApiError::validation().field(name, invalid));
        }
        axum::extract::Query::<T>::try_from_uri(uri)
            .map(|axum::extract::Query(v)| Self(v))
            .map_err(|_| ApiError::validation().field("query", invalid))
    }
}

impl<S, T> FromRequestParts<S> for Query<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Self::from_uri(&parts.uri, "field_invalid")
    }
}

/// The path parameters. A value that does not fit `T` (an id that is not a UUID) names nothing that
/// exists: 404 `not_found`; so does one with a NUL (`%00`), which Postgres refuses in text. A `T` with another number of
/// parameters than the route, or of a type no parameter can have, is a programming error and answers 500
/// `internal_error`. A struct whose field names differ from the route's cannot be told from a bad value:
/// it answers 404 too, with the reason in the log at debug level.
///
/// ```
/// use kit_http::Path;
///
/// async fn page(Path(number): Path<u32>) -> String {
///     format!("page {number}")
/// }
/// # let _: axum::Router = axum::Router::new().route("/{number}", axum::routing::get(page));
/// ```
#[derive(Debug, Clone, Copy)]
pub struct Path<T>(pub T);

impl<S, T> FromRequestParts<S> for Path<T>
where
    T: DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        if parts.uri.path().contains("%00") {
            return Err(ApiError::not_found());
        }
        axum::extract::Path::<T>::from_request_parts(parts, state)
            .await
            .map(|axum::extract::Path(v)| Self(v))
            .map_err(|e| match e {
                PathRejection::FailedToDeserializePathParams(e) if e.status().is_client_error() => {
                    // The names of a struct only: any other text can repeat the value.
                    let reason = match e.kind() {
                        ErrorKind::Message(m) if m.starts_with("missing field") => m.as_str(),
                        _ => "the value does not fit the type",
                    };
                    tracing::debug!(reason, "path parameters refused");
                    ApiError::not_found()
                }
                e => {
                    // Names the types and the number of parameters, never a value of the request.
                    tracing::error!(error = %e, "the route's path does not fit its handler");
                    ApiError::internal()
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{Locale, lookup};
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        routing::get,
    };
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;

    #[derive(Debug, serde::Deserialize)]
    struct Filter {
        page: Option<u32>,
    }

    async fn call(path: &str) -> (StatusCode, serde_json::Value) {
        let app = Router::new()
            .route(
                "/list",
                get(|Query(f): Query<Filter>| async move {
                    axum::Json(serde_json::json!(f.page.unwrap_or(1)))
                }),
            )
            .route(
                "/items/{id}",
                get(|Path(id): Path<u32>| async move { axum::Json(serde_json::json!(id)) }),
            )
            .route(
                "/pages/{slug}",
                get(|Path(slug): Path<String>| async move { axum::Json(serde_json::json!(slug)) }),
            )
            .route("/broken/{id}", get(|_: Path<(u32, u32)>| async {}));
        let req = Request::get(path).body(Body::empty()).expect("request");
        let resp = app.oneshot(req).await.expect("response");
        let status = resp.status();
        let body = resp.into_body().collect().await.expect("body").to_bytes();
        (
            status,
            serde_json::from_slice(&body).expect("always JSON, never plain text"),
        )
    }

    #[tokio::test]
    async fn a_bad_query_is_422_on_query() {
        assert_eq!(call("/list?page=3").await, (StatusCode::OK, 3.into()));
        let (status, v) = call("/list?page=x").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(v["error"]["code"], "validation_failed");
        let text = lookup("field_invalid", Locale::Fa).expect("registered by the kit");
        assert_eq!(v["error"]["fields"]["query"][0], text);
        let (status, v) = call("/list?other=a%00b").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(v["error"]["fields"]["other"][0], text);
    }

    #[test]
    fn a_module_may_name_its_own_field_code() {
        let parse =
            |q: &'static str| Query::<Filter>::from_uri(&Uri::from_static(q), "shop_invalid");
        assert_eq!(parse("/list?page=3").expect("valid").0.page, Some(3));
        for (uri, field) in [("/list?page=x", "query"), ("/list?other=%00", "other")] {
            let e = parse(uri).expect_err("refused");
            assert_eq!(e.fields[field], ["shop_invalid"], "{uri}");
        }
    }

    #[tokio::test]
    async fn a_bad_path_value_is_404_and_a_wrong_type_is_500() {
        assert_eq!(call("/items/7").await, (StatusCode::OK, 7.into()));
        assert_eq!(call("/pages/a%20b").await, (StatusCode::OK, "a b".into()));
        for bad in ["/items/x", "/items/%FF", "/pages/a%00b"] {
            let (status, v) = call(bad).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{bad}");
            assert_eq!(v["error"]["code"], "not_found", "{bad}");
        }
        let (status, v) = call("/broken/7").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(v["error"]["code"], "internal_error");
    }
}
