//! The Leptos site: a page rendered behind a front carries the front's nonce, a page reached
//! around a front is refused, the bundle is served `no-store` with every miss the one 404, and
//! a start finds a missing bundle.

mod support;

use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use admin::{Covered, Csp, Front, MissingBundle, Site, mount};
use axum::Router;
use axum::http::header::{CACHE_CONTROL, CONTENT_LENGTH, LOCATION};
use axum::http::{Method, StatusCode};
use leptos::prelude::*;
use leptos_axum::{AxumRouteListing, generate_route_list};
use leptos_router::components::{Route, Router as LeptosRouter, Routes};
use leptos_router::path;
use support::{Open, assert_gated, body_of, exchange, from_the_app, request};

/// What the app's context hands its pages.
#[derive(Clone)]
struct Greeting(&'static str);

#[component]
fn App() -> impl IntoView {
    view! {
        <LeptosRouter>
            <Routes fallback=|| "no such page">
                <Route path=path!("/admin") view=Home />
            </Routes>
        </LeptosRouter>
    }
}

#[component]
fn Home() -> impl IntoView {
    let greeting = use_context::<Greeting>().map_or("none", |greeting| greeting.0);
    view! { <p>{greeting}</p> }
}

/// A server function under the covered `/admin`, as cameo's and herald's are.
#[server(prefix = "/admin/api", endpoint = "inside")]
async fn inside() -> Result<String, ServerFnError> {
    Ok("inside".to_owned())
}

/// A server function at a path the front does not cover.
#[server(prefix = "/api", endpoint = "outside")]
async fn outside() -> Result<String, ServerFnError> {
    Ok("outside".to_owned())
}

static PAGES: LazyLock<Vec<AxumRouteListing>> = LazyLock::new(|| generate_route_list(App));

fn shell(site: &Site) -> impl IntoView + use<> {
    view! {
        <!DOCTYPE html>
        <html lang="en">
            <head>{site.scripts()}</head>
            <body>
                <App />
            </body>
        </html>
    }
}

/// A folder for one test under cargo's scratch folder for this crate's tests, removed when it is
/// dropped, a failing test's included. A debug and a release run share that scratch folder, as do
/// two runs at once, so each process takes a folder of its own.
struct Scratch(PathBuf);

impl Scratch {
    /// The folder for `test`, not made yet.
    fn new(test: &str) -> Scratch {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let scratch = Scratch(path.join(format!("{test}-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&scratch.0);
        scratch
    }
}

impl Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A site root of its own for `test`, a [`Scratch`] with `pkg/` holding `files`.
fn site_root(test: &str, files: &[(&str, &[u8])]) -> Scratch {
    let root = Scratch::new(test);
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    for (name, bytes) in files {
        std::fs::write(root.join("pkg").join(name), bytes).unwrap();
    }
    root
}

const BUNDLE: [(&str, &[u8]); 2] = [("app.js", b"export default 1;"), ("app.wasm", b"\0asm")];

fn site(root: &Path) -> Site {
    Site::new("app", root, "/admin")
}

fn router(site: &Site) -> Router {
    site.router(
        Router::new(),
        &PAGES,
        || provide_context(Greeting("hello")),
        shell,
    )
}

/// The site's router behind a front that admits every request, in front of a public router that
/// says it answered.
fn behind_a_front(site: &Site) -> Router {
    let front = Front::new(Open, router(site), Csp::HYDRATED, |_| {});
    let public = Router::new().fallback(|| async { (StatusCode::NOT_FOUND, "public") });
    mount(public, Covered::ADMIN, front)
}

/// The value of the first `nonce` attribute in `page`.
fn first_nonce(page: &str) -> &str {
    page.split("nonce=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_else(|| panic!("no script carries a nonce: {page}"))
}

#[tokio::test]
async fn a_page_behind_the_front_runs_the_context_and_names_the_policys_nonce() {
    let root = site_root("page", &BUNDLE);
    let app = behind_a_front(&site(&root));
    let answer = exchange(&app, request(Method::GET, "/admin")).await;
    assert_eq!(answer.status(), StatusCode::OK);
    let policy = assert_gated(&answer);
    let page = body_of(answer).await;
    assert!(page.contains("<p>hello</p>"), "{page}");
    assert!(page.contains("/admin/pkg/app.js"), "{page}");
    let nonce = first_nonce(&page);
    assert!(
        policy.contains(&format!("'nonce-{nonce}'")),
        "{policy} does not name {nonce}"
    );
    let named: Vec<_> = page.split("nonce=\"").skip(1).collect();
    assert!(
        named
            .iter()
            .all(|rest| rest.starts_with(&format!("{nonce}\""))),
        "a script carries another nonce: {page}"
    );
}

#[tokio::test]
async fn a_head_of_a_page_has_its_gets_length_and_no_body() {
    let root = site_root("page-head", &BUNDLE);
    let app = behind_a_front(&site(&root));
    let got = exchange(&app, request(Method::GET, "/admin")).await;
    let length = got.headers()[CONTENT_LENGTH].clone();
    let head = exchange(&app, request(Method::HEAD, "/admin")).await;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(head.headers()[CONTENT_LENGTH], length);
    assert_eq!(body_of(head).await, "");
}

#[tokio::test]
async fn a_page_or_server_function_reached_around_a_front_is_refused() {
    let root = site_root("no-front", &BUNDLE);
    let app = router(&site(&root));
    for sent in [
        request(Method::GET, "/admin"),
        from_the_app(Method::POST, "/admin/api/inside"),
    ] {
        let path = sent.uri().path().to_owned();
        let app = app.clone();
        let answered = tokio::spawn(async move { exchange(&app, sent).await }).await;
        assert!(answered.unwrap_err().is_panic(), "{path} was answered");
    }
}

#[tokio::test]
async fn a_server_function_is_reached_only_under_the_covered_prefix() {
    let root = site_root("server-fns", &BUNDLE);
    let app = behind_a_front(&site(&root));
    let answer = exchange(&app, from_the_app(Method::POST, "/admin/api/inside")).await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert_eq!(body_of(answer).await, "\"inside\"");
    let answer = exchange(&app, from_the_app(Method::POST, "/api/outside")).await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_of(answer).await, "public");
}

#[tokio::test]
async fn the_root_with_a_trailing_slash_goes_to_the_root_by_any_method() {
    let root = site_root("slash", &BUNDLE);
    let app = router(&site(&root));
    for method in [Method::GET, Method::POST, Method::DELETE] {
        let answer = exchange(&app, request(method.clone(), "/admin/")).await;
        assert_eq!(answer.status(), StatusCode::PERMANENT_REDIRECT, "{method}");
        assert_eq!(answer.headers()[LOCATION], "/admin", "{method}");
    }
}

#[tokio::test]
async fn the_bundle_is_no_store_and_every_miss_is_the_one_404() {
    let root = site_root("bundle", &BUNDLE);
    let app = router(&site(&root));
    let answer = exchange(&app, request(Method::GET, "/admin/pkg/app.js")).await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert_eq!(answer.headers()[CACHE_CONTROL], "no-store");
    assert_eq!(body_of(answer).await, "export default 1;");
    for (method, path) in [
        (Method::GET, "/admin/pkg/other.js"),
        (Method::GET, "/admin/pkg/"),
        (Method::POST, "/admin/pkg/app.js"),
        (Method::DELETE, "/admin/pkg/app.wasm"),
        (Method::GET, "/admin/nothing"),
    ] {
        let answer = exchange(&app, request(method.clone(), path)).await;
        assert_eq!(answer.status(), StatusCode::NOT_FOUND, "{method} {path}");
        assert!(!answer.headers().contains_key("allow"), "{method} {path}");
        assert_eq!(body_of(answer).await, "", "{method} {path}");
    }
    // A page's path by a method its route does not take, behind a front: the one 404, with no
    // `Allow`, as every miss.
    let answer = exchange(
        &behind_a_front(&site(&root)),
        from_the_app(Method::POST, "/admin"),
    )
    .await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
    assert!(!answer.headers().contains_key("allow"));
    assert_eq!(body_of(answer).await, "");
}

/// spotter's family site: at the top, behind a front that answers every request.
#[tokio::test]
async fn a_site_at_the_top_serves_its_bundle_under_pkg() {
    let root = site_root("top", &BUNDLE);
    let site = Site::new("app", &root, "");
    let app = Front::new(Open, router(&site), Csp::HYDRATED, |_| {}).router();
    let answer = exchange(&app, request(Method::GET, "/pkg/app.js")).await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert_eq!(answer.headers()[CACHE_CONTROL], "no-store");
    let page = body_of(exchange(&app, request(Method::GET, "/admin")).await).await;
    assert!(page.contains("\"/pkg/app.js\""), "{page}");
    assert!(!page.contains("/admin/pkg/"), "{page}");
    // A site at the top has no `<root>/` to send to its root.
    let top = exchange(&app, request(Method::GET, "/")).await;
    assert_eq!(top.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_of(top).await, "");
}

#[tokio::test]
async fn the_router_serves_without_checking_the_bundle() {
    let root = site_root("no-bundle", &[]);
    let app = router(&site(&root));
    let answer = exchange(&app, request(Method::GET, "/admin/pkg/app.js")).await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
}

#[test]
fn a_site_with_its_whole_bundle_passes_the_check() {
    let root = site_root("whole", &BUNDLE);
    assert_eq!(site(&root).check(), Ok(()));
}

#[test]
fn a_missing_empty_or_odd_bundle_file_is_named_with_the_folder() {
    let root = site_root("no-wasm", &BUNDLE[..1]);
    let missing = site(&root).check().unwrap_err();
    assert_eq!(missing.file, "app.wasm");
    assert_eq!(missing.folder, root.join("pkg"));
    let said = missing.to_string();
    assert!(said.contains("app.wasm"), "{said}");
    assert!(
        said.contains(&root.join("pkg").display().to_string()),
        "{said}"
    );

    let root = site_root("empty-js", &[("app.js", b""), BUNDLE[1]]);
    let empty = site(&root).check().unwrap_err();
    assert_eq!(empty.file, "app.js");

    let root = site_root("folder-js", &BUNDLE[1..]);
    std::fs::create_dir(root.join("pkg/app.js")).unwrap();
    assert_eq!(
        site(&root)
            .check()
            .map_err(|MissingBundle { file, .. }| file),
        Err("app.js".to_owned())
    );

    let root = Scratch::new("no-site-at-all");
    assert_eq!(site(&root).check().unwrap_err().file, "app.js");

    // A relative site root, as `site` beside the binary is, is named against the working
    // directory.
    let relative = Site::new("app", Path::new("no-such-site"), "/admin")
        .check()
        .unwrap_err();
    assert_eq!(
        relative.folder,
        std::env::current_dir().unwrap().join("no-such-site/pkg")
    );
}

#[test]
#[should_panic(expected = "root")]
fn a_root_with_a_trailing_slash_is_refused() {
    let _ = Site::new("app", Path::new("site"), "/admin/");
}
