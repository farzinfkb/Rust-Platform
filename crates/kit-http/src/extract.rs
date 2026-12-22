//! `Query<T>` and `Path<T>`: like the axum extractors, but rejections use the error envelope.

use axum::{
    extract::{FromRequestParts, rejection::PathRejection},
    http::request::Parts,
};
use serde::de::DeserializeOwned;

use crate::ApiError;

/// The query string. One that does not fit `T` is 422 `validation_failed` with `field_invalid` on
/// `query`; the parameter at fault is not named.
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

impl<S, T> FromRequestParts<S> for Query<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        axum::extract::Query::<T>::from_request_parts(parts, state)
            .await
            .map(|axum::extract::Query(v)| Self(v))
            .map_err(|_| ApiError::validation().field("query", "field_invalid"))
    }
}

/// The path parameters. A value that does not fit `T` (an id that is not a UUID) names nothing that
/// exists: 404 `not_found`. A `T` that does not match the route's parameters is a programming error
/// and answers 500 `internal_error`.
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
        axum::extract::Path::<T>::from_request_parts(parts, state)
            .await
            .map(|axum::extract::Path(v)| Self(v))
            .map_err(|e| match e {
                PathRejection::FailedToDeserializePathParams(e) if e.status().is_client_error() => {
                    ApiError::not_found()
                }
                _ => ApiError::internal(),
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

    #[derive(serde::Deserialize)]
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
    }

    #[tokio::test]
    async fn a_bad_path_value_is_404_and_a_wrong_type_is_500() {
        assert_eq!(call("/items/7").await, (StatusCode::OK, 7.into()));
        for bad in ["/items/x", "/items/%FF"] {
            let (status, v) = call(bad).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{bad}");
            assert_eq!(v["error"]["code"], "not_found", "{bad}");
        }
        let (status, v) = call("/broken/7").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(v["error"]["code"], "internal_error");
    }
}
