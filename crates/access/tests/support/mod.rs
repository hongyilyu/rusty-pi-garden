//! What the garden's tests share beside `access_fake`, the fake Access team they verify against:
//! the app's origin, the family's and the admin's applications, a service token's client ID,
//! [`changed`] for a claim a test breaks, and the two helpers that would make the fake depend on
//! `access` and http. Only a debug build of the access crate fetches keys over plain http, so
//! only a debug build verifies a token against the fake.

#![allow(
    dead_code,
    reason = "each test binary, in each build, uses part of the support"
)]

use access::cloudflare;
use http::{HeaderMap, HeaderValue};
use serde_json::Value;
use url::{Origin, Url};

/// The family's Access application, which a `PersonGate` admits logins to.
pub const FAMILY: &str = "test-family-application-aud";

/// The origin the app is served at, which a write must come from.
pub const APP: &str = "https://app.test";

/// The admin application, whose logins an `AdminGate` admits.
pub const ADMIN: &str = "test-admin-application-aud";

/// A client ID in Cloudflare's shape, for a service token.
pub const CLIENT: &str = "e367826f93b8d71185e03fe518aff3b4.access";

/// The origin a write must come from, as a gate takes it.
pub fn app() -> Origin {
    Url::parse(APP).unwrap().origin()
}

/// The access crate's view of `team`, with a cache of its own.
pub fn verifier(team: &access_fake::Team) -> cloudflare::Team {
    cloudflare::Team::new(&Url::parse(&team.issuer()).unwrap(), |_| {}).unwrap()
}

/// The headers of a request that sends `token` as Access forwards it, and `origin` as its
/// `Origin` when there is one.
pub fn request(token: &str, origin: Option<&str>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        "cf-access-jwt-assertion",
        HeaderValue::from_str(token).unwrap(),
    );
    if let Some(origin) = origin {
        headers.insert(http::header::ORIGIN, HeaderValue::from_str(origin).unwrap());
    }
    headers
}

/// `claims` with `member` set to `value`, or with no `member` for `None`.
pub fn changed(mut claims: Value, member: &str, value: Option<Value>) -> Value {
    match value {
        Some(value) => claims[member] = value,
        None => drop(claims.as_object_mut().unwrap().remove(member)),
    }
    claims
}
