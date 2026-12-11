# admin

The axum and Leptos glue around an app's gate. cameo, herald, and spotter each kept a copy of it. It has three parts:

- The front (`Front`, `mount`). The gate runs before the public router picks a route, and every answer it gives carries five headers and a Content Security Policy with a fresh nonce.
- The site (`Site`). A Leptos site behind a front: its pages and server functions run with the front's nonce, its bundle is `no-store`, and every miss is the one 404.
- The first-run setup skeleton (`setup::router`). It routes the setup page until a save builds the serving router, and holds the pieces a save reads the form with.

The crate is server-only. An app adds it under its `ssr` feature. Like `access`, it writes no log line. A gate's refusal reaches the app through a callback, and a missing bundle or a refused setup save is a typed value the app logs and answers.

## The front

`mount(public, Covered::ADMIN, front)` is an outer router with no routes. Its fallback sends every covered path to `front`, and every other path to `public` untouched, before `public` picks a route. So a route `public` gains later cannot answer under `/admin`.

A `Front` answers in this order:

1. The gate's `admit`. A refusal is an empty answer with the status `Gate::status` gives it, after one call to the app's callback, where the app writes its log line.
2. The router behind the gate. The request carries what the gate admitted (`Gate::Pass`) and a fresh `Nonce` as extensions. A HEAD reaches the router as a GET, so the answer has its GET's length, and the router that called the front drops the body. A body with no known length, as a page Leptos streams has none, is read whole. An answer that names its length, as a bundle file does, streams.

Every answer, a refusal included, leaves with `HEADERS` and the front's `Csp`. A 404 loses axum's `Allow` header, so every miss looks alike.

`Gate` is a trait: `admit(&self, &Method, &HeaderMap)` returns what the front inserts, or a refusal, and `Gate::status(&refusal)` is the refusal's answer. The crate implements it for `access::AdminGate`, whose pass is a `Grant`: the one `access::Write` of a write, which the first `take()` spends. A `take()` with no write, as a read's grant has, is `Refusal::CrossOrigin`. An app implements `Gate` for a gate of its own, such as spotter's `FamilyGate` over `PersonGate`, whose pass names who signed in and whose refusal answers 503 when its database fails.

`Front::router()` turns a front into a router that answers every request. spotter's family front is the fallback of the router that holds `/healthz`:

```rust
let public = Router::new()
    .route("/healthz", any(health))
    .fallback_service(family.router());
let app = admin::mount(public, admin::Covered::ADMIN, admin);
```

## The site

```rust
static PAGES: LazyLock<Vec<AxumRouteListing>> = LazyLock::new(|| generate_route_list(App));

let site = admin::Site::new(env!("LEPTOS_OUTPUT_NAME"), site_root, "/admin");
site.check()?; // at start, before READY=1
let router = site.router(routes, &PAGES, move || provide_context(state.clone()), shell);
```

- The app passes `env!("LEPTOS_OUTPUT_NAME")`, because cargo-leptos sets it when it builds the app, not this crate.
- The route list is a `&'static` slice, so the app generates it once per process. Leptos generates the list by rendering the app with resource loads suppressed through a process-wide flag. A page that renders while a list is generated elsewhere waits for ever.
- `shell` renders the document and puts `site.scripts()` in its `<head>`. The scripts load the bundle from under the site's root and carry the answer's nonce.
- The bundle is `<root>/pkg/<name>.js` and `.wasm`. Its answers are `no-store`, set by the bundle service itself. A file it lacks, or a method other than GET or HEAD, gets the one 404, not ServeDir's own 404 or 405.
- `<root>/` sends any method to `<root>` with a 308.
- `Site::check()` passes when `pkg/<name>.js` and `pkg/<name>.wasm` are each a non-empty regular file. Otherwise its `MissingBundle` names the file and the absolute folder it looked in. The router does not call it. The app decides whether a missing bundle stops a start.

A site answers a page or a server function only behind a front. `leptos_axum` registers every server function in the binary on the router that calls `Site::router`, and the context closure panics on a request that carries no front's nonce. Call `Site::router` once, on the router behind the gate, and never register Leptos routes on a public router. A server function whose prefix the front does not cover is then unreachable: the public router answers its path.

## The setup skeleton

`setup::router(waiting, Covered::ADMIN, csp, page)` is the whole router while the settings table has no row:

| Request | To |
| --- | --- |
| any, once a save has built the serving router | that router |
| a covered path | the app's `Page`, with `HEADERS` and `csp` |
| anything else, `/healthz` included | `waiting` |

A save that passes the app's checks calls `serving.start(|| async { ... })`. One build runs at a time. When it succeeds, every later save returns `Ok` without building. When it fails, no router is kept, and the next save builds again. A failed build may leave the settings row written, so the build inserts the row or reads the one already there. It writes the app's own log lines. The page gets the nonce its CSP names, and a HEAD as its GET, as behind a front. A setup page is a plain form, so its policy is `Csp::NO_SCRIPT`, or `Csp::none().styles().images()` for a page that links its stylesheet and icon.

The pieces of a save, in the order it runs them:

1. `read_form(body)`: at most `MAX_FORM`, 4 KiB.
2. `fields(body, &[...])`: each field exactly once, the first value kept, trimmed with `str::trim`. It names the first field not sent exactly once. The app's columns implement `Field`.
3. The app's own parse of the values.
4. `sent_to(headers)`: the `url::Origin` of `https://{Host}`, when the request has exactly one `Host` and it is a bare host and port. A `Host` that holds anything but ASCII letters, digits, `.`, `-`, `:`, `[` and `]` is refused as sent, before the URL parse, which would turn `h.test/`, `@h.test`, or a `Host` with a tab in it into `https://h.test`. The parsed Public URL must equal the origin.
5. `admit_save(&gate, method, headers)`: the gate built from the form must admit the post as a write.

`Refused<F, E>` is a refusal before the save writes, and `Refused::status()` is its answer's status. A save that passed every check and did not finish answers 503, which is the app's to say. `gate_said(refusal, app)` says a gate's refusal in words, with the `GateField` it is about. `ELSEWHERE` is the sentence for a Public URL that is not `https://{Host}`. The page's markup, its other sentences, and its log lines stay the app's.

## Depend on it

```toml
admin = { git = "https://github.com/hongyilyu/rusty-pi-garden", rev = "<commit>", optional = true }
```

The crate requires leptos 0.8.23 or later on the 0.8 line. One lock serves an app's server and its bundle, so adopting `admin` moves both to 0.8.23. An app locked at 0.8.20 runs:

```sh
cargo update -p leptos --precise 0.8.23
cargo update -p server_fn_macro_default --precise 0.8.6
```

The second update is needed because leptos 0.8.23 brings `server_fn_macro` 0.8.12, on syn 3, and `server_fn_macro_default` 0.8.5 still builds against syn 2.

The crate takes `access` types, so an app moves from access-gate to the garden's `access` at the same commit. `access-gate = { package = "access", git = ..., rev = ... }` keeps every `access_gate::` path. An app with a module of its own named `admin`, as cameo, herald, and spotter have, writes `::admin::` wherever that module is in scope.

## Decisions

The apps' copies disagreed in places, or left a behavior unspecified. Claude Fable 5.2 decided each such case. The rulings and their reasons follow.

- **The setup save swaps the router in place.** cameo, herald, and spotter build the serving router inside the save, so the 303 lands on the same process. The crate owns that dispatch. notion-rss restarts after a save on purpose (its commit 31577a1, `deploy/host-contract.md`), and its notify and exit belong to its `main` and its host contract. A restarting app never calls `Serving::start`, so the crate supports both.
- **leptos 0.8.23 is the floor, as a caret requirement.** leptos_axum 0.8.10 asks only for 0.8.20, so without this floor cameo, spotter, and notion-rss keep the Suspense lost wakeup herald pinned 0.8.23 to fix (leptos issues 4673 and 4851), which left about one Status page in ten unanswered.
- **The form and `Host` are read strictly.** herald and spotter refuse a field sent zero times or twice and a request with two `Host` headers. They are the documented, tested copies, and no app documents cameo's lenient reading. `str::trim` removes Unicode whitespace, such as a pasted no-break space. U+200B and U+FEFF are not whitespace, so they reach the app's parse, which refuses them. `Content-Type` is not read: a body that is not a urlencoded form sends no field once, and gets 400.
- **The CSP is four switches, with no free text and no inline style.** Each switch adds one load from `'self'`: scripts (with the nonce, `'wasm-unsafe-eval'`, and `connect-src`), styles, fonts, and images. The fixed directives `default-src 'none'`, `base-uri 'none'`, `form-action 'self'`, and `frame-ancestors 'none'` cannot be dropped. `Csp::HYDRATED` is cameo's and herald's policy, `Csp::none().scripts().styles()` is spotter's family pages', and `Csp::NO_SCRIPT` is spotter's admin pages'. Each comes out byte for byte as the app wrote it. A setup page, a plain form, takes `Csp::NO_SCRIPT`, or `Csp::none().styles().images()` when it links its stylesheet and icon. notion-rss inlines its sheet, so it links its sheets before it adopts a front, or keeps its own middleware.
- **`Referrer-Policy` is `same-origin`, fixed.** Under `no-referrer` a browser sends a form post's `Origin` as `null` and no `Referer`, and `access` refuses such a write. `same-origin` sends nothing to another origin either. reeve's `no-referrer` rests on a different check, and reeve sits behind no gate.
- **Covered paths are a list of prefixes.** Each prefix covers itself and every path under it, on the raw path. A const check refuses a prefix without a leading `/`, with a trailing `/`, or `/` alone. notion-rss would use `Covered::new(&["/admin", "/api"])`, which also gates the exact path `/api`, where no route lives. The crate does nothing at request time about a server function outside the covered set. Behind the front such a function is unreachable, and herald and spotter already pin their prefixes in tests.
- **Every answer through a front and from a bundle is `no-store`.** The bundle's file names stay the same from one release to the next, and a rollback serves older files under them. `no-cache` is not enough, because ServeDir revalidates by `Last-Modified` alone. The bundle service sets `no-store` itself, so a site served with no front, as reeve's bundle is today, still has it. An app that wants versioned files kept for good serves them from its public router.
- **`/healthz` is not this crate's.** It is the app's, and later the `host` crate's. This crate never reads or answers a path its covered set does not name, in serving mode and in setup mode alike. Tests send reeve's probe, `GET /healthz` with `Host: localhost` and no login, through `mount`, a front's fallback, and the setup router before and after a save.
- **A setup refusal has the status it would have behind the front.** The answer is 400 for the form's fault, 403 for a Public URL that is not `https://{Host}`, the gate's own status for its refusals (403, 401, or 503), and 503 for a save that passed and did not finish. herald answered 400 for every refusal, which blames the client for a keys outage.
- **`gate_said` speaks cameo's sentences.** The app's name is a parameter, and the sentences say "application". The cross-origin sentence is new, because the gate checks the origin after the `Host` check has passed, so the Public URL is right. The sentence names the Public URL and marks no field. A refusal names at most one field, the team domain or the admin audience.
- **A missing nonce panics, and so would an invalid CSP value.** A nonce is URL-safe base64, so the policy is always a header value. A request with no nonce reached a site around its front, and it gets neither a page nor a server function. cameo's and spotter's `if let` would have served it.
- **The front always carries the write.** `access` makes `Write` so that an app can require one for every write it runs. A front that dropped the admission, as cameo's and herald's did, would take that from every app.
- **A HEAD has its GET's length.** RFC 9110 requires it, and the front costs a full render per HEAD, which only an admitted operator can send. cameo had accepted a length of 0.
- **The setup form is never prefilled from the unverified login.** The save's gate checks the login against the form's team and audience to catch a typo. Values filled from that same login always match it. Only the Public URL is prefilled, from `Host`.
- **`Mode` stays the app's.** Its one behavior writes the app's log line, and the app knows its mode from whether it read a row.
- **A write with no proof is refused as cross-origin.** A `Grant` whose `take()` finds no write, and a setup POST that a gate admits as a read, are `Refusal::CrossOrigin`, not a panic. A gate never admits a POST as a read today.
- **A save cancelled mid-build is accepted.** The row may be written with no router built. The cell stays empty, and a save again builds from the row that is there.
- **The public 404 is the public router's.** Its `Cache-Control` differs per app, and this crate does not set it. A covered answer carries `HEADERS`, and a site's own misses are empty. A 404 page that a Leptos route renders keeps its body, as spotter's family pages need theirs.
