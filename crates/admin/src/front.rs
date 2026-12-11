//! The gate in front of an app's gated pages: [`Front`] and [`mount`].

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use access::{AdminGate, Admission, Write};

use axum::Router;
use axum::body::{Body, HttpBody};
use axum::extract::{Request, State};
use axum::http::header::{
    ALLOW, CACHE_CONTROL, CONTENT_SECURITY_POLICY, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
    X_FRAME_OPTIONS,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::any_service;
use http_body_util::BodyExt;
use leptos::nonce::Nonce;
use tower::ServiceExt;

/// What decides whether a request reaches the router behind a [`Front`].
///
/// `admit` reads only the method and the headers, so it runs before any of the body is read.
pub trait Gate: Send + Sync + 'static {
    /// What an admitted request carries to the router behind the gate, as a request extension:
    /// who sent it, or the proof of a write a handler spends.
    type Pass: Clone + Send + Sync + 'static;
    /// Why a request was refused.
    type Refusal: Refused + Send + 'static;

    /// Admits a request with `method` and `headers`, or says why not.
    fn admit(
        &self,
        method: &Method,
        headers: &HeaderMap,
    ) -> impl Future<Output = Result<Self::Pass, Self::Refusal>> + Send;
}

/// A gate's refusal: the status the front answers with an empty body.
pub trait Refused {
    /// The answer's status: 401 for a login that does not verify, 403 for a write from another
    /// origin, 503 for a check the app could not make, as `access`'s refusals give them.
    fn status(&self) -> StatusCode;
}

impl Refused for access::Refusal {
    fn status(&self) -> StatusCode {
        access::Refusal::status(self)
    }
}

/// What an [`AdminGate`] admitted, as the request carries it to its handler: the one [`Write`]
/// of a write, which the first to take it spends, or none for a GET or a HEAD. A request
/// extension must be `Clone` and a `Write` is not, so every clone shares one cell.
#[derive(Debug, Clone)]
pub struct Grant(Arc<Mutex<Option<Write>>>);

impl Grant {
    /// The write's proof, once: `None` for a read, and after the first take.
    pub fn take(&self) -> Option<Write> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl Gate for AdminGate {
    type Pass = Grant;
    type Refusal = access::Refusal;

    async fn admit(&self, method: &Method, headers: &HeaderMap) -> Result<Grant, access::Refusal> {
        let write = match AdminGate::admit(self, method, headers).await? {
            Admission::Write(write) => Some(write),
            Admission::Read => None,
        };
        Ok(Grant(Arc::new(Mutex::new(write))))
    }
}

/// The paths a front answers, on the raw path, before any decoding: each prefix exactly, and
/// every path under it. `/admin` covers `/admin`, `/admin/`, and `/admin/setup`, and not
/// `/administrator`, `/admin.css`, `//admin`, `/Admin`, or `/admin%2F`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Covered(&'static [&'static str]);

impl Covered {
    /// `/admin` and every path under `/admin/`: the paths an admin application covers in
    /// Access with `admin` and `admin/*`.
    pub const ADMIN: Covered = Covered::new(&["/admin"]);

    /// The paths under `prefixes`. Each must start with `/` and not end with one, so a build
    /// that names `/admin/` or `admin` fails where it names it, in a `const`.
    pub const fn new(prefixes: &'static [&'static str]) -> Covered {
        let mut at = 0;
        while at < prefixes.len() {
            let prefix = prefixes[at].as_bytes();
            assert!(
                prefix.len() > 1 && prefix[0] == b'/' && prefix[prefix.len() - 1] != b'/',
                "a covered prefix starts with / and does not end with one"
            );
            at += 1;
        }
        Covered(prefixes)
    }

    /// Whether a front answers `path`, the request's raw path.
    pub fn covers(&self, path: &str) -> bool {
        self.0.iter().any(|prefix| {
            path.strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
    }
}

/// The five headers on every answer a front gives, beside its [`Csp`]: the refusals, the
/// misses, the bundle, and the server functions' answers included.
///
/// - `Cache-Control: no-store`: a page names the bundle by a file name that stays the same from
///   one release to the next, so no copy is kept anywhere, and a page is never paired with
///   another release's bundle.
/// - `Referrer-Policy: same-origin`, not `no-referrer`: under `no-referrer` a browser sends a
///   form post's `Origin` as `null` and no `Referer`, which `access`'s gates refuse for a write.
/// - `X-Frame-Options: DENY`, beside the CSP's `frame-ancestors 'none'`, for a browser that
///   reads only the older header.
pub const HEADERS: [(HeaderName, HeaderValue); 5] = [
    (CACHE_CONTROL, HeaderValue::from_static("no-store")),
    (X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
    (REFERRER_POLICY, HeaderValue::from_static("same-origin")),
    (
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    ),
    (X_FRAME_OPTIONS, HeaderValue::from_static("DENY")),
];

/// A page's Content Security Policy: what it may load, each from its own origin alone.
///
/// Every policy holds `default-src 'none'`, `base-uri 'none'`, `form-action 'self'`, and
/// `frame-ancestors 'none'`, which no switch removes. Each switch adds one kind of load, from
/// `'self'` only. No switch allows an inline style or script but the ones Leptos writes, which
/// carry the answer's nonce, so a page links its stylesheets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Csp {
    scripts: bool,
    styles: bool,
    fonts: bool,
    images: bool,
}

impl Csp {
    /// A page Leptos hydrates, with its stylesheets, fonts, and images: cameo's and herald's.
    pub const HYDRATED: Csp = Csp::none().scripts().styles().fonts().images();
    /// A page with no script, no style, no font, and no image, such as a plain form.
    pub const NO_SCRIPT: Csp = Csp::none();

    /// A policy that allows no load.
    pub const fn none() -> Csp {
        Csp {
            scripts: false,
            styles: false,
            fonts: false,
            images: false,
        }
    }

    /// Also the bundle and the scripts Leptos writes inline, by the answer's nonce, with
    /// `'wasm-unsafe-eval'` to compile the bundle's wasm, and the server functions it calls.
    pub const fn scripts(self) -> Csp {
        Csp {
            scripts: true,
            ..self
        }
    }

    /// Also stylesheets, linked from the page's own origin.
    pub const fn styles(self) -> Csp {
        Csp {
            styles: true,
            ..self
        }
    }

    /// Also fonts.
    pub const fn fonts(self) -> Csp {
        Csp {
            fonts: true,
            ..self
        }
    }

    /// Also images, such as the page's icon.
    pub const fn images(self) -> Csp {
        Csp {
            images: true,
            ..self
        }
    }

    /// The policy as a header value, naming `nonce` where it allows scripts. Its directives
    /// come in one order, so each of the apps' policies comes out as they wrote it.
    pub fn header(&self, nonce: &Nonce) -> HeaderValue {
        let mut policy = String::from("default-src 'none'");
        if self.scripts {
            policy.push_str(&format!(
                "; script-src 'self' 'nonce-{nonce}' 'wasm-unsafe-eval'"
            ));
        }
        for (on, directive) in [
            (self.styles, "; style-src 'self'"),
            (self.fonts, "; font-src 'self'"),
            (self.images, "; img-src 'self'"),
            (self.scripts, "; connect-src 'self'"),
        ] {
            if on {
                policy.push_str(directive);
            }
        }
        policy.push_str("; base-uri 'none'; form-action 'self'; frame-ancestors 'none'");
        HeaderValue::from_str(&policy)
            .expect("a nonce is URL-safe base64, so the policy is a header value")
    }
}

/// `answer` with [`HEADERS`] and `csp`, each in place of any header of its name. A 404 loses the
/// `Allow` header axum's method router adds to a path by a method its route does not take, so
/// every miss looks alike.
pub(crate) fn with_headers(mut answer: Response, csp: HeaderValue) -> Response {
    let missed = answer.status() == StatusCode::NOT_FOUND;
    let headers = answer.headers_mut();
    if missed {
        headers.remove(ALLOW);
    }
    for (name, value) in HEADERS {
        headers.insert(name, value);
    }
    headers.insert(CONTENT_SECURITY_POLICY, csp);
    answer
}

/// `answer` with its body read whole when its length is not known, as a page Leptos streams is
/// not, so the answer has a length. A body that fails part way is an empty 500, which the app
/// does not hear of: the router behind the front made the body, and its own errors are its own.
async fn whole(answer: Response) -> Response {
    if answer.body().size_hint().exact().is_some() {
        return answer;
    }
    let (parts, body) = answer.into_parts();
    match body.collect().await {
        Ok(read) => Response::from_parts(parts, Body::from(read.to_bytes())),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// A gate, the router behind it, the policy its answers carry, and what the app does with a
/// refusal.
///
/// A front answers a request in this order:
///
/// 1. The [`Gate`]. A refusal is an empty answer with its [`Refused::status`], after one call to
///    the callback the app gave, where the app writes its log line, since this crate writes none.
/// 2. The router behind the gate, with what the gate admitted ([`Gate::Pass`]) and a fresh
///    [`Nonce`] in the request's extensions. A HEAD reaches the router as a GET, so the answer's
///    length is its GET's, and the router that called the front drops the body. A body with no
///    known length, as a page Leptos streams has none, is read whole, so every answer has a
///    length.
///
/// Every answer, a refusal included, leaves with [`HEADERS`] and the [`Csp`] for its nonce. A
/// 404 loses the `Allow` header axum's method router adds to a path by a method its route does
/// not take, so every miss looks alike.
///
/// [`mount`] puts a front in front of every path [`Covered`] names. [`Front::router`] makes it
/// the answer to every request of a router of its own.
pub struct Front<G: Gate> {
    gate: G,
    router: Router,
    csp: Csp,
    refused: Refusing<G::Refusal>,
}

/// What a front calls with each refusal, before it answers.
type Refusing<R> = Box<dyn Fn(&R) + Send + Sync>;

impl<G: Gate> Front<G> {
    /// `router` behind `gate`, its answers under `csp`. `refused` is called once for each
    /// refusal, before its answer, as where the app writes its log line.
    pub fn new(
        gate: G,
        router: Router,
        csp: Csp,
        refused: impl Fn(&G::Refusal) + Send + Sync + 'static,
    ) -> Front<G> {
        Front {
            gate,
            router,
            csp,
            refused: Box::new(refused),
        }
    }

    /// `request` through the gate and then the router, in the order [`Front`] names.
    async fn answer(&self, mut request: Request) -> Response {
        let nonce = Nonce::new();
        let answer = match self.gate.admit(request.method(), request.headers()).await {
            Err(refusal) => {
                (self.refused)(&refusal);
                refusal.status().into_response()
            }
            Ok(pass) => {
                if request.method() == Method::HEAD {
                    *request.method_mut() = Method::GET;
                }
                let extensions = request.extensions_mut();
                extensions.insert(pass);
                extensions.insert(nonce.clone());
                match self.router.clone().oneshot(request).await {
                    Ok(answer) => whole(answer).await,
                    Err(never) => match never {},
                }
            }
        };
        with_headers(answer, self.csp.header(&nonce))
    }

    /// The front as a router of its own, which answers every request: for a router whose every
    /// path but a few is gated, as the fallback of the router that holds those few.
    pub fn router(self) -> Router {
        Router::new()
            .fallback(answer::<G>)
            .with_state(Arc::new(self))
    }
}

async fn answer<G: Gate>(State(front): State<Arc<Front<G>>>, request: Request) -> Response {
    front.answer(request).await
}

/// `public` with `front` in front of every path `covered` names: an outer router with no
/// routes, whose fallback hands each request to `public`, and whose one layer sends a covered
/// one to `front` instead, so the front sees every request before `public` picks a route.
/// `Router::fallback` wraps its handler in a method router, and the layer sits inside it, so
/// that router sets the length of every answer and drops a HEAD's body, the front's included.
pub fn mount<G: Gate>(public: Router, covered: Covered, front: Front<G>) -> Router {
    let mounted = Arc::new(Mounted { covered, front });
    Router::new()
        .fallback(any_service(public))
        .layer(from_fn_with_state(mounted, gated::<G>))
}

struct Mounted<G: Gate> {
    covered: Covered,
    front: Front<G>,
}

/// Every request: one `covered` names to the front, any other on to `next` untouched, with no
/// header read.
async fn gated<G: Gate>(
    State(mounted): State<Arc<Mounted<G>>>,
    request: Request,
    next: Next,
) -> Response {
    if mounted.covered.covers(request.uri().path()) {
        mounted.front.answer(request).await
    } else {
        next.run(request).await
    }
}
