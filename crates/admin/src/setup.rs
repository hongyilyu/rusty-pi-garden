//! The first-run setup page's skeleton: what an app serves while its settings table has no row.
//!
//! [`router`] is the whole router then. Every request goes, on its raw path:
//!
//! | Request | To |
//! | --- | --- |
//! | any, once a save has built the serving router | that router |
//! | a path [`Covered`] names | the app's [`Page`], with [`crate::HEADERS`] and the page's CSP |
//! | anything else, `/healthz` included | the waiting router the app passes |
//!
//! A save that passes the app's checks builds the serving router through [`Serving::start`],
//! once: two saves at once build one router, and the second gets the first's. From then on
//! every request goes to that router, and the page answers none again.
//!
//! The pieces a save is made of are here too, in the order a save runs them:
//!
//! 1. [`read_form`]: at most [`MAX_FORM`] bytes.
//! 2. [`fields`]: each field exactly once, the first value kept, without the whitespace around
//!    it (`str::trim`, so a pasted no-break space goes, while U+200B and U+FEFF, which Unicode
//!    does not count as whitespace, reach the app's parse). `Content-Type` is not read: a body
//!    that is no urlencoded form sends no field once.
//! 3. The app's own parse of the values.
//! 4. [`sent_to`]: the origin of the request's one `Host`, which the parsed Public URL must equal.
//!    Another site's form can name its own origin as the Public URL and arrive with the owner's
//!    login, since Access's cookie is `SameSite=None`. It cannot set `Host`. A request with no
//!    `Host`, as an HTTP/2 request with only `:authority` has, has no origin, and is refused.
//! 5. [`admit_save`]: the gate built from the parsed values must admit the post as a write.
//!
//! A refusal before the save writes is a [`Refused`], whose [`Refused::status`] is the answer's,
//! and [`gate_said`] says the gate's refusal in words. The rest of the page, its fields, its
//! markup, and its log lines, are the app's.
//!
//! The setup page prefills only the Public URL, from `Host`, never a value read from the
//! unverified login: one filled from the login would always match it, and so undo the check
//! the gate makes of the form's team and audience.

use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

use access::cloudflare::{Check, TokenError, VerifyError};
use access::{AdminGate, Refusal, Write};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::header::HOST;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::Response;
use http_body_util::{BodyExt, Limited};
use tokio::sync::OnceCell;
use tower::ServiceExt;
use url::{Origin, Url};

use crate::front::{Covered, Csp, Gate, dressed};

/// An app's first-run setup page: what answers a covered request before a save.
pub trait Page: Send + Sync + 'static {
    /// The answer to `request`, a path the setup router's [`Covered`] names. A save that passes
    /// builds the serving router through `serving`.
    fn answer(&self, request: Request, serving: &Serving) -> impl Future<Output = Response> + Send;
}

/// Where a save puts the router that serves once the settings row exists. Nothing goes back.
pub struct Serving(OnceCell<Router>);

impl Serving {
    /// Builds the serving router with `build`, once. While one build runs, another save's waits
    /// for it: when it succeeds, the other save returns `Ok` and its own `build` never runs, and
    /// when it fails, the other save runs its own. A failed build leaves no router, so a save
    /// again tries again. It may leave the settings row written, so `build` must be one a save
    /// can run again: it inserts the row, or reads the one already there. A save whose build
    /// failed answers 503: it passed every check, and did not finish.
    pub async fn start<E, Build, Built>(&self, build: Build) -> Result<(), E>
    where
        Build: FnOnce() -> Built,
        Built: Future<Output = Result<Router, E>>,
    {
        self.0.get_or_try_init(build).await.map(|_| ())
    }
}

/// The router while the settings table has no row, as the module's table shows: `page` for each
/// path `covered` names, under `csp`, and `waiting` for every other path, until a save builds the
/// serving router. The page's request carries the nonce `csp` names, and a HEAD reaches it as
/// its GET, as behind a [`crate::Front`]. A setup page is a plain form, so `csp` is usually
/// [`Csp::NO_SCRIPT`], or `Csp::none().styles().images()` for one that links its stylesheet and
/// icon.
pub fn router<P: Page>(waiting: Router, covered: Covered, csp: Csp, page: P) -> Router {
    let setup = Arc::new(Setup {
        waiting,
        covered,
        csp,
        page,
        serving: Serving(OnceCell::new()),
    });
    // A router with no routes, whose fallback, a handler in a method router, takes every
    // request, so a HEAD's body is dropped, and an answer whose body has a known size, as a
    // page rendered to a string has, gets its length, as on a route.
    Router::new().fallback(dispatch::<P>).with_state(setup)
}

struct Setup<P> {
    waiting: Router,
    covered: Covered,
    csp: Csp,
    page: P,
    serving: Serving,
}

async fn dispatch<P: Page>(State(setup): State<Arc<Setup<P>>>, request: Request) -> Response {
    let router = match setup.serving.0.get() {
        Some(serving) => serving,
        None if setup.covered.covers(request.uri().path()) => {
            let page = &setup.page;
            let serving = &setup.serving;
            return dressed(request, setup.csp, |request| page.answer(request, serving)).await;
        }
        None => &setup.waiting,
    };
    let Ok(answer) = router.clone().oneshot(request).await;
    answer
}

/// The most of a form [`read_form`] reads, in bytes. A real setup form is a few hundred bytes
/// encoded.
pub const MAX_FORM: usize = 4 * 1024;

/// A form post's body, or `None` when it is over [`MAX_FORM`] or cut short.
pub async fn read_form(body: Body) -> Option<Bytes> {
    let read = Limited::new(body, MAX_FORM).collect().await.ok()?;
    Some(read.to_bytes())
}

/// One field of an app's forms, such as a column of its settings row.
pub trait Field: Copy + Eq + 'static {
    /// Every field, each once.
    const ALL: &'static [Self];

    /// The field's name in the form.
    fn name(self) -> &'static str;
}

/// What a form holds, by field: each value without the whitespace around it, or empty for a
/// field it lacks.
pub struct Typed<F: Field> {
    values: Vec<String>,
    field: PhantomData<F>,
}

impl<F: Field> Default for Typed<F> {
    fn default() -> Typed<F> {
        Typed {
            values: vec![String::new(); F::ALL.len()],
            field: PhantomData,
        }
    }
}

impl<F: Field> Typed<F> {
    /// `field`'s value.
    pub fn get(&self, field: F) -> &str {
        &self.values[at(field)]
    }

    /// `field`'s value, `value` without the whitespace around it.
    pub fn set(&mut self, field: F, value: &str) {
        self.values[at(field)] = value.trim().to_owned();
    }
}

fn at<F: Field>(field: F) -> usize {
    F::ALL
        .iter()
        .position(|each| *each == field)
        .expect("`Field::ALL` lists every field")
}

/// `body` as `application/x-www-form-urlencoded`: the first value of each of `read`, and the
/// first of them, in `read`'s order, that the form does not send exactly once, if any. A field
/// of another name is skipped.
pub fn fields<F: Field>(body: &[u8], read: &[F]) -> (Typed<F>, Option<F>) {
    let mut typed = Typed::default();
    let mut sent = vec![0_usize; F::ALL.len()];
    for (name, value) in url::form_urlencoded::parse(body) {
        let Some(&field) = read.iter().find(|field| field.name() == name) else {
            continue;
        };
        sent[at(field)] += 1;
        if sent[at(field)] == 1 {
            typed.set(field, &value);
        }
    }
    let wrong = read.iter().copied().find(|field| sent[at(*field)] != 1);
    (typed, wrong)
}

/// The request's one `name` header, or `None` for none or more than one.
pub fn one<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<&'a HeaderValue> {
    let mut sent = headers.get_all(name).iter();
    match (sent.next(), sent.next()) {
        (Some(one), None) => Some(one),
        _ => None,
    }
}

/// `https://{Host}`, the origin the request was sent to, when its one `Host` is a bare host and
/// port: through the tunnel, the hostname the browser asked for. `None` for no `Host`, two, or
/// one that holds anything but ASCII letters, digits, `.`, `-`, `:`, `[` and `]`, the bytes a host
/// and a port are written in. The `Host` is read as sent, before the URL parse, which would turn
/// `h.test/`, `@h.test`, `h.te<TAB>st`, `h.test ` and `h%2Etest` into `https://h.test`.
pub fn sent_to(headers: &HeaderMap) -> Option<Origin> {
    let host = one(headers, &HOST)?.to_str().ok()?;
    let authority = |byte: u8| byte.is_ascii_alphanumeric() || b".-:[]".contains(&byte);
    if host.is_empty() || !host.bytes().all(authority) {
        return None;
    }
    Some(Url::parse(&format!("https://{host}")).ok()?.origin())
}

/// The post's admission by `gate`, the gate built from the form: its write, or why not. A POST
/// that a gate admitted as a read would not have been checked for its origin, so it is refused as
/// a write from elsewhere, as [`crate::Grant::take`] refuses one.
pub async fn admit_save(
    gate: &AdminGate,
    method: &Method,
    headers: &HeaderMap,
) -> Result<Write, Refusal> {
    Gate::admit(gate, method, headers).await?.take()
}

/// Why a save was refused before it wrote anything: `F` names the app's fields, and `E` is its
/// settings parse's error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused<F, E> {
    /// A body over [`MAX_FORM`], or one cut short.
    Unreadable,
    /// The form does not send this field exactly once.
    Field(F),
    /// A value the settings' parse refuses.
    Invalid(E),
    /// A Public URL other than `https://{Host}`, the address the request was sent to.
    Elsewhere,
    /// The gate built from the form refused the request.
    Gate(Refusal),
}

impl<F, E> Refused<F, E> {
    /// 400 for the form's own fault, 403 for a Public URL that is not where the page was sent,
    /// and the gate's own status for its refusals, as behind the front: 403 for another origin,
    /// 401 for the login, 503 for the keys.
    pub fn status(&self) -> StatusCode {
        match self {
            Refused::Unreadable | Refused::Field(_) | Refused::Invalid(_) => {
                StatusCode::BAD_REQUEST
            }
            Refused::Elsewhere => StatusCode::FORBIDDEN,
            Refused::Gate(refusal) => refusal.status(),
        }
    }
}

/// What a setup page says for [`Refused::Elsewhere`], which is about the Public URL.
pub const ELSEWHERE: &str = "The Public URL is not the address this page is open at. Open the \
                             page at the Public URL, or correct it.";

/// The field of the setup form a gate's refusal is about, for the page to mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateField {
    /// The Access team domain.
    TeamDomain,
    /// The admin application's audience tag.
    AdminAudience,
}

/// What a setup page says for `refusal`, a refusal of the gate built from the form, in plain
/// words with what to do about it, and the field it is about. `app` is the app's name, as the
/// sentences say it.
///
/// Every variant of [`Refusal`] and [`VerifyError`] is named, so a new one fails this crate's
/// build until it has a sentence. A new `TokenError` or `Check` variant does not: it is said as
/// a login that did not verify.
pub fn gate_said(refusal: Refusal, app: &str) -> (String, Option<GateField>) {
    let (said, field): (&str, _) = match refusal {
        // The Host check passed first, so the Public URL is the address the page was sent to.
        // The browser said the form came from another page, or from none.
        Refusal::CrossOrigin => (
            "Your browser did not send the form from the Public URL. Open this page at the \
             Public URL, load it again, then save.",
            None,
        ),
        Refusal::Cloudflare(VerifyError::NoToken) => (
            "Access sent no login with the form, so the admin application does not cover \
             /admin/setup. Add the paths admin and admin/* to it, then load the page again.",
            None,
        ),
        Refusal::Cloudflare(VerifyError::Token(
            TokenError::UnknownKey | TokenError::Invalid(Check::Issuer | Check::Signature),
        )) => (
            "Your login is not from that team. Check the Access team domain.",
            Some(GateField::TeamDomain),
        ),
        Refusal::Cloudflare(VerifyError::Token(TokenError::Invalid(Check::Audience))) => (
            "Your login is for another application. Check the Admin application audience.",
            Some(GateField::AdminAudience),
        ),
        Refusal::Cloudflare(VerifyError::Token(TokenError::Invalid(Check::Expired))) => (
            "Your login has expired. Load the page again to sign in again, then save.",
            None,
        ),
        Refusal::Cloudflare(VerifyError::Token(_)) => (
            "Your login did not verify. Load the page again, then save.",
            None,
        ),
        Refusal::Cloudflare(VerifyError::Keys(_)) => {
            return (
                format!("{app} could not fetch that team's keys. Check the Access team domain."),
                Some(GateField::TeamDomain),
            );
        }
    };
    (said.to_owned(), field)
}
