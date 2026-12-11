# access-fake

`access-fake` is a Cloudflare Access team on 127.0.0.1 for tests and dev runs: a keys endpoint and a signer. It depends on neither `access` nor jsonwebtoken, so its tokens are encoded and signed by other code than the jsonwebtoken that checks them. Both reach aws-lc-rs for the RSA arithmetic. Only a build of `access` with debug assertions fetches keys over plain http, so only such a build verifies its tokens. A release build answers 503 for them.

- `Team::start()` serves a team on a port the OS picks, and panics if it cannot. It is for tests.
- `Team::bind(port, fetched)` serves on `127.0.0.1:<port>`, or a port the OS picks for 0, and on no other address. It calls `fetched` on each request for the keys, a failed answer's included, with the count of them so far. It refuses port 80, where a verifier would refuse its tokens' issuer. It serves until the `Team` is dropped. The caller reads its own arguments and prints its own lines. It is for a dev run.
- `Team::issuer()` is `http://127.0.0.1:<port>`: the issuer its tokens name, and the value of the app's `*_DEV_TEAM`, which `access::cloudflare::dev_team` reads.
- The process makes two RSA keys on first use: `TEAM_KEY`, which a team publishes, and `OTHER_KEY`, which it does not. A key's `kid` is its JWK thumbprint, so each run has new ones. Restart a dev team on the same port and a running app takes its new tokens within a minute, at its next key fetch, and refuses the old ones from then on. `Team::publish` serves other keys, for a test of rotation, and `Team::fail` answers 500 until the next `publish`. `Team::fetches` counts the fetches of the keys since the team started, whatever it served.
- The keys endpoint answers in the shape Cloudflare's does: a JWKS, with an entry per key beside it in `public_cert` and `public_certs`, which a verifier ignores. Each entry names the key's `kid` and holds a placeholder where Cloudflare puts the key's PEM certificate.
- `login_claims` and `service_token_claims` are what Access issues, valid for an hour by the wall clock. A service token's claims have `common_name` the client ID, `sub` empty, no `email`, and no `nbf`. Whether a real one carries `type: "app"` is unchecked against a captured token. `Team::token` signs claims with `TEAM_KEY` under its `kid`, and `Team::forged` with `OTHER_KEY` under `TEAM_KEY`'s.
- `sign` signs RS256 whatever `header` says, and `claims` may be raw JSON text, so a test can make any token Cloudflare would not. `with_payload` swaps a token's claims and keeps its signature, and `b64` writes a part by hand, such as for `alg: none`.

The crate's own code writes no log line. wiremock, which serves the endpoint, logs through the `log` crate: at debug on each request, with the details of any request it does not answer, and at debug and info when a `Team` is dropped. No public signature names a type of wiremock's.

## Depend on it

An app takes it as a dev-dependency, at the commit its `access` pins:

```toml
[dev-dependencies]
access-fake = { git = "https://github.com/hongyilyu/rusty-pi-garden", rev = "<commit>" }
```

A dev example in `examples/` builds with the dev-dependencies, so it needs nothing more. An app's own copy published its key as `k1`. Each `"k1"` its tests name becomes `TEAM_KEY.kid()`, a list of strings a log must not hold among them, since there a stale `"k1"` still passes. A literal for a `kid` never published, such as `"k9"`, can stay. A crate that is itself test support, as herald-testkit is, takes it as a normal dependency. The `access` crate's own tests take it by path.

## A test

`ADMIN_AUD` and `origin()` are the app's own.

```rust,ignore
use access::{AdminGate, Admission, Auth, cloudflare};
use access_fake::Team;
use http::{HeaderMap, HeaderValue, Method};

/// Only a debug build of `access` fetches the fake's keys over plain http.
#[cfg(debug_assertions)]
#[tokio::test]
async fn a_login_to_the_admin_application_is_admitted() {
    let team = Team::start().await;
    let url = cloudflare::dev_team(&team.issuer()).unwrap();
    let verifier = cloudflare::Team::new(&url, |_| {}).unwrap();
    let gate = AdminGate::new(Auth::Cloudflare(verifier.login(ADMIN_AUD)), origin());
    let token = team.token(&team.login_claims(ADMIN_AUD, "someone@example.com"));
    let mut headers = HeaderMap::new();
    headers.insert("cf-access-jwt-assertion", HeaderValue::from_str(&token).unwrap());
    let admitted = gate.admit(&Method::GET, &headers).await;
    assert!(matches!(admitted, Ok(Admission::Read)));
    assert_eq!(team.fetches(), 1);
}
```

## A dev run

An app's `examples/fake_team.rs` serves a team for a debug build of the app, and prints what the app and a shell need as `NAME=value` lines. `ADMIN_AUD` is the app's own:

```rust,ignore
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    // The app reads its own arguments, such as `--port <port>`.
    let port = 4100;
    let team = access_fake::Team::bind(port, |n| println!("keys fetched {n}")).await?;
    println!("APP_DEV_TEAM={}", team.issuer());
    println!("ADMIN_AUD={ADMIN_AUD}");
    println!("ADMIN={}", team.token(&team.login_claims(ADMIN_AUD, "owner@example.com")));
    // SIGINT or SIGTERM ends the process, and the team with it.
    std::future::pending::<()>().await;
    Ok(())
}
```

## Decisions

These were ruled on when five copies of a fake team, in notion-rss, cameo, herald, spotter and the garden's own tests, became this crate.

- **A crate, not a feature of `access`.** Every copy said its tokens were signed by other code than the jsonwebtoken that verifies them. A crate that depends on neither `access` nor jsonwebtoken makes that true in its manifest. The fake needs nothing private from `access`. `access` takes no optional signer, so no feature unification can put one in an app's gate. cameo, spotter, herald and notion-rss hold `access-gate`, the earlier home of `access`, as an optional dependency of a feature. A feature of `access` would need a second entry in their `[dev-dependencies]`. A crate of its own leaves that entry alone. There is no guard either: a `compile_error!` or a `debug_assertions` gate would break the tests that never fetch, and the fake's debug assertions are not the ones `access` reads.
- **The library binds, and the app parses and prints.** A shared `serve` would print, pick exit codes and a usage text, in a garden whose crates write no line, and herald-dev could not use it. Binding here means an app cannot bind wider, and `issuer()` always fits the `*_DEV_TEAM` rule, and a verifier built from it admits the team's tokens. That is why `bind` refuses port 80: `url` drops http's default port, so `dev_team("http://127.0.0.1:80")` answers `http://127.0.0.1/`, a verifier expects the issuer `http://127.0.0.1`, and a team there would sign `http://127.0.0.1:80`. `dev_team` still takes port 80, as the apps' own rules did, for a team that names its origin. The fake does not sign the origin's form on port 80 instead: `issuer()` would then mean two things, and the branch could not run in a test without the right to bind port 80. No public signature takes a listener, a mock server or a responder, so the garden can replace wiremock. The `fetched` hook replaces spotter's counting responder. It is called for every request, so a developer sees when a running app fetched a restarted team's keys. `cloudflare::Team::new`'s `fetched` differs: `access` calls it after a fetch that found keys, with how many.
- **Two keys per process, each with its thumbprint as its `kid`.** A key per `Team` would cost every test an RSA-2048 key, and tokens cannot cross two teams that serve at once, since `iss` carries the port. Two teams one after the other on the same port share the issuer and the keys, so a token from the first verifies against the second. With a fixed `kid` such as `k1`, a running app would refuse a restarted team's tokens as badly signed for up to an hour. With a new `kid`, its cache fetches again once a minute allows, so on a fixed port it recovers with no restart. A thumbprint needs no state, and a new key cannot be published under an old `kid` by accident. `Key`'s constructor is private, so `TEAM_KEY` and `OTHER_KEY` are the only keys. For a `kid` the team never published, a test uses `OTHER_KEY.kid()`, or any literal such as `k9`.
- **This surface, and no more.** `sign` with any header and `b64` stay, for HS256, a missing or wrong `kid`, and `alg: none`, so an app's token checks move here by changing their imports and the `kid`. Three things are left out. `answer`, `serving` and `jwks` were used only by the examples. A verifier and request headers would make the fake depend on `access` and http, so they stay helpers in each app's tests. cameo's flipped signature byte needs a base64 decode and has one user. The garden's tests check every way a token can fail, so each item here has a user.
- **Dependencies at the versions the apps lock.** aws-lc-rs 1.18.1, which three apps lock and run this signer with. serde_json 1.0.151, since asking for the garden's 1.0.154 would move cameo, spotter and notion-rss. base64 0.23.1, which is in every lock beside 0.22.1, and whose type crosses no signature. No tokio: wiremock serves on a thread and runtime of its own, so a test's paused clock does not stall it.
- **The JWKS in Cloudflare's shape.** The verifier reads a JWKS. With `keys` alone, a change that refused unknown members would pass every test and fail against the real endpoint.
- **`fetches()` counts since the team started, and is not async.** It agrees with the `fetched` hook. Four of the copies forgot the count whenever they changed the answer, and no app test was found that reads it after `fail()`.
- **The claim builders take the audience.** spotter's `login_claims(aud, email)` won, and `service_token_claims(aud, client_id)` follows it. The constants stay in the apps.
- **`sign` takes `claims: &impl Display`.** A `serde_json::Value` cannot hold a lone surrogate or a duplicate key, so raw JSON text has to be signable.
- **`expect` with a message, never `unwrap`**, in the library, as herald's copy did.
