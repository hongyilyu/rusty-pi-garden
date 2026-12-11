//! Requests in, answers out, through a router in process.

#![allow(dead_code, reason = "each test file uses its own share of these")]

use admin::HEADERS;
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::CONTENT_SECURITY_POLICY;
use axum::http::{HeaderValue, Method};
use axum::response::Response;
use http_body_util::BodyExt;
use tower::ServiceExt;

/// A request for `path` by `method`, with no header and an empty body.
pub fn request(method: Method, path: &str) -> Request {
    Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap()
}

/// `router`'s answer to `request`.
pub async fn exchange(router: &Router, request: Request) -> Response {
    router.clone().oneshot(request).await.unwrap()
}

/// `answer`'s body, as text.
pub async fn body_of(answer: Response) -> String {
    let bytes = answer.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// Asserts that `answer` carries [`HEADERS`] and `policy` as its CSP.
pub fn assert_gated(answer: &Response, policy: &HeaderValue) {
    for (name, value) in HEADERS {
        assert_eq!(answer.headers().get(&name), Some(&value), "{name}");
    }
    assert_eq!(answer.headers().get(CONTENT_SECURITY_POLICY), Some(policy));
}
