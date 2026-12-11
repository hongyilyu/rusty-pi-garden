//! The Leptos site: a page rendered behind a front carries the front's nonce, the bundle is
//! served `no-store` with every miss the one 404, and a start finds a missing bundle.

mod support;

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use access::{AdminGate, Auth};
use admin::{Covered, Csp, Front, MissingBundle, Site, mount};
use axum::Router;
use axum::http::header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, LOCATION, ORIGIN};
use axum::http::{Method, StatusCode};
use leptos::prelude::*;
use leptos_axum::{AxumRouteListing, generate_route_list};
use leptos_router::components::{Route, Router as LeptosRouter, Routes};
use leptos_router::path;
use support::{body_of, exchange, request};
use url::Url;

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

/// A site root of its own for `test`, under cargo's scratch folder for this crate's tests, with
/// `pkg/` holding `files`.
fn site_root(test: &str, files: &[(&str, &[u8])]) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = std::fs::remove_dir_all(&root);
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

#[tokio::test]
async fn a_page_behind_the_front_runs_the_context_and_names_the_policys_nonce() {
    let root = site_root("page", &BUNDLE);
    let site = site(&root);
    let app = behind_a_front(&site);
    let answer = exchange(&app, request(Method::GET, "/admin")).await;
    assert_eq!(answer.status(), StatusCode::OK);
    let policy = answer.headers()[CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .to_owned();
    let page = body_of(answer).await;
    assert!(page.contains("<p>hello</p>"), "{page}");
    assert!(page.contains("/admin/pkg/app.js"), "{page}");
    let nonce = page
        .split("nonce=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_else(|| panic!("no script carries a nonce: {page}"));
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

/// The site's router behind an admin front that admits every request from the app's origin, in
/// front of a public router that says it answered.
fn behind_a_front(site: &Site) -> Router {
    let gate = AdminGate::new(Auth::Skip, Url::parse("https://app.test").unwrap().origin());
    let front = Front::new(gate, router(site), Csp::HYDRATED, |_| {});
    let public = Router::new().fallback(|| async { (StatusCode::NOT_FOUND, "public") });
    mount(public, Covered::ADMIN, front)
}

fn post_from_the_app(path: &str) -> axum::extract::Request {
    let mut post = request(Method::POST, path);
    post.headers_mut()
        .insert(ORIGIN, "https://app.test".parse().unwrap());
    post
}

#[tokio::test]
async fn a_server_function_is_reached_only_under_the_covered_prefix() {
    let root = site_root("server-fns", &BUNDLE);
    let app = behind_a_front(&site(&root));
    let answer = exchange(&app, post_from_the_app("/admin/api/inside")).await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert_eq!(body_of(answer).await, "\"inside\"");
    let answer = exchange(&app, post_from_the_app("/api/outside")).await;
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
    let answer = exchange(&behind_a_front(&site(&root)), post_from_the_app("/admin")).await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
    assert!(!answer.headers().contains_key("allow"));
    assert_eq!(body_of(answer).await, "");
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

    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("no-site-at-all");
    let _ = std::fs::remove_dir_all(&root);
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
#[should_panic(expected = "a site's root is empty, or starts with / and does not end with one")]
fn a_root_with_a_trailing_slash_is_refused() {
    let _ = Site::new("app", Path::new("site"), "/admin/");
}
