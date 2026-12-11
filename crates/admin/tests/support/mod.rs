//! Requests in, answers out, through a router in process, and the gates and checks the tests
//! share.

#![allow(dead_code, reason = "each test file uses its own share of these")]

use std::convert::Infallible;

use admin::{Gate, HEADERS};
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{CONTENT_SECURITY_POLICY, HOST, ORIGIN};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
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

/// A request for `path` by `method`, sent from `https://app.test`.
pub fn from_the_app(method: Method, path: &str) -> Request {
    let mut sent = request(method, path);
    sent.headers_mut()
        .insert(ORIGIN, HeaderValue::from_static("https://app.test"));
    sent
}

/// reeve's probe of a release, by `method`: `/healthz` with a `Host` of localhost, and no login.
pub fn probe(method: Method) -> Request {
    let mut probe = request(method, "/healthz");
    probe
        .headers_mut()
        .insert(HOST, HeaderValue::from_static("localhost"));
    probe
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

/// The policy of a page with no script, as spotter's admin pages send it.
pub const NO_SCRIPT: &str =
    "default-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

/// Asserts that `answer` carries [`HEADERS`] and a CSP, and returns the CSP.
pub fn assert_gated(answer: &Response) -> String {
    for (name, value) in HEADERS {
        assert_eq!(answer.headers().get(&name), Some(&value), "{name}");
    }
    let policy = answer.headers().get(CONTENT_SECURITY_POLICY);
    policy.expect("a CSP").to_str().unwrap().to_owned()
}

/// What [`Open`] admitted, as the router behind it sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admitted;

/// A gate that admits every request, in any build, for the tests of what a front does around
/// its gate.
pub struct Open;

impl Gate for Open {
    type Pass = Admitted;
    type Refusal = Infallible;

    async fn admit(&self, _: &Method, _: &HeaderMap) -> Result<Admitted, Infallible> {
        Ok(Admitted)
    }

    fn status(refusal: &Infallible) -> StatusCode {
        match *refusal {}
    }
}
