//! The Leptos site behind a front: [`Site`].

use std::path::{Path, PathBuf};

use axum::Router;
use axum::handler::HandlerWithoutStateExt;
use axum::http::header::CACHE_CONTROL;
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode};
use axum::response::Redirect;
use axum::routing::any;
use leptos::nonce::Nonce;
use leptos::prelude::*;
use leptos_axum::{AxumRouteListing, LeptosRoutes};
use tower_http::services::ServeDir;
use tower_http::set_header::SetResponseHeader;

/// The site root's folder for the bundle, and the path under the site's root it is served at.
const PKG: &str = "pkg";

/// A Leptos site: its pages, their server functions, and the bundle that hydrates them, served
/// under one root, behind a [`crate::Front`].
///
/// A site answers a page or a server function only behind a front. Each runs with the front's
/// [`Nonce`] in place of the one Leptos makes, so the scripts a page carries name the nonce its
/// CSP allows, and a request that reached the site around a front panics. `leptos_axum` registers
/// every server function in the binary on the router that calls it, so an app calls
/// [`Site::router`] once, on the router behind its gate, and never registers Leptos routes on a
/// public router. A server function whose prefix the front does not cover is then unreachable,
/// not open: the public router answers its path.
///
/// The route list is a `&'static` slice, so an app generates it once per process, in a `static`
/// `LazyLock`. Leptos generates the list by rendering the app with resource loads suppressed
/// through a process-wide flag, so a page that renders while a list is being generated
/// elsewhere would wait for ever on a resource that never loads. Generated once, before the
/// first router exists to render with, it leaves no such window, however many routers a
/// process builds.
///
/// Every answer from the bundle is `no-store`, and every answer through a front is too, with no
/// opt-out. An app that wants files kept for good, under versioned paths, serves them from its
/// public router.
#[derive(Debug, Clone)]
pub struct Site {
    options: LeptosOptions,
    /// The folder whose `pkg/` holds the bundle, as the app gave it. `options` keeps it as text.
    site_root: PathBuf,
    root: &'static str,
}

impl Site {
    /// The site whose bundle `output_name` names in `site_root`'s `pkg/`, served under `root`.
    ///
    /// - `output_name` is the app's `env!("LEPTOS_OUTPUT_NAME")`, which cargo-leptos sets when
    ///   it builds the app, so the app reads it, not this crate.
    /// - `root` is `""` for a site at the top, or a path such as `/admin` with no trailing
    ///   slash, where an app's gated pages live, so the bundle is behind the same gate.
    ///
    /// # Panics
    ///
    /// When `root` is not `""` and does not start with `/`, or ends with one.
    pub fn new(output_name: &'static str, site_root: &Path, root: &'static str) -> Site {
        assert!(
            root.is_empty() || crate::front::rooted(root),
            "a site's root is empty, or starts with / and does not end with one"
        );
        let options = LeptosOptions::builder()
            .output_name(output_name)
            .site_root(site_root.to_string_lossy().into_owned())
            .site_pkg_dir(PKG)
            .build();
        Site {
            options,
            site_root: site_root.to_path_buf(),
            root,
        }
    }

    /// The scripts that load the bundle and hydrate the page, for the `<head>` of the app's
    /// shell, each with the answer's nonce, under the site's root.
    pub fn scripts(&self) -> impl IntoView + use<> {
        view! { <HydrationScripts options=self.options.clone() root=self.root /> }
    }

    /// Whether the site root holds the bundle: `pkg/<name>.js` and `pkg/<name>.wasm`, each a
    /// non-empty regular file. An app checks it at start, before it serves, so a release unpacked
    /// without its site, or with a bundle cut short, stops rather than report ready and serve
    /// pages that never hydrate. [`Site::router`] does not check it.
    pub fn check(&self) -> Result<(), MissingBundle> {
        let folder = self.site_root.join(PKG);
        for extension in ["js", "wasm"] {
            let file = format!("{}.{extension}", self.options.output_name);
            match std::fs::metadata(folder.join(&file)) {
                Ok(meta) if meta.is_file() && meta.len() > 0 => {}
                _ => {
                    let folder = std::path::absolute(&folder).unwrap_or(folder);
                    return Err(MissingBundle { folder, file });
                }
            }
        }
        Ok(())
    }

    /// One router of:
    ///
    /// - `routes`, the app's own, such as its assets;
    /// - `<root>/`, which goes to `<root>` by any method, a 308, when the root is not the top;
    /// - the bundle, `<root>/pkg/<name>.js` and `.wasm`, from the site root's `pkg/`, marked
    ///   `no-store` by the bundle service itself, so it holds whether or not a front adds
    ///   [`crate::HEADERS`]; a file it does not have, or a method other than GET or HEAD, gets
    ///   the one 404, not ServeDir's own 404 or 405;
    /// - the pages in `pages` and every server function in the binary, each run with `context`,
    ///   which provides what they read, and the front's nonce;
    /// - the one 404, empty, for any other path, or a path by a method its route does not take.
    ///
    /// `shell` renders the document each page is rendered into, with [`Site::scripts`] in its
    /// `<head>`.
    pub fn router<View>(
        &self,
        routes: Router<LeptosOptions>,
        pages: &'static [AxumRouteListing],
        context: impl Fn() + Clone + Send + Sync + 'static,
        shell: impl Fn(&Site) -> View + Clone + Send + Sync + 'static,
    ) -> Router
    where
        View: IntoView + 'static,
    {
        let files = ServeDir::new(self.site_root.join(PKG))
            .append_index_html_on_directories(false)
            .call_fallback_on_method_not_allowed(true)
            .fallback(not_found.into_service());
        let bundle = SetResponseHeader::overriding(
            files,
            CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        );
        let site = self.clone();
        let mut routes = routes.nest_service(&format!("{}/{PKG}", self.root), bundle);
        if !self.root.is_empty() {
            let root = self.root;
            routes = routes.route(
                &format!("{root}/"),
                any(move || async move { Redirect::permanent(root) }),
            );
        }
        routes
            .leptos_routes_with_context(
                &self.options,
                pages.to_vec(),
                move || {
                    context();
                    swap_nonce();
                },
                move || shell(&site),
            )
            .fallback(not_found)
            .method_not_allowed_fallback(not_found)
            .with_state(self.options.clone())
    }
}

/// The front's nonce, from the request's extensions, in place of the one Leptos made, so the
/// page's scripts carry the one its CSP names.
///
/// # Panics
///
/// When the request carries no nonce, as one that reached the site around its [`crate::Front`]
/// does, so it gets neither a page nor a server function.
fn swap_nonce() {
    let nonce = use_context::<Parts>()
        .and_then(|request| request.extensions.get::<Nonce>().cloned())
        .expect("a front puts a nonce on every request it lets through to a site");
    provide_context(nonce);
}

/// The one 404 behind a front: empty. The front adds its headers.
async fn not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

/// The site root lacks its bundle: `folder` holds no `file` that is a non-empty regular file.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{} holds no {file}, a non-empty file of the site's bundle", folder.display())]
pub struct MissingBundle {
    /// The folder looked in, made absolute against the working directory.
    pub folder: PathBuf,
    /// The bundle's file it lacks, such as `cameo.wasm`.
    pub file: String,
}
