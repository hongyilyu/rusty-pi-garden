//! The front: what reaches the gate, what a refusal and an admission answer, and the headers
//! every covered answer leaves with. Gates are `access`'s own where a test needs a real
//! refusal or a real write, and [`Open`] or a gate of an app's shape elsewhere.

mod support;

use std::sync::{Arc, Mutex};

use access::{AdminGate, Auth, Refusal, cloudflare};
use admin::{Covered, Csp, Front, Gate, mount};
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{ALLOW, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, HOST, ORIGIN};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::routing::{any, get};
use leptos::nonce::Nonce;
use support::{Admitted, NO_SCRIPT, Open, app, assert_gated, body_of, exchange, probe, request};
use url::Url;

/// An admin gate whose team is unreachable: a request with no token is refused before any key
/// fetch, so it never reaches the network.
fn locked() -> AdminGate {
    let team = cloudflare::Team::new(&Url::parse("https://127.0.0.1:1/").unwrap(), |_| {
        panic!("no fetch")
    })
    .unwrap();
    AdminGate::new(Auth::Cloudflare(team.login("admin")), app())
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

/// A body sent in parts, as Leptos streams a page, with no length known ahead.
fn streamed(parts: [&'static str; 3]) -> Body {
    Body::from_stream(futures_util::stream::iter(
        parts.map(Ok::<_, std::io::Error>),
    ))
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
fn no_prefix_or_one_that_is_not_a_path_under_the_top_is_refused() {
    const REFUSED: [&[&str]; 5] = [&[], &["/admin/"], &["admin"], &["/"], &[""]];
    for prefixes in REFUSED {
        let refused = std::panic::catch_unwind(|| Covered::new(prefixes));
        let payload = refused.unwrap_err();
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or(payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or_default();
        assert!(message.contains("prefix"), "{prefixes:?}: {message}");
    }
}

#[tokio::test]
async fn a_covered_path_reaches_the_front_before_the_public_router_picks_a_route() {
    let app = mount(public(), Covered::ADMIN, front(Open, behind()));
    for path in ["/admin", "/admin/shadowed", "/admin/anything"] {
        let answer = exchange(&app, request(Method::GET, path)).await;
        assert_eq!(answer.status(), StatusCode::OK, "{path}");
        assert_gated(&answer);
        assert_eq!(body_of(answer).await, "admin", "{path}");
    }
}

#[tokio::test]
async fn an_uncovered_path_reaches_the_public_router_untouched() {
    let app = mount(public(), Covered::ADMIN, front(locked(), behind()));
    for method in [Method::GET, Method::POST] {
        let answer = exchange(&app, probe(method.clone())).await;
        assert_eq!(answer.status(), StatusCode::OK, "{method}");
        assert!(!answer.headers().contains_key(CONTENT_SECURITY_POLICY));
        assert_eq!(body_of(answer).await, "public", "{method}");
    }
    for path in ["/administrator", "/"] {
        let mut sent = request(Method::POST, path);
        sent.headers_mut()
            .insert(HOST, HeaderValue::from_static("localhost"));
        let answer = exchange(&app, sent).await;
        assert_eq!(answer.status(), StatusCode::NOT_FOUND, "{path}");
        assert!(!answer.headers().contains_key(CONTENT_SECURITY_POLICY));
        assert_eq!(body_of(answer).await, "public 404", "{path}");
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
        assert_gated(&answer);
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
        let pass = request.extensions().get::<Admitted>().cloned();
        assert_eq!(pass, Some(Admitted));
        request.extensions().get::<Nonce>().unwrap().to_string()
    });
    let app = mount(public(), Covered::ADMIN, front(Open, router));
    let answer = exchange(&app, request(Method::GET, "/admin")).await;
    let policy = assert_gated(&answer);
    let nonce = body_of(answer).await;
    assert!(
        policy.contains(&format!("'nonce-{nonce}'")),
        "{policy} does not name {nonce}"
    );
}

/// A real login to the admin application, from a fake team. Only a debug build of `access`
/// fetches the fake team's keys.
#[cfg(debug_assertions)]
#[tokio::test]
async fn an_admin_gates_write_carries_one_write_and_a_read_none() {
    use admin::Grant;
    use support::from_the_app;
    use support::team::{ADMIN_AUD, admin_gate, login, with_login};
    let team = access_fake::Team::start().await;
    let gate = admin_gate(&team, app());
    let owner = login(&team, ADMIN_AUD);
    let router = Router::new().fallback(|request: Request| async move {
        let grant = request.extensions().get::<Grant>().unwrap();
        let wrote = grant.take().is_ok();
        // A second take finds the proof spent.
        assert_eq!(grant.take().unwrap_err(), Refusal::CrossOrigin);
        if wrote { "wrote" } else { "read" }
    });
    let app = mount(public(), Covered::ADMIN, front(gate, router));
    for (sent, said) in [
        (from_the_app(Method::POST, "/admin/clients"), "wrote"),
        (request(Method::GET, "/admin"), "read"),
    ] {
        let answer = exchange(&app, with_login(sent, &owner)).await;
        assert_eq!(answer.status(), StatusCode::OK);
        assert_eq!(body_of(answer).await, said);
    }
}

#[tokio::test]
async fn each_answer_has_its_own_nonce() {
    let app = mount(public(), Covered::ADMIN, front(Open, behind()));
    let first = exchange(&app, request(Method::GET, "/admin")).await;
    let second = exchange(&app, request(Method::GET, "/admin")).await;
    assert_ne!(assert_gated(&first), assert_gated(&second));
}

#[tokio::test]
async fn a_streamed_answer_is_read_whole_and_given_a_length() {
    let router =
        Router::new().fallback(|| async { streamed(["<html>", "<body>", "</body></html>"]) });
    let app = mount(public(), Covered::ADMIN, front(Open, router));
    let answer = exchange(&app, request(Method::GET, "/admin")).await;
    assert_eq!(answer.headers()[CONTENT_LENGTH], "26");
    assert_eq!(body_of(answer).await, "<html><body></body></html>");
}

#[tokio::test]
async fn an_answer_that_names_its_length_is_left_to_stream() {
    // A body that fails after its first part: read whole, it would be an empty 500.
    let router = Router::new().fallback(|| async {
        let failing =
            futures_util::stream::iter([Ok("part"), Err(std::io::Error::other("cut short"))]);
        ([(CONTENT_LENGTH, "8")], Body::from_stream(failing))
    });
    let app = mount(public(), Covered::ADMIN, front(Open, router));
    let answer = exchange(&app, request(Method::GET, "/admin/pkg/app.wasm")).await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert_gated(&answer);
}

#[tokio::test]
async fn a_streamed_body_that_fails_part_way_is_an_empty_500() {
    let router = Router::new().fallback(|| async {
        Body::from_stream(futures_util::stream::iter([
            Ok("<html>"),
            Err(std::io::Error::other("cut short")),
        ]))
    });
    let app = mount(public(), Covered::ADMIN, front(Open, router));
    let answer = exchange(&app, request(Method::GET, "/admin")).await;
    assert_eq!(answer.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_gated(&answer);
    assert_eq!(body_of(answer).await, "");
}

#[tokio::test]
async fn a_head_of_a_streamed_page_has_its_gets_length_and_no_body() {
    let router =
        Router::new().fallback(|| async { streamed(["<html>", "<body>", "</body></html>"]) });
    // Through `mount`, and through a front that is the fallback of a router holding /healthz.
    let mounted = mount(public(), Covered::ADMIN, front(Open, router.clone()));
    let fallback = Router::new()
        .route("/healthz", any(|| async { "ok" }))
        .fallback_service(front(Open, router).router());
    for app in [mounted, fallback] {
        let answer = exchange(&app, request(Method::HEAD, "/admin")).await;
        assert_eq!(answer.status(), StatusCode::OK);
        assert_gated(&answer);
        assert_eq!(answer.headers()[CONTENT_LENGTH], "26");
        assert_eq!(body_of(answer).await, "");
    }
}

#[tokio::test]
async fn a_covered_miss_by_a_wrong_method_carries_no_allow_and_a_405_keeps_it() {
    let router = Router::new()
        .route("/admin", get(|| async { "page" }))
        .route(
            "/admin/old",
            any(|| async { (StatusCode::METHOD_NOT_ALLOWED, [(ALLOW, "GET")]) }),
        )
        .method_not_allowed_fallback(|| async { StatusCode::NOT_FOUND });
    let app = mount(public(), Covered::ADMIN, front(Open, router));
    let answer = exchange(&app, request(Method::POST, "/admin")).await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
    assert!(!answer.headers().contains_key(ALLOW), "{answer:?}");
    assert_gated(&answer);
    let answer = exchange(&app, request(Method::POST, "/admin/old")).await;
    assert_eq!(answer.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(answer.headers()[ALLOW], "GET");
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
        (Csp::NO_SCRIPT, NO_SCRIPT),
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
async fn a_front_sends_its_own_policy() {
    let front = Front::new(Open, behind(), Csp::NO_SCRIPT, |_| {});
    let app = mount(public(), Covered::ADMIN, front);
    let answer = exchange(&app, request(Method::GET, "/admin")).await;
    assert_eq!(assert_gated(&answer), NO_SCRIPT);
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

    fn status(refusal: &NotAdmitted) -> StatusCode {
        match refusal {
            NotAdmitted::Refused(refusal) => refusal.status(),
            NotAdmitted::Store => StatusCode::SERVICE_UNAVAILABLE,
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
        sent
    };
    for (sent, status, said) in [
        (who("/shares", "mom"), StatusCode::OK, "mom"),
        (who("/shares", "down"), StatusCode::SERVICE_UNAVAILABLE, ""),
        (who("/shares", "stranger"), StatusCode::FORBIDDEN, ""),
        (who("/admin", "mom"), StatusCode::UNAUTHORIZED, ""),
        (probe(Method::GET), StatusCode::OK, "ok"),
    ] {
        let path = sent.uri().path().to_owned();
        let answer = exchange(&app, sent).await;
        assert_eq!(answer.status(), status, "{path}");
        assert_eq!(body_of(answer).await, said, "{path}");
    }
}
