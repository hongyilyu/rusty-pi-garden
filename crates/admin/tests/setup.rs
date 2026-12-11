//! The setup skeleton: how a form is read, where a request was sent, and the router that serves
//! the page before a save and the saved router after it.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use access::Refusal;
use access::cloudflare::{Check, KeysError, TokenError, VerifyError};
use admin::setup::{
    self, Field, GateField, Page, Refused, Serving, fields, gate_said, one, read_form, sent_to,
};
use admin::{Covered, Csp};
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{CONTENT_LENGTH, CONTENT_SECURITY_POLICY, HOST};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use leptos::nonce::Nonce;
use support::{NO_SCRIPT, assert_gated, body_of, exchange, probe, request};
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Column {
    PublicBaseUrl,
    AccessTeamDomain,
    AdminAud,
    Secret,
}

impl Field for Column {
    const ALL: &'static [Column] = &[
        Column::PublicBaseUrl,
        Column::AccessTeamDomain,
        Column::AdminAud,
        Column::Secret,
    ];

    fn name(self) -> &'static str {
        match self {
            Column::PublicBaseUrl => "public_base_url",
            Column::AccessTeamDomain => "access_team_domain",
            Column::AdminAud => "admin_aud",
            Column::Secret => "secret",
        }
    }
}

const SETUP: [Column; 3] = [
    Column::PublicBaseUrl,
    Column::AccessTeamDomain,
    Column::AdminAud,
];

#[test]
fn each_field_is_read_once_trimmed_and_a_missing_or_doubled_one_is_named() {
    let (typed, wrong) = fields(
        b"public_base_url=+https%3A%2F%2Fh.test+&access_team_domain=t.test&admin_aud=a&x=y",
        &SETUP,
    );
    assert_eq!(wrong, None);
    assert_eq!(typed.get(Column::PublicBaseUrl), "https://h.test");
    assert_eq!(typed.get(Column::AccessTeamDomain), "t.test");
    assert_eq!(typed.get(Column::AdminAud), "a");

    let (_, wrong) = fields(b"public_base_url=a&access_team_domain=b", &SETUP);
    assert_eq!(wrong, Some(Column::AdminAud));

    let (typed, wrong) = fields(
        b"public_base_url=a&public_base_url=z&access_team_domain=b&admin_aud=c",
        &SETUP,
    );
    assert_eq!(wrong, Some(Column::PublicBaseUrl));
    assert_eq!(typed.get(Column::PublicBaseUrl), "a");
}

/// A pasted no-break space goes, as Unicode whitespace does. U+200B and U+FEFF are not
/// whitespace, so they reach the app's parse.
#[test]
fn a_value_loses_the_unicode_whitespace_around_it_and_nothing_else() {
    let (typed, wrong) = fields(
        b"public_base_url=%C2%A0https%3A%2F%2Fh.test%E2%80%83\
          &access_team_domain=%E2%80%8Bt.test&admin_aud=a%EF%BB%BF",
        &SETUP,
    );
    assert_eq!(wrong, None);
    assert_eq!(typed.get(Column::PublicBaseUrl), "https://h.test");
    assert_eq!(typed.get(Column::AccessTeamDomain), "\u{200B}t.test");
    assert_eq!(typed.get(Column::AdminAud), "a\u{FEFF}");
}

#[test]
fn a_form_reads_only_the_fields_it_is_asked_for() {
    let (typed, wrong) = fields(
        b"secret=s&public_base_url=u&secret=t",
        &[Column::PublicBaseUrl],
    );
    assert_eq!(wrong, None);
    assert_eq!(typed.get(Column::PublicBaseUrl), "u");
    assert_eq!(typed.get(Column::Secret), "");
}

#[tokio::test]
async fn a_form_over_4_kib_or_cut_short_is_not_read() {
    let just = vec![b'a'; 4 * 1024];
    assert_eq!(
        read_form(Body::from(just.clone())).await.as_deref(),
        Some(&just[..])
    );
    assert_eq!(read_form(Body::from(vec![b'a'; 4 * 1024 + 1])).await, None);
    let cut = futures_util::stream::iter([Ok("a=b"), Err(std::io::Error::other("cut short"))]);
    assert_eq!(read_form(Body::from_stream(cut)).await, None);
}

fn hosts(sent: &[&str]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for host in sent {
        headers.append(HOST, HeaderValue::from_str(host).unwrap());
    }
    headers
}

#[test]
fn the_origin_sent_to_is_the_one_bare_host() {
    let origin = |url: &str| Some(Url::parse(url).unwrap().origin());
    assert_eq!(sent_to(&hosts(&["h.test"])), origin("https://h.test"));
    assert_eq!(sent_to(&hosts(&["H.Test:443"])), origin("https://h.test"));
    assert_eq!(
        sent_to(&hosts(&["h.test:8443"])),
        origin("https://h.test:8443")
    );
    assert_eq!(
        sent_to(&hosts(&["[::1]:8443"])),
        origin("https://[::1]:8443")
    );
    for sent in [
        &[][..],
        &["h.test", "h.test"],
        &["h.test/admin"],
        &["h.test/"],
        &["h.test/a/.."],
        &["h.test\\"],
        &["user@h.test"],
        &["@h.test"],
        &[":@h.test"],
        &["h%2Etest"],
        &["h.test?x"],
        &["h.test#x"],
        &["h.te\tst"],
        &["h.test\t"],
        &["h.test "],
        &["h.test:\t443"],
        &["h_test"],
        &[""],
    ] {
        assert_eq!(sent_to(&hosts(sent)), None, "{sent:?}");
    }
    assert_eq!(one(&hosts(&["a", "b"]), &HOST), None);
}

/// A page that answers a GET with the nonce it was handed, and builds the serving router on a
/// POST, counting builds. A body of `fail` makes the build fail.
struct Counting {
    builds: Arc<AtomicUsize>,
}

impl Page for Counting {
    async fn answer(&self, request: Request, serving: &Serving) -> Response {
        if request.method() != Method::POST {
            let nonce = request.extensions().get::<Nonce>().map(ToString::to_string);
            return format!("{} {}", request.method(), nonce.unwrap_or_default()).into_response();
        }
        let body = read_form(request.into_body()).await.unwrap();
        let builds = Arc::clone(&self.builds);
        let built = serving
            .start(|| async move {
                builds.fetch_add(1, Ordering::SeqCst);
                if &body[..] == b"fail" {
                    return Err("the build failed");
                }
                // Pending once, so the other save of a `join!` runs while this one builds.
                tokio::task::yield_now().await;
                Ok(Router::new().fallback(|| async { "serving" }))
            })
            .await;
        match built {
            Ok(()) => StatusCode::SEE_OTHER.into_response(),
            Err(said) => (StatusCode::SERVICE_UNAVAILABLE, said).into_response(),
        }
    }
}

fn waiting() -> Router {
    Router::new()
        .route("/healthz", any(|| async { "ok" }))
        .fallback(|| async { StatusCode::NOT_FOUND })
}

fn post(body: &'static str) -> Request {
    Request::builder()
        .method(Method::POST)
        .uri("/admin/setup")
        .body(Body::from(body))
        .unwrap()
}

fn app(builds: &Arc<AtomicUsize>, csp: Csp) -> Router {
    let page = Counting {
        builds: Arc::clone(builds),
    };
    setup::router(waiting(), Covered::ADMIN, csp, page)
}

#[tokio::test]
async fn before_a_save_the_page_answers_covered_paths_and_the_waiting_router_the_rest() {
    let builds = Arc::new(AtomicUsize::new(0));
    let app = app(&builds, Csp::NO_SCRIPT);
    let page = exchange(&app, request(Method::GET, "/admin/setup")).await;
    assert_eq!(assert_gated(&page), NO_SCRIPT);
    assert!(body_of(page).await.starts_with("GET "));

    for method in [Method::GET, Method::POST] {
        let health = exchange(&app, probe(method.clone())).await;
        assert_eq!(health.status(), StatusCode::OK, "{method}");
        assert!(!health.headers().contains_key(CONTENT_SECURITY_POLICY));
    }
    let miss = exchange(&app, request(Method::GET, "/feeds")).await;
    assert_eq!(miss.status(), StatusCode::NOT_FOUND);
    assert_eq!(builds.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_page_gets_the_nonce_its_policy_names_and_a_head_as_its_get() {
    let builds = Arc::new(AtomicUsize::new(0));
    let app = app(&builds, Csp::none().scripts());
    let page = exchange(&app, request(Method::GET, "/admin/setup")).await;
    let policy = assert_gated(&page);
    let said = body_of(page).await;
    let nonce = said.strip_prefix("GET ").unwrap();
    assert!(!nonce.is_empty(), "the page got no nonce");
    assert!(
        policy.contains(&format!("'nonce-{nonce}'")),
        "{policy} does not name {nonce}"
    );
    let head = exchange(&app, request(Method::HEAD, "/admin/setup")).await;
    assert_eq!(head.headers()[CONTENT_LENGTH], said.len().to_string());
    assert_eq!(body_of(head).await, "");
}

#[tokio::test]
async fn a_save_builds_the_serving_router_once_and_every_request_goes_to_it() {
    let builds = Arc::new(AtomicUsize::new(0));
    let app = app(&builds, Csp::NO_SCRIPT);
    let (first, second) = tokio::join!(exchange(&app, post("ok")), exchange(&app, post("ok")));
    assert_eq!(first.status(), StatusCode::SEE_OTHER);
    assert_eq!(second.status(), StatusCode::SEE_OTHER);
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    let health = exchange(&app, probe(Method::GET)).await;
    assert_eq!(body_of(health).await, "serving");
    for path in ["/admin/setup", "/admin", "/healthz", "/feeds"] {
        let answer = exchange(&app, request(Method::GET, path)).await;
        assert!(
            !answer.headers().contains_key(CONTENT_SECURITY_POLICY),
            "{path} was dressed by the setup router"
        );
        assert_eq!(body_of(answer).await, "serving", "{path}");
    }
}

#[tokio::test]
async fn a_failed_save_leaves_the_page_and_a_save_again_builds() {
    let builds = Arc::new(AtomicUsize::new(0));
    let app = app(&builds, Csp::NO_SCRIPT);
    let failed = exchange(&app, post("fail")).await;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body_of(failed).await, "the build failed");
    let page = exchange(&app, request(Method::GET, "/admin/setup")).await;
    assert!(body_of(page).await.starts_with("GET "));
    let saved = exchange(&app, post("ok")).await;
    assert_eq!(saved.status(), StatusCode::SEE_OTHER);
    assert_eq!(builds.load(Ordering::SeqCst), 2);
}

#[test]
fn a_refusal_is_the_forms_fault_a_wrong_address_or_the_gates_own_status() {
    type Said = Refused<Column, &'static str>;
    for (refused, status) in [
        (Said::Unreadable, StatusCode::BAD_REQUEST),
        (Said::Field(Column::AdminAud), StatusCode::BAD_REQUEST),
        (Said::Invalid("must be an origin"), StatusCode::BAD_REQUEST),
        (Said::Elsewhere, StatusCode::FORBIDDEN),
        (Said::Gate(Refusal::CrossOrigin), StatusCode::FORBIDDEN),
        (
            Said::Gate(Refusal::Cloudflare(VerifyError::NoToken)),
            StatusCode::UNAUTHORIZED,
        ),
        (
            Said::Gate(Refusal::Cloudflare(VerifyError::Token(
                TokenError::Invalid(Check::Audience),
            ))),
            StatusCode::UNAUTHORIZED,
        ),
        (
            Said::Gate(Refusal::Cloudflare(VerifyError::Keys(
                KeysError::Unavailable,
            ))),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        assert_eq!(refused.status(), status, "{refused:?}");
    }
}

#[test]
fn the_gates_refusal_is_said_with_the_field_it_is_about() {
    let token = |error| Refusal::Cloudflare(VerifyError::Token(error));
    for (refusal, said, field) in [
        (
            Refusal::CrossOrigin,
            "Your browser did not send the form from the Public URL. Open this page at the \
             Public URL, load it again, then save.",
            None,
        ),
        (
            Refusal::Cloudflare(VerifyError::NoToken),
            "Access sent no login with the form, so the admin application does not cover \
             /admin/setup. Add the paths admin and admin/* to it, then load the page again.",
            None,
        ),
        (
            token(TokenError::UnknownKey),
            "Your login is not from that team. Check the Access team domain.",
            Some(GateField::TeamDomain),
        ),
        (
            token(TokenError::Invalid(Check::Issuer)),
            "Your login is not from that team. Check the Access team domain.",
            Some(GateField::TeamDomain),
        ),
        (
            token(TokenError::Invalid(Check::Signature)),
            "Your login is not from that team. Check the Access team domain.",
            Some(GateField::TeamDomain),
        ),
        (
            token(TokenError::Invalid(Check::Audience)),
            "Your login is for another application. Check the Admin application audience.",
            Some(GateField::AdminAudience),
        ),
        (
            token(TokenError::Invalid(Check::Expired)),
            "Your login has expired. Load the page again to sign in again, then save.",
            None,
        ),
        (
            token(TokenError::Malformed),
            "Your login did not verify. Load the page again, then save.",
            None,
        ),
        (
            Refusal::Cloudflare(VerifyError::Keys(KeysError::Unavailable)),
            "herald could not fetch that team's keys. Check the Access team domain.",
            Some(GateField::TeamDomain),
        ),
    ] {
        assert_eq!(
            gate_said(refusal, "herald"),
            (said.to_owned(), field),
            "{refusal:?}"
        );
    }
}

/// Real logins from a fake team, checked by a real admin gate. Only a debug build of `access`
/// fetches the fake team's keys.
#[cfg(debug_assertions)]
mod verified {
    use admin::setup::admit_save;

    use super::support::team::{ADMIN_AUD, admin_gate, headers, login};
    use super::*;

    /// The origin these saves come from, and the one the gate takes writes from.
    const PUBLIC: &str = "https://h.test";

    fn public() -> url::Origin {
        Url::parse(PUBLIC).unwrap().origin()
    }

    #[tokio::test]
    async fn a_save_is_admitted_only_as_a_write_from_the_public_url() {
        let team = access_fake::Team::start().await;
        let gate = admin_gate(&team, public());
        let owner = login(&team, ADMIN_AUD);
        let saved = admit_save(&gate, &Method::POST, &headers(Some(&owner), PUBLIC)).await;
        assert!(saved.is_ok());
        for (method, origin) in [
            (Method::POST, "https://evil.example"),
            // A gate admits a GET as a read, which a save never takes.
            (Method::GET, PUBLIC),
        ] {
            let sent = headers(Some(&owner), origin);
            let refused = admit_save(&gate, &method, &sent).await.unwrap_err();
            assert_eq!(refused, Refusal::CrossOrigin, "{method} {origin}");
        }
    }

    /// The refusals a real gate gives a save: a login for another application, one signed by a
    /// key that is not the team's, and no login. A setup page answers each 401, and names the
    /// field it is about, if any. No login names none.
    #[tokio::test]
    async fn a_real_gates_refusal_is_said_for_the_field_it_is_about() {
        let team = access_fake::Team::start().await;
        let gate = admin_gate(&team, public());
        let other_app = login(&team, "family-application");
        let forged = team.forged(&team.login_claims(ADMIN_AUD, "owner@example.com"));
        let token = |error| Refusal::Cloudflare(VerifyError::Token(error));
        for (sent, refusal, field) in [
            (
                Some(other_app.as_str()),
                token(TokenError::Invalid(Check::Audience)),
                Some(GateField::AdminAudience),
            ),
            (
                Some(forged.as_str()),
                token(TokenError::Invalid(Check::Signature)),
                Some(GateField::TeamDomain),
            ),
            (None, Refusal::Cloudflare(VerifyError::NoToken), None),
        ] {
            let refused = admit_save(&gate, &Method::POST, &headers(sent, PUBLIC))
                .await
                .unwrap_err();
            assert_eq!(refused, refusal);
            let answered = Refused::<Column, &str>::Gate(refused).status();
            assert_eq!(answered, StatusCode::UNAUTHORIZED, "{refused:?}");
            assert_eq!(gate_said(refused, "herald").1, field, "{refused:?}");
        }
    }
}
