//! What a team serves and where, read over plain HTTP/1.1 as a keys fetch reads it, and the
//! claims it builds. The `access` crate's tests verify its tokens.

use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::Mutex;

use access_fake::{OTHER_KEY, TEAM_KEY, Team, b64};
use aws_lc_rs::digest::{SHA256, digest};
use serde_json::Value;

/// The status and the body of a GET of `path` from the team at `issuer`.
fn get(issuer: &str, path: &str) -> (u16, String) {
    let address = issuer.strip_prefix("http://").expect("an http issuer");
    let mut stream = TcpStream::connect(address).expect("the team accepts a connection");
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .expect("the request is sent");
    let mut answer = String::new();
    stream
        .read_to_string(&mut answer)
        .expect("the answer is read");
    let (head, body) = answer.split_once("\r\n\r\n").expect("a head and a body");
    let status = head.split(' ').nth(1).expect("a status line");
    (status.parse().expect("a status code"), body.to_owned())
}

/// The keys `issuer` serves, as a JSON value.
fn keys(issuer: &str) -> Value {
    let (status, body) = get(issuer, "/cdn-cgi/access/certs");
    assert_eq!(status, 200, "{body}");
    serde_json::from_str(&body).expect("a JSON body")
}

/// The RFC 7638 thumbprint of an RSA JWK, worked out here from its `n` and `e`.
fn thumbprint(jwk: &Value) -> String {
    let members = format!(r#"{{"e":{},"kty":"RSA","n":{}}}"#, jwk["e"], jwk["n"]);
    b64(digest(&SHA256, members.as_bytes()))
}

/// The counts each fetch called the hook with, for the one test that binds with a hook.
static FETCHED: Mutex<Vec<usize>> = Mutex::new(Vec::new());

#[tokio::test]
async fn a_team_serves_its_keys_in_cloudflares_shape_and_counts_every_request_for_them() {
    let team = Team::bind(0, |count| FETCHED.lock().unwrap().push(count))
        .await
        .unwrap();
    let issuer = team.issuer();
    assert!(issuer.starts_with("http://127.0.0.1:"), "{issuer}");
    assert_eq!(team.fetches(), 0);

    let served = keys(&issuer);
    let jwk = &served["keys"][0];
    assert_eq!(served["keys"].as_array().map(Vec::len), Some(1), "{served}");
    assert_eq!(jwk["kid"], TEAM_KEY.kid());
    assert_eq!(thumbprint(jwk), TEAM_KEY.kid());
    for (member, value) in [("kty", "RSA"), ("alg", "RS256"), ("use", "sig")] {
        assert_eq!(jwk[member], value, "{member}");
    }
    assert_eq!(served["public_cert"]["kid"], TEAM_KEY.kid());
    assert_eq!(served["public_certs"][0]["kid"], TEAM_KEY.kid());
    assert_eq!(team.fetches(), 1);

    // A failed answer is a fetch too, and changing the answer keeps the count.
    team.fail().await;
    assert_eq!(get(&issuer, "/cdn-cgi/access/certs").0, 500);
    assert_eq!(team.fetches(), 2);
    team.publish(&[&TEAM_KEY, &OTHER_KEY]).await;
    let kids: Vec<Value> = keys(&issuer)["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|jwk| jwk["kid"].clone())
        .collect();
    assert_eq!(kids, [TEAM_KEY.kid(), OTHER_KEY.kid()]);
    assert_eq!(team.fetches(), 3);

    // Another path is not the keys endpoint, and is no fetch.
    assert_eq!(get(&issuer, "/").0, 404);
    assert_eq!(team.fetches(), 3);
    assert_eq!(*FETCHED.lock().unwrap(), [1, 2, 3]);
}

#[tokio::test]
async fn a_team_binds_the_port_it_is_given_on_127_0_0_1_alone_and_fails_on_one_taken() {
    let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = taken.local_addr().unwrap().port();
    let refused = Team::bind(port, |_| {}).await.err().map(|e| e.kind());
    assert_eq!(refused, Some(ErrorKind::AddrInUse));

    drop(taken);
    let team = Team::bind(port, |_| {}).await.unwrap();
    assert_eq!(team.issuer(), format!("http://127.0.0.1:{port}"));
    // Linux routes all of 127.0.0.0/8 to loopback, so a team bound wider would answer here.
    assert!(TcpStream::connect(("127.0.0.2", port)).is_err());
    assert_eq!(get(&team.issuer(), "/cdn-cgi/access/certs").0, 200);
}

/// Before it binds, so the answer is the same with or without the right to bind port 80.
#[tokio::test]
async fn a_team_refuses_port_80_whose_issuer_a_verifier_would_not_expect() {
    let refused = Team::bind(80, |_| {}).await.err().map(|e| e.kind());
    assert_eq!(refused, Some(ErrorKind::InvalidInput));
}

/// The members of `claims`, sorted.
fn members(claims: &Value) -> Vec<&str> {
    let mut members: Vec<&str> = claims
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    members.sort_unstable();
    members
}

#[tokio::test]
async fn the_claims_are_what_access_issues_for_a_login_and_for_a_service_token() {
    let team = Team::start().await;
    let login = team.login_claims("an-aud", "someone@example.com");
    assert_eq!(
        members(&login),
        [
            "aud",
            "country",
            "email",
            "exp",
            "iat",
            "identity_nonce",
            "iss",
            "nbf",
            "sub",
            "type"
        ]
    );
    assert_eq!(login["aud"], serde_json::json!(["an-aud"]));
    assert_eq!(login["email"], "someone@example.com");
    assert_eq!(login["iss"], team.issuer());
    assert_eq!(login["nbf"], login["iat"]);
    let lifetime =
        |claims: &Value| claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap();
    assert_eq!(lifetime(&login), 3600);

    let service = team.service_token_claims("an-aud", "client.access");
    assert_eq!(
        members(&service),
        ["aud", "common_name", "exp", "iat", "iss", "sub", "type"]
    );
    assert_eq!(service["aud"], serde_json::json!(["an-aud"]));
    assert_eq!(service["common_name"], "client.access");
    assert_eq!(service["sub"], "");
    assert_eq!(service["iss"], team.issuer());
    assert_eq!(lifetime(&service), 3600);
}
