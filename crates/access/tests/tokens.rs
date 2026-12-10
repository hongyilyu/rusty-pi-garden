//! Every check a token can fail, against the fake Access team of `access_fake`, through a login
//! verifier in an `AdminGate` and through a service-token verifier: the header, the key, the
//! signature, the issuer, the audience, each required claim, and the time window with its
//! leeway. `tests/gates.rs` covers the same checks through a `PersonGate`. A check made before
//! the keys runs in every build and costs no fetch. One that needs the keys needs a fetch over
//! plain http, which only a debug build of the access crate makes.

#[allow(dead_code, reason = "the gate tests use the rest of the support")]
mod support;

use access::cloudflare::{Check, TokenError, VerifyError};
use access::{AdminGate, Admission, Auth, Refusal};
use access_fake::{TEAM_KEY, Team, b64, sign};
use http::{Method, StatusCode};
use serde_json::{Value, json};

use support::{app, request, verifier};

/// The admin application, whose logins an `AdminGate` admits.
const ADMIN: &str = "test-admin-application-aud";

/// The application whose service tokens a gate of the app's own admits.
const UPLOAD: &str = "test-upload-application-aud";

/// A client ID in Cloudflare's shape.
const CLIENT: &str = "e367826f93b8d71185e03fe518aff3b4.access";

/// The email in every login here. The admin gate reads none.
const EMAIL: &str = "someone@example.com";

/// The admin gate, verifying logins to [`ADMIN`] against `team`.
fn admin(team: &Team) -> AdminGate {
    AdminGate::new(Auth::Cloudflare(verifier(team).login(ADMIN)), app())
}

/// How `gate` answers a GET that sends `token`.
async fn admit(gate: &AdminGate, token: &str) -> Result<Admission, Refusal> {
    gate.admit(&Method::GET, &request(token, None)).await
}

/// The refusal of a token that failed `error`.
fn refused_for(error: TokenError) -> Refusal {
    Refusal::Cloudflare(VerifyError::Token(error))
}

/// Tokens that no key could verify, each named and with the error it is refused with: what the
/// verifier tells from the header alone, before it looks up a key. All but "not a JWT" carry
/// `claims`.
fn unverifiable(claims: &Value) -> [(&'static str, String, TokenError); 4] {
    let kid = TEAM_KEY.kid();
    let unsigned = format!(
        "{}.{}.",
        b64(json!({ "alg": "none", "kid": kid, "typ": "JWT" }).to_string()),
        b64(claims.to_string())
    );
    [
        (
            "HS256",
            sign(
                &TEAM_KEY,
                &json!({ "alg": "HS256", "kid": kid, "typ": "JWT" }),
                claims,
            ),
            TokenError::Invalid(Check::Algorithm),
        ),
        // jsonwebtoken's header has no `none` algorithm, so the header does not parse.
        ("alg none", unsigned, TokenError::Malformed),
        (
            "no kid",
            sign(&TEAM_KEY, &json!({ "alg": "RS256", "typ": "JWT" }), claims),
            TokenError::Malformed,
        ),
        ("not a JWT", "not-a-jwt".to_owned(), TokenError::Malformed),
    ]
}

/// Runs without debug assertions too: a token these checks refuse never costs a fetch, so a
/// release build, which cannot fetch from the fake, refuses it the same way.
#[tokio::test]
async fn a_token_no_key_could_verify_is_refused_by_its_header_before_any_key_fetch() {
    let team = Team::start().await;
    let gate = admin(&team);
    for (what, token, error) in unverifiable(&team.login_claims(ADMIN, EMAIL)) {
        let refused = admit(&gate, &token).await.unwrap_err();
        assert_eq!(refused, refused_for(error), "{what}");
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED, "{what}");
    }
    let service = verifier(&team).service_token(UPLOAD);
    for (what, token, error) in unverifiable(&team.service_token_claims(UPLOAD, CLIENT)) {
        let refused = service
            .verify::<Value>(&request(&token, None))
            .await
            .unwrap_err();
        assert_eq!(refused, VerifyError::Token(error), "{what}");
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED, "{what}");
    }
    assert_eq!(team.fetches(), 0);
}

/// Tests that verify a token. Each needs a key fetch from the fake team over plain http, and only
/// a debug build of the access crate fetches over plain http.
#[cfg(debug_assertions)]
mod verified {
    use std::time::Duration;

    use access::cloudflare::{self, Check, FetchFailure, KeysError, TokenError, VerifyError};
    use access::{AdminGate, Admission, Auth, Refusal};
    use access_fake::{OTHER_KEY, TEAM_KEY, Team, header, now, sign, with_payload};
    use http::StatusCode;
    use serde_json::{Value, json};

    use super::{ADMIN, CLIENT, EMAIL, UPLOAD, admin, admit, refused_for};
    use crate::support::{app, request, verifier};

    fn invalid(check: Check) -> Refusal {
        refused_for(TokenError::Invalid(check))
    }

    /// `claims` with `claim` set to `at`.
    fn with(mut claims: Value, claim: &str, at: u64) -> Value {
        claims[claim] = json!(at);
        claims
    }

    /// `claims` with `member` set to `value`, or with no `member` for `None`.
    fn changed(mut claims: Value, member: &str, value: Option<Value>) -> Value {
        match value {
            Some(value) => claims[member] = value,
            None => drop(claims.as_object_mut().unwrap().remove(member)),
        }
        claims
    }

    /// The claims that break one check each, by name, with the check that refuses them.
    fn broken(claims: &Value) -> Vec<(&'static str, Value, Check)> {
        let other_issuer = Some(json!("https://other.cloudflareaccess.com"));
        let other_audience = Some(json!(["another-application-aud"]));
        let mut broken = vec![
            ("another issuer", "iss", other_issuer, Check::Issuer),
            ("another audience", "aud", other_audience, Check::Audience),
            ("no iss", "iss", None, Check::MissingClaim),
            ("no aud", "aud", None, Check::MissingClaim),
            ("no exp", "exp", None, Check::MissingClaim),
        ];
        if claims.get("nbf").is_some() {
            broken.push(("no nbf", "nbf", None, Check::MissingClaim));
        }
        broken
            .into_iter()
            .map(|(what, member, value, check)| {
                (what, changed(claims.clone(), member, value), check)
            })
            .collect()
    }

    #[tokio::test]
    async fn a_token_naming_another_issuer_or_audience_or_missing_a_required_claim_is_refused() {
        let team = Team::start().await;
        let gate = admin(&team);
        for (what, claims, check) in broken(&team.login_claims(ADMIN, EMAIL)) {
            let refused = admit(&gate, &team.token(&claims)).await.unwrap_err();
            assert_eq!(refused, invalid(check), "a login with {what}");
            assert_eq!(
                refused.status(),
                StatusCode::UNAUTHORIZED,
                "a login with {what}"
            );
        }
        let service = verifier(&team).service_token(UPLOAD);
        for (what, claims, check) in broken(&team.service_token_claims(UPLOAD, CLIENT)) {
            let refused = service
                .verify::<Value>(&request(&team.token(&claims), None))
                .await
                .unwrap_err();
            let expected = VerifyError::Token(TokenError::Invalid(check));
            assert_eq!(refused, expected, "a service token with {what}");
        }
        // The claims as built pass both, so each refusal above is its one change's.
        let login = admit(&gate, &team.token(&team.login_claims(ADMIN, EMAIL))).await;
        assert!(matches!(login, Ok(Admission::Read)), "{login:?}");
        let token = team.token(&team.service_token_claims(UPLOAD, CLIENT));
        assert!(
            service
                .verify::<Value>(&request(&token, None))
                .await
                .is_ok()
        );
    }

    /// Moves tokio's clock, which the key cache reads, on by `by`, then lets it run again, so
    /// the next fetch's timeout runs on a clock that moves.
    async fn later(by: Duration) {
        tokio::time::pause();
        tokio::time::advance(by).await;
        tokio::time::resume();
    }

    #[tokio::test]
    async fn a_kid_the_team_does_not_publish_is_refused_after_one_fetch_however_often_it_comes() {
        let team = Team::start().await;
        let gate = admin(&team);
        let claims = team.login_claims(ADMIN, EMAIL);
        let unpublished = sign(&OTHER_KEY, &header(OTHER_KEY.kid()), &claims);
        for attempt in 1..=2 {
            let refused = admit(&gate, &unpublished).await.unwrap_err();
            assert_eq!(refused, refused_for(TokenError::UnknownKey), "{attempt}");
            assert_eq!(refused.status(), StatusCode::UNAUTHORIZED, "{attempt}");
        }
        assert_eq!(team.fetches(), 1);
    }

    #[tokio::test]
    async fn a_token_the_key_its_kid_names_did_not_sign_is_a_bad_signature() {
        let team = Team::start().await;
        let gate = admin(&team);
        let claims = team.login_claims(ADMIN, EMAIL);
        let mut other = claims.clone();
        other["email"] = json!("other@example.com");
        for (what, token) in [
            (
                "signed by a key the team does not publish",
                team.forged(&claims),
            ),
            (
                "claims the signature did not sign",
                with_payload(&team.token(&claims), &other),
            ),
        ] {
            let refused = admit(&gate, &token).await.unwrap_err();
            assert_eq!(refused, invalid(Check::Signature), "{what}");
            assert_eq!(refused.status(), StatusCode::UNAUTHORIZED, "{what}");
        }
        // The same claims, signed by the key the kid names, pass.
        let signed = admit(&gate, &team.token(&claims)).await;
        assert!(matches!(signed, Ok(Admission::Read)), "{signed:?}");
    }

    #[tokio::test]
    async fn exp_and_nbf_stretch_ten_seconds_and_no_further() {
        let team = Team::start().await;
        let gate = admin(&team);
        let login = || team.login_claims(ADMIN, EMAIL);
        let now = now();
        // Inside the ten seconds of leeway, and past them, by more than a tick of the clock.
        for (what, claims) in [
            ("expired eight seconds ago", with(login(), "exp", now - 8)),
            ("valid from eight seconds on", with(login(), "nbf", now + 8)),
        ] {
            let admitted = admit(&gate, &team.token(&claims)).await;
            assert!(
                matches!(admitted, Ok(Admission::Read)),
                "{what}: {admitted:?}"
            );
        }
        for (what, claims, check) in [
            (
                "expired twelve seconds ago",
                with(login(), "exp", now - 12),
                Check::Expired,
            ),
            (
                "valid from twelve seconds on",
                with(login(), "nbf", now + 12),
                Check::Immature,
            ),
        ] {
            let refused = admit(&gate, &team.token(&claims)).await.unwrap_err();
            assert_eq!(refused, invalid(check), "{what}");
            assert_eq!(refused.status(), StatusCode::UNAUTHORIZED, "{what}");
        }
    }

    #[tokio::test]
    async fn a_service_token_with_no_nbf_is_admitted_as_one_and_refused_as_a_login() {
        let team = Team::start().await;
        let verifier = verifier(&team);
        let claims = team.service_token_claims(UPLOAD, CLIENT);
        let token = team.token(&claims);
        let verified: Value = verifier
            .service_token(UPLOAD)
            .verify(&request(&token, None))
            .await
            .unwrap();
        assert_eq!(verified["common_name"], CLIENT);

        let login = AdminGate::new(Auth::Cloudflare(verifier.login(UPLOAD)), app());
        let refused = admit(&login, &token).await.unwrap_err();
        assert_eq!(refused, invalid(Check::MissingClaim));
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);

        // A service token's `nbf` is checked when it has one.
        let early = team.token(&with(claims, "nbf", now() + 12));
        let refused = verifier
            .service_token(UPLOAD)
            .verify::<Value>(&request(&early, None))
            .await
            .unwrap_err();
        assert_eq!(
            refused,
            VerifyError::Token(TokenError::Invalid(Check::Immature))
        );
    }

    #[tokio::test]
    async fn keys_the_team_fails_to_serve_are_503_until_a_fetch_a_minute_on_finds_them() {
        let team = Team::start().await;
        let gate = admin(&team);
        let token = team.token(&team.login_claims(ADMIN, EMAIL));
        team.fail().await;
        let refused = admit(&gate, &token).await.unwrap_err();
        let failed = FetchFailure::Status(StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            refused,
            Refusal::Cloudflare(VerifyError::Keys(KeysError::Fetch(failed)))
        );
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(team.fetches(), 1);

        // The team serves its keys again, and the next fetch waits out the floor.
        team.publish(&[&TEAM_KEY]).await;
        let refused = admit(&gate, &token).await.unwrap_err();
        assert_eq!(
            refused,
            Refusal::Cloudflare(VerifyError::Keys(KeysError::Unavailable))
        );
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(team.fetches(), 1);
        later(Duration::from_secs(60)).await;
        let admitted = admit(&gate, &token).await;
        assert!(matches!(admitted, Ok(Admission::Read)), "{admitted:?}");
        assert_eq!(team.fetches(), 2);
    }

    #[tokio::test]
    async fn the_dev_team_a_fakes_issuer_names_verifies_its_tokens() {
        let team = Team::start().await;
        let url = cloudflare::dev_team(&team.issuer()).unwrap();
        let verifier = cloudflare::Team::new(&url, |_| {}).unwrap();
        let gate = AdminGate::new(Auth::Cloudflare(verifier.login(ADMIN)), app());
        let admitted = admit(&gate, &team.token(&team.login_claims(ADMIN, EMAIL))).await;
        assert!(matches!(admitted, Ok(Admission::Read)), "{admitted:?}");
        assert_eq!(team.fetches(), 1);
    }

    /// The README's claim for a dev team restarted on the same port: a running app takes its new
    /// key at the first fetch a minute allows, and refuses the old one from then on.
    #[tokio::test]
    async fn a_new_key_is_taken_at_the_first_fetch_a_minute_allows_and_the_old_refused_after() {
        let team = Team::start().await;
        let gate = admin(&team);
        let claims = team.login_claims(ADMIN, EMAIL);
        let old = team.token(&claims);
        let first = admit(&gate, &old).await;
        assert!(matches!(first, Ok(Admission::Read)), "{first:?}");
        assert_eq!(team.fetches(), 1);

        team.publish(&[&OTHER_KEY]).await;
        let new = sign(&OTHER_KEY, &header(OTHER_KEY.kid()), &claims);
        // Inside the minute, its kid is unknown, and costs no fetch.
        let refused = admit(&gate, &new).await.unwrap_err();
        assert_eq!(refused, refused_for(TokenError::UnknownKey));
        assert_eq!(team.fetches(), 1);

        later(Duration::from_secs(60)).await;
        let admitted = admit(&gate, &new).await;
        assert!(matches!(admitted, Ok(Admission::Read)), "{admitted:?}");
        assert_eq!(team.fetches(), 2);
        let refused = admit(&gate, &old).await.unwrap_err();
        assert_eq!(refused, refused_for(TokenError::UnknownKey));
        assert_eq!(team.fetches(), 2);
    }
}
