//! The front: what reaches the gate, what a refusal and an admission answer, and the headers
//! every covered answer leaves with. Gates are `access`'s own where they can be, and a stub
//! where a test needs a gate of an app's shape.

mod support;

use std::sync::{Arc, Mutex};

use access::{AdminGate, Auth, Refusal, cloudflare};
use admin::{Covered, Csp, Front, Gate, Grant, HEADERS, Refused, mount};
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{ALLOW, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, HOST, ORIGIN};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::routing::{any, get};
use leptos::nonce::Nonce;
use support::{assert_gated, body_of, exchange, request};
use url::Url;

fn origin() -> url::Origin {
    Url::parse("https://app.test").unwrap().origin()
}

/// An admin gate whose team is unreachable: a request with no token is refused before any key
/// fetch, so it never reaches the network.
fn locked() -> AdminGate {
    let team = cloudflare::Team::new(&Url::parse("https://127.0.0.1:1/").unwrap(), |_| {
        panic!("no fetch")
    })
    .unwrap();
    AdminGate::new(Auth::Cloudflare(team.login("admin")), origin())
}

/// An admin gate that admits every read, and every write from the app's origin.
fn open() -> AdminGate {
    AdminGate::new(Auth::Skip, origin())
}

/// A public router that answers every path it has with where the answer came from.
fn public() -> Router {
    Router::new()
        .route("/admin/shadowed", get(|| async { "public" }))
        .route("/healthz", any(|| async { "public" }))
        .fallback(|| async { (StatusCode::NOT_FOUND, "public 404") })
}

/// The router behind the gate: says it was reached.
fn behind() -> Router {
    Router::new().fallback(|| async { "admin" })
}

fn front<G: Gate>(gate: G, router: Router) -> Front<G> {
    Front::new(gate, router, Csp::HYDRATED, |_| {})
}

fn assert_gated_headers(answer: &axum::response::Response) {
    for (name, value) in HEADERS {
        assert_eq!(answer.headers().get(&name), Some(&value), "{name}");
    }
    assert!(answer.headers().contains_key(CONTENT_SECURITY_POLICY));
}

#[test]
fn only_each_prefix_and_paths_under_it_are_covered() {
    for path in [
        "/admin",
        "/admin/",
        "/admin/setup",
        "/admin/api/snapshot",
        "/admin/pkg/app.wasm",
        "/admin//",
    ] {
        assert!(
            Covered::ADMIN.covers(path),
            "{path:?} was left to the public router"
        );
    }
    for path in [
        "",
        "/",
        "/admin.css",
        "/administrator",
        "/admin%2F",
        "/admin%2Fsetup",
        "//admin",
        "//admin/setup",
        "/Admin",
        "/ADMIN/",
        "/api/admin/setup",
        "/healthz",
    ] {
        assert!(!Covered::ADMIN.covers(path), "{path:?} was taken");
    }
    const BOTH: Covered = Covered::new(&["/admin", "/api"]);
    for path in ["/admin", "/admin/x", "/api", "/api/preview"] {
        assert!(BOTH.covers(path), "{path:?}");
    }
    for path in ["/apis", "/api.json", "/feeds/1"] {
        assert!(!BOTH.covers(path), "{path:?}");
    }
}

#[test]
fn a_prefix_without_a_leading_slash_with_a_trailing_one_or_alone_is_refused() {
    const REFUSED: [&[&str]; 4] = [&["/admin/"], &["admin"], &["/"], &[""]];
    for prefix in REFUSED {
        let refused = std::panic::catch_unwind(|| Covered::new(prefix));
        let message = *refused.unwrap_err().downcast::<&str>().unwrap();
        assert_eq!(
            message, "a covered prefix starts with / and does not end with one",
            "{prefix:?}"
        );
    }
}

#[tokio::test]
async fn a_covered_path_reaches_the_front_before_the_public_router_picks_a_route() {
    let app = mount(public(), Covered::ADMIN, front(open(), behind()));
    for path in ["/admin", "/admin/shadowed", "/admin/anything"] {
        let answer = exchange(&app, request(Method::GET, path)).await;
        assert_eq!(answer.status(), StatusCode::OK, "{path}");
        assert_gated_headers(&answer);
        assert_eq!(body_of(answer).await, "admin", "{path}");
    }
}

#[tokio::test]
async fn an_uncovered_path_reaches_the_public_router_untouched() {
    let app = mount(public(), Covered::ADMIN, front(locked(), behind()));
    for (path, status) in [
        ("/healthz", StatusCode::OK),
        ("/administrator", StatusCode::NOT_FOUND),
        ("/", StatusCode::NOT_FOUND),
    ] {
        // reeve's probe: a Host of localhost, and no login.
        let mut sent = request(Method::POST, path);
        sent.headers_mut()
            .insert(HOST, "localhost".parse().unwrap());
        let answer = exchange(&app, sent).await;
        assert_eq!(answer.status(), status, "{path}");
        assert!(
            !answer.headers().contains_key(CONTENT_SECURITY_POLICY),
            "{path} carried the front's headers"
        );
        assert!(body_of(answer).await.starts_with("public"), "{path}");
    }
}

#[tokio::test]
async fn a_refusal_is_its_status_empty_with_the_headers_and_one_call_back() {
    let refused = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&refused);
    let front = Front::new(
        locked(),
        behind(),
        Csp::HYDRATED,
        move |refusal: &Refusal| {
            seen.lock().unwrap().push(*refusal);
        },
    );
    let app = mount(public(), Covered::ADMIN, front);
    let mut cross = request(Method::POST, "/admin/clients");
    cross
        .headers_mut()
        .insert(ORIGIN, "https://evil.example".parse().unwrap());
    for (sent, status) in [
        (request(Method::GET, "/admin"), StatusCode::UNAUTHORIZED),
        (cross, StatusCode::FORBIDDEN),
    ] {
        let answer = exchange(&app, sent).await;
        assert_eq!(answer.status(), status);
        assert_gated_headers(&answer);
        assert_eq!(body_of(answer).await, "");
    }
    assert_eq!(
        *refused.lock().unwrap(),
        [
            Refusal::Cloudflare(cloudflare::VerifyError::NoToken),
            Refusal::CrossOrigin
        ]
    );
}

#[tokio::test]
async fn an_admitted_request_carries_its_pass_and_the_nonce_its_policy_names() {
    let router = Router::new().fallback(|request: Request| async move {
        let nonce = request.extensions().get::<Nonce>().unwrap().to_string();
        let grant = request.extensions().get::<Grant>().unwrap();
        let wrote = grant.take().is_some();
        let again = grant.take().is_some();
        format!("{nonce} {wrote} {again}")
    });
    let app = mount(public(), Covered::ADMIN, front(open(), router));
    let mut write = request(Method::POST, "/admin/clients");
    write
        .headers_mut()
        .insert(ORIGIN, "https://app.test".parse().unwrap());
    for (sent, wrote) in [(request(Method::GET, "/admin"), false), (write, true)] {
        let answer = exchange(&app, sent).await;
        let policy = answer.headers()[CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .to_owned();
        let said = body_of(answer).await;
        let (nonce, rest) = said.split_once(' ').unwrap();
        assert!(
            policy.contains(&format!("'nonce-{nonce}'")),
            "{policy} does not name {nonce}"
        );
        assert_eq!(rest, format!("{wrote} false"));
    }
}

#[tokio::test]
async fn each_answer_has_its_own_nonce() {
    let app = mount(public(), Covered::ADMIN, front(open(), behind()));
    let first = exchange(&app, request(Method::GET, "/admin")).await;
    let second = exchange(&app, request(Method::GET, "/admin")).await;
    assert_ne!(
        first.headers()[CONTENT_SECURITY_POLICY],
        second.headers()[CONTENT_SECURITY_POLICY]
    );
}

#[tokio::test]
async fn a_streamed_answer_is_read_whole_and_given_a_length() {
    let streamed = Router::new().fallback(|| async {
        let chunks = futures_chunks(["<html>", "<body>", "</body></html>"]);
        Body::from_stream(chunks)
    });
    let app = mount(public(), Covered::ADMIN, front(open(), streamed));
    let answer = exchange(&app, request(Method::GET, "/admin")).await;
    assert_eq!(answer.headers()[CONTENT_LENGTH], "26");
    assert_eq!(body_of(answer).await, "<html><body></body></html>");
}

fn futures_chunks(
    chunks: [&'static str; 3],
) -> impl futures_util::Stream<Item = Result<&'static str, std::io::Error>> {
    futures_util::stream::iter(chunks.map(Ok))
}

#[tokio::test]
async fn a_head_of_a_streamed_page_has_its_gets_length_and_no_body() {
    let streamed = Router::new().fallback(|| async {
        Body::from_stream(futures_chunks(["<html>", "<body>", "</body></html>"]))
    });
    let app = mount(public(), Covered::ADMIN, front(open(), streamed));
    let answer = exchange(&app, request(Method::HEAD, "/admin")).await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert_gated_headers(&answer);
    assert_eq!(answer.headers()[CONTENT_LENGTH], "26");
    assert_eq!(body_of(answer).await, "");
}

#[tokio::test]
async fn a_covered_miss_by_a_wrong_method_carries_no_allow() {
    let router = Router::new()
        .route("/admin", get(|| async { "page" }))
        .method_not_allowed_fallback(|| async { StatusCode::NOT_FOUND });
    let app = mount(public(), Covered::ADMIN, front(open(), router));
    let mut post = request(Method::POST, "/admin");
    post.headers_mut()
        .insert(ORIGIN, "https://app.test".parse().unwrap());
    let answer = exchange(&app, post).await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
    assert!(!answer.headers().contains_key(ALLOW), "{answer:?}");
    assert_gated_headers(&answer);
}

/// Each switch adds its directive, in one order, so the apps' policies come out as they wrote
/// them: cameo's and herald's, spotter's family pages', and spotter's admin pages'.
#[test]
fn each_policy_is_the_one_its_app_wrote() {
    let nonce = Nonce::from_value("N0nce");
    for (csp, written) in [
        (
            Csp::HYDRATED,
            "default-src 'none'; script-src 'self' 'nonce-N0nce' 'wasm-unsafe-eval'; \
             style-src 'self'; font-src 'self'; img-src 'self'; connect-src 'self'; \
             base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
        ),
        (
            Csp::none().scripts().styles(),
            "default-src 'none'; script-src 'self' 'nonce-N0nce' 'wasm-unsafe-eval'; \
             style-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'self'; \
             frame-ancestors 'none'",
        ),
        (
            Csp::NO_SCRIPT,
            "default-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
        ),
        (
            Csp::none().styles().images(),
            "default-src 'none'; style-src 'self'; img-src 'self'; base-uri 'none'; \
             form-action 'self'; frame-ancestors 'none'",
        ),
    ] {
        assert_eq!(csp.header(&nonce), written);
    }
}

#[tokio::test]
async fn a_page_with_no_script_gets_the_policy_that_allows_none() {
    let front = Front::new(open(), behind(), Csp::NO_SCRIPT, |_| {});
    let app = mount(public(), Covered::ADMIN, front);
    let answer = exchange(&app, request(Method::GET, "/admin")).await;
    assert_gated(&answer, &Csp::NO_SCRIPT.header(&Nonce::new()));
}

/// A gate of an app's own shape, as spotter's family gate is: it names who signed in, and a
/// lookup that fails is 503, not the caller's fault.
struct Family;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Member(&'static str);

enum NotAdmitted {
    Refused(Refusal),
    Store,
}

impl Refused for NotAdmitted {
    fn status(&self) -> StatusCode {
        match self {
            NotAdmitted::Refused(refusal) => refusal.status(),
            NotAdmitted::Store => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

impl Gate for Family {
    type Pass = Member;
    type Refusal = NotAdmitted;

    async fn admit(&self, _: &Method, headers: &HeaderMap) -> Result<Member, NotAdmitted> {
        match headers.get("x-who").map(|who| who.as_bytes()) {
            Some(b"mom") => Ok(Member("mom")),
            Some(b"down") => Err(NotAdmitted::Store),
            _ => Err(NotAdmitted::Refused(Refusal::CrossOrigin)),
        }
    }
}

/// spotter's shape: the admin front in front of a public router whose fallback is the family
/// front, so every path but `/healthz` and `/admin` passes the family gate.
#[tokio::test]
async fn two_gates_split_the_paths_and_healthz_passes_neither() {
    let family_router = Router::new().fallback(|request: Request| async move {
        request.extensions().get::<Member>().unwrap().0
    });
    let public = Router::new()
        .route("/healthz", any(|| async { "ok" }))
        .fallback_service(front(Family, family_router).router());
    let app = mount(public, Covered::ADMIN, front(locked(), behind()));
    let who = |path: &str, who: &'static str| {
        let mut sent = request(Method::GET, path);
        sent.headers_mut().insert("x-who", who.parse().unwrap());
        sent.headers_mut()
            .insert(HOST, "localhost".parse().unwrap());
        sent
    };
    for (sent, status, said) in [
        (who("/shares", "mom"), StatusCode::OK, "mom"),
        (who("/shares", "down"), StatusCode::SERVICE_UNAVAILABLE, ""),
        (who("/shares", "stranger"), StatusCode::FORBIDDEN, ""),
        (who("/admin", "mom"), StatusCode::UNAUTHORIZED, ""),
        (who("/healthz", "stranger"), StatusCode::OK, "ok"),
    ] {
        let path = sent.uri().path().to_owned();
        let answer = exchange(&app, sent).await;
        assert_eq!(answer.status(), status, "{path}");
        assert_eq!(body_of(answer).await, said, "{path}");
    }
}
