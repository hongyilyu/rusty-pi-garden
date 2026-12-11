#![doc = include_str!("../README.md")]

use std::fmt::Display;
use std::net::{Ipv4Addr, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, PoisonError, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::{KeyPair, KeySize};
use aws_lc_rs::signature::{KeyPair as _, RSA_PKCS1_SHA256};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

/// Where an Access team publishes its signing keys.
const CERTS: &str = "/cdn-cgi/access/certs";

/// http's default port, which a URL leaves out.
const HTTP_PORT: u16 = 80;

/// The key a team publishes, and signs [`Team::token`] with. Made on first use, so each run has
/// a new one, and a new `kid`.
pub static TEAM_KEY: LazyLock<Key> = LazyLock::new(Key::generate);

/// A key no team publishes unless a test does, for [`Team::forged`], or a token under a `kid`
/// the team lacks. Made on first use.
pub static OTHER_KEY: LazyLock<Key> = LazyLock::new(Key::generate);

/// An RSA-2048 signing key, with its `kid` and its public half as a JWK, both worked out once
/// when it is made. Only [`TEAM_KEY`] and [`OTHER_KEY`] exist.
pub struct Key {
    pair: KeyPair,
    kid: String,
    jwk: Value,
}

impl Key {
    fn generate() -> Key {
        let pair = KeyPair::generate(KeySize::Rsa2048).expect("an RSA-2048 key");
        let public = pair.public_key();
        let n = b64(public.modulus().big_endian_without_leading_zero());
        let e = b64(public.exponent().big_endian_without_leading_zero());
        let kid = thumbprint(&n, &e);
        let jwk = json!({ "kid": kid, "kty": "RSA", "alg": "RS256", "use": "sig", "e": e, "n": n });
        Key { pair, kid, jwk }
    }

    /// The key's `kid`: its JWK thumbprint (RFC 7638), base64url without padding.
    pub fn kid(&self) -> &str {
        &self.kid
    }
}

/// The RFC 7638 thumbprint of the RSA public key whose modulus is `n` and exponent `e`, each
/// base64url without padding: SHA-256 over the required members, in lexicographic order, with no
/// whitespace.
fn thumbprint(n: &str, e: &str) -> String {
    let members = format!(r#"{{"e":"{e}","kty":"RSA","n":"{n}"}}"#);
    b64(digest(&SHA256, members.as_bytes()))
}

/// A Cloudflare Access team on 127.0.0.1: its keys endpoint, and the issuer its tokens name. It
/// serves until it is dropped.
pub struct Team {
    server: MockServer,
    endpoint: Arc<Endpoint>,
}

/// The keys endpoint: what it answers now, and the fetches it has had.
struct Endpoint {
    answer: RwLock<ResponseTemplate>,
    fetches: AtomicUsize,
    fetched: fn(usize),
}

impl Endpoint {
    /// Counts the fetch, calls `fetched` with the count, and answers what the team serves now.
    fn fetch(&self) -> ResponseTemplate {
        let count = self.fetches.fetch_add(1, Ordering::SeqCst) + 1;
        (self.fetched)(count);
        let answer = self.answer.read().unwrap_or_else(PoisonError::into_inner);
        answer.clone()
    }
}

impl Team {
    /// A team on a port the OS picks, publishing [`TEAM_KEY`], for a test. Panics if it cannot
    /// bind.
    pub async fn start() -> Team {
        Team::bind(0, |_| {})
            .await
            .expect("a fake Access team binds a port on 127.0.0.1")
    }

    /// A team on `127.0.0.1:<port>`, or a port the OS picks for 0, and on no other address,
    /// publishing [`TEAM_KEY`], for a dev run. It calls `fetched` on each request for the keys, a
    /// failed answer's included, with the count of them so far. Fails if it cannot bind, as when
    /// the port is taken. Refuses port 80 with `InvalidInput`, before it binds: a URL leaves out
    /// http's default port, so a verifier of `http://127.0.0.1:80` expects the issuer
    /// `http://127.0.0.1`, and would refuse every token the team signs. The caller reads its own
    /// arguments and prints its own lines.
    pub async fn bind(port: u16, fetched: fn(usize)) -> std::io::Result<Team> {
        if port == HTTP_PORT {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "a fake team cannot serve on port 80: a URL leaves out http's default port, so a \
                 verifier would refuse the issuer its tokens name",
            ));
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
        // The team counts its own fetches, so the server records no request. The one mock still
        // keeps each request it answers, one small GET per fetch.
        let server = MockServer::builder()
            .listener(listener)
            .disable_request_recording()
            .start()
            .await;
        let endpoint = Arc::new(Endpoint {
            answer: RwLock::new(published(&[&TEAM_KEY])),
            fetches: AtomicUsize::new(0),
            fetched,
        });
        let mounted = Arc::clone(&endpoint);
        Mock::given(method("GET"))
            .and(path(CERTS))
            .respond_with(move |_: &Request| mounted.fetch())
            .mount(&server)
            .await;
        Ok(Team { server, endpoint })
    }

    /// `http://127.0.0.1:<port>`: the issuer the team's tokens name, and the value of the app's
    /// `*_DEV_TEAM`.
    pub fn issuer(&self) -> String {
        self.server.uri()
    }

    /// From now on the keys endpoint serves `keys`, in Cloudflare's shape. The count of fetches
    /// goes on.
    pub async fn publish(&self, keys: &[&Key]) {
        self.answer(published(keys));
    }

    /// From now on the keys endpoint answers 500, until the next [`Team::publish`]. The count of
    /// fetches goes on.
    pub async fn fail(&self) {
        self.answer(ResponseTemplate::new(500));
    }

    fn answer(&self, answer: ResponseTemplate) {
        *self
            .endpoint
            .answer
            .write()
            .unwrap_or_else(PoisonError::into_inner) = answer;
    }

    /// The fetches of the keys since the team started, whatever each was answered: the count
    /// `fetched` was last called with.
    pub fn fetches(&self) -> usize {
        self.endpoint.fetches.load(Ordering::SeqCst)
    }

    /// The claims Access puts in a person's login to the application whose audience is `aud`,
    /// valid for an hour by the wall clock: `aud` an array of one, `exp`, `iat`, and `nbf` as
    /// integers, `iss` the team's issuer, and the `email` they signed in with.
    pub fn login_claims(&self, aud: &str, email: &str) -> Value {
        let now = now();
        json!({
            "aud": [aud],
            "email": email,
            "exp": now + 3600,
            "iat": now,
            "nbf": now,
            "iss": self.issuer(),
            "type": "app",
            "identity_nonce": "nonce",
            "sub": "7335d417-61da-459d-899c-0a01c76a2f94",
            "country": "GB",
        })
    }

    /// The claims Access puts in a service token's JWT for `client_id`, for the application
    /// whose audience is `aud`, valid for an hour by the wall clock: `common_name` the client
    /// ID, `sub` empty, no `email`, and no `nbf`. Whether a real one carries `type: "app"` is
    /// unchecked against a captured token.
    pub fn service_token_claims(&self, aud: &str, client_id: &str) -> Value {
        let now = now();
        json!({
            "type": "app",
            "aud": [aud],
            "exp": now + 3600,
            "iss": self.issuer(),
            "common_name": client_id,
            "iat": now,
            "sub": "",
        })
    }

    /// `claims` signed with [`TEAM_KEY`], under its `kid`, as Access forwards a token.
    pub fn token(&self, claims: &impl Display) -> String {
        sign(&TEAM_KEY, &header(TEAM_KEY.kid()), claims)
    }

    /// `claims` signed with [`OTHER_KEY`], under [`TEAM_KEY`]'s `kid`: a token whose signature
    /// the key it names did not make.
    pub fn forged(&self, claims: &impl Display) -> String {
        sign(&OTHER_KEY, &header(TEAM_KEY.kid()), claims)
    }
}

/// An answer of `keys`, in Cloudflare's shape.
fn published(keys: &[&Key]) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(jwks(keys))
}

/// `keys` in the shape Cloudflare's keys endpoint serves: a JWKS, with an entry per key beside it
/// in `public_cert` and `public_certs`, which a verifier ignores. Each entry names the key's `kid`
/// and holds a placeholder where Cloudflare puts its PEM certificate.
fn jwks(keys: &[&Key]) -> Value {
    let jwks: Vec<&Value> = keys.iter().map(|key| &key.jwk).collect();
    let certs: Vec<Value> = keys
        .iter()
        .map(|key| json!({ "kid": key.kid, "cert": "(a PEM certificate)" }))
        .collect();
    json!({ "keys": jwks, "public_cert": certs.first(), "public_certs": certs })
}

/// The JWT header Access writes, for `kid`: RS256, the `kid`, and `typ` JWT.
pub fn header(kid: &str) -> Value {
    json!({ "alg": "RS256", "kid": kid, "typ": "JWT" })
}

/// A JWT of `header` and `claims`, signed RS256 (PKCS#1 v1.5, SHA-256) with `key`, whatever
/// `header` says. `claims` may be a `Value` or raw JSON text, so a test can sign claims a
/// `Value` cannot hold, such as a lone surrogate escape or a duplicate key.
pub fn sign(key: &Key, header: &Value, claims: &impl Display) -> String {
    let message = format!("{}.{}", b64(header.to_string()), b64(claims.to_string()));
    let mut signature = vec![0; key.pair.public_modulus_len()];
    key.pair
        .sign(
            &RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            message.as_bytes(),
            &mut signature,
        )
        .expect("an RSA key signs the JWT");
    format!("{message}.{}", b64(signature))
}

/// `token` with its claims replaced by `claims`, keeping its header and its signature, which did
/// not sign `claims`. Panics if `token` is not three parts.
pub fn with_payload(token: &str, claims: &impl Display) -> String {
    let mut parts = token.split('.');
    let (Some(header), Some(_), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        panic!("with_payload takes a JWT of three parts");
    };
    format!("{header}.{}.{signature}", b64(claims.to_string()))
}

/// `bytes` as a JWT writes each part: base64url, without padding.
pub fn b64(bytes: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Seconds since the epoch, by the wall clock a verifier checks `exp` and `nbf` against.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the wall clock is past the epoch")
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 7638 section 3.1's example: an RSA key and the thumbprint it gives. tests/team.rs
    /// checks that a team publishes its key under that thumbprint.
    #[test]
    fn a_thumbprint_is_rfc_7638s() {
        let n = concat!(
            "0vx7agoebGcQSuuPiLJXZptN9nndrQmbXEps2aiAFbWhM78LhWx4cbbfAAtVT86zwu1RK7aPFFxuhDR1L6tSoc_BJ",
            "ECPebWKRXjBZCiFV4n3oknjhMstn64tZ_2W-5JsGY4Hc5n9yBXArwl93lqt7_RN5w6Cf0h4QyQ5v-65YGjQR0_FD",
            "W2QvzqY368QQMicAtaSqzs8KJZgnYb9c7d0zgdAZHzu6qMQvRL5hajrn1n91CbOpbISD08qNLyrdkt-bFTWhAI4v",
            "MQFh6WeZu0fM4lFd2NcRwr3XPksINHaQ-G_xBniIqbw0Ls1jF44-csFCur-kEgU8awapJzKnqDKgw",
        );
        assert_eq!(
            thumbprint(n, "AQAB"),
            "NzbLsXh8uDCcd-6MNwXF4W_7noWXFZAfHkxZsRGC9Xs"
        );
    }

    #[test]
    fn the_team_key_and_the_other_key_have_different_kids() {
        assert_ne!(TEAM_KEY.kid(), OTHER_KEY.kid());
    }
}
