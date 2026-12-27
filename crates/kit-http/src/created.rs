use axum::{
    Json,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Serialize;

/// 201 with `body` as JSON and the new resource's path in `Location`. A `location` that is no valid
/// header value is left out.
pub fn created<T: Serialize>(location: &str, body: T) -> Response {
    let mut resp = (StatusCode::CREATED, Json(body)).into_response();
    if let Ok(v) = HeaderValue::from_str(location) {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_answers_201_and_names_the_resource() {
        let resp = created("/items/1", 1);
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(resp.headers()[header::LOCATION], "/items/1");
        let odd = created("/items/\n", 1);
        assert_eq!(odd.status(), StatusCode::CREATED);
        assert!(!odd.headers().contains_key(header::LOCATION));
    }
}
