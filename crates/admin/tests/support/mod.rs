//! Requests in, answers out, through a router in process, and the gates and checks the tests
//! share.

#![allow(dead_code, reason = "each test file uses its own share of these")]

use std::convert::Infallible;

use admin::Gate;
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

/// The app's origin in these tests, which a gate's writes must come from.
pub const APP: &str = "https://app.test";

/// [`APP`] as an origin.
pub fn app() -> url::Origin {
    url::Url::parse(APP).unwrap().origin()
}

/// A request for `path` by `method`, sent from [`APP`].
pub fn from_the_app(method: Method, path: &str) -> Request {
    let mut sent = request(method, path);
    sent.headers_mut()
        .insert(ORIGIN, HeaderValue::from_static(APP));
    sent
}

/// reeve's probe of a release, by `method`: `/healthz` with a `Host` of localhost, and no login.
pub fn probe(method: Method) -> Request {
    from_localhost(method, "/healthz")
}

/// A request for `path` by `method`, with a `Host` of localhost, as reeve sends it.
pub fn from_localhost(method: Method, path: &str) -> Request {
    let mut sent = request(method, path);
    sent.headers_mut()
        .insert(HOST, HeaderValue::from_static("localhost"));
    sent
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

/// The five headers every gated answer carries beside its CSP, as the apps send them.
pub const GATED: [(&str, &str); 5] = [
    ("cache-control", "no-store"),
    ("x-content-type-options", "nosniff"),
    ("referrer-policy", "same-origin"),
    ("cross-origin-resource-policy", "same-origin"),
    ("x-frame-options", "DENY"),
];

/// Asserts that `answer` carries each of [`GATED`], once, and a CSP, and returns the CSP.
pub fn assert_gated(answer: &Response) -> String {
    for (name, value) in GATED {
        let sent: Vec<_> = answer.headers().get_all(name).iter().collect();
        assert_eq!(sent, [value], "{name}");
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

/// A fake Access team's logins, verified by a real admin gate. Only a debug build of `access`
/// fetches the fake team's keys, over plain http.
#[cfg(debug_assertions)]
pub mod team {
    use access::{AdminGate, Auth, cloudflare};
    use axum::extract::Request;
    use axum::http::header::ORIGIN;
    use axum::http::{HeaderMap, HeaderValue};

    /// The header Access sends its login in.
    const ASSERTION: &str = "cf-access-jwt-assertion";

    /// The admin application's audience tag in these tests.
    pub const ADMIN_AUD: &str = "admin-application";

    /// An admin gate for `team`'s logins to the admin application, with writes from `origin`.
    pub fn admin_gate(team: &access_fake::Team, origin: url::Origin) -> AdminGate {
        let url = cloudflare::dev_team(&team.issuer()).unwrap();
        let verifier = cloudflare::Team::new(&url, |_| {}).unwrap();
        AdminGate::new(Auth::Cloudflare(verifier.login(ADMIN_AUD)), origin)
    }

    /// `request` with `token` as its one `Cf-Access-Jwt-Assertion`.
    pub fn with_login(mut request: Request, token: &str) -> Request {
        let token = HeaderValue::from_str(token).unwrap();
        request.headers_mut().insert(ASSERTION, token);
        request
    }

    /// The headers of a request sent from `origin`, with `token`, if any, as its one login.
    pub fn headers(token: Option<&str>, origin: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(ORIGIN, HeaderValue::from_static(origin));
        if let Some(token) = token {
            headers.insert(ASSERTION, HeaderValue::from_str(token).unwrap());
        }
        headers
    }

    /// `team`'s login to `aud`, as the owner.
    pub fn login(team: &access_fake::Team, aud: &str) -> String {
        team.token(&team.login_claims(aud, "owner@example.com"))
    }
}
