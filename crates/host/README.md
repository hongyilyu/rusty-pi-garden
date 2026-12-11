# host

The app's side of reeve's hosting contract (reeve `docs/design.md`, section 1). cameo, notion-rss, inkback, herald, spotter and reeve's `testsvc` each keep a copy of this code today. This crate is one copy of it.

| Part | What it does |
|---|---|
| `Command::parse` | No arguments serves. Exactly `--version` prints the `Version` line. Anything else is the `Usage` line and exit 64. |
| `Exit` | The exit table reeve's unit reads: `Clean` 0, `Usage` 64, `DataErr` 65, `Config` 78, `Failure` 1. |
| `Version` | `<name> <version>[ (<sha>)]`, the line reeve's `names_version` accepts. Built in a `const`, so a malformed `GIT_SHA` fails the build. |
| `Journal`, `Priority` | The line writer with its `<N>` prefix. `test-support` adds `journal::capture`, and `ListenAt::socket`, for an app's tests. |
| `quiet_panics` | A panic hook that reads neither the message nor the location, and calls the app's line. |
| `Socket`, `Fallback`, `Refusal` | The one listening Unix stream socket systemd passes in `LISTEN_FDS`, or a debug build's port on 127.0.0.1. |
| `Signals`, `ready`, `Listener::serve`, `Serving::stop`, `Drain` | SIGTERM and SIGINT watched before READY=1, then serving on axum until the stop and its drain. |
| `Clock` | The wall clock an app injects. |

The app keeps what is its own: every line's text, its errors and where each sits in `Exit`, its config and its variables' names, its routers, its start order, and its workers. The crate writes no line of its own.

## Use

```toml
[dependencies]
host = { git = "https://github.com/hongyilyu/rusty-pi-garden", rev = "<commit>", optional = true }

[dev-dependencies]
host = { git = "https://github.com/hongyilyu/rusty-pi-garden", rev = "<commit>", features = ["test-support"] }
```

An app that builds its library twice, once with `ssr` and once with `hydrate`, adds `"dep:host"` to `ssr`. A crate that only places errors in `Exit`, such as herald-core, takes `default-features = false`.

```rust
const VERSION: host::Version =
    host::Version::new("herald", env!("CARGO_PKG_VERSION"), option_env!("GIT_SHA"));
const DRAIN: host::Drain = host::Drain::AtMost(Duration::from_secs(1));

pub fn run(args: impl IntoIterator<Item = OsString>) -> ExitCode {
    host::quiet_panics(logs::panicked);
    match host::Command::parse(args) {
        host::Command::Serve => {}
        host::Command::Version => {
            logs::version(VERSION);
            return host::Exit::Clean.into();
        }
        host::Command::Usage => {
            logs::usage(VERSION.usage());
            return host::Exit::Usage.into();
        }
    }
    match start() {
        Ok(()) => host::Exit::Clean.into(),
        Err(error) => {
            logs::fatal(&error);
            error.exit().into()
        }
    }
}

fn start() -> Result<(), StartError> {
    let config = Config::from_process()?;
    // Before the runtime starts any thread, since taking the socket unsets LISTEN_FDS.
    let socket = host::Socket::from_process(fallback(&config)).map_err(|refusal| {
        ConfigError::Invalid { name: host::LISTEN_FDS, reason: refusal.reason() }
    })?;
    let runtime = tokio::runtime::Runtime::new().map_err(StartError::Runtime)?;
    runtime.block_on(serve(config, socket))
}

async fn serve(config: Config, socket: host::Socket) -> Result<(), StartError> {
    let router = router(config).await?;
    let mut signals = host::Signals::install().map_err(StartError::Signal)?;
    let (listener, at) = socket.listen().await?;
    host::ready(&signals).map_err(StartError::Notify)?;
    logs::listening(&at, VERSION);
    let mut serving = listener.serve(router);
    tokio::select! {
        served = &mut serving => return served.map_err(StartError::Serve),
        () = signals.recv() => logs::shutting_down(),
    }
    serving.stop(DRAIN).await.map_err(StartError::Serve)
}
```

`tests/service.rs` is a whole service written this way, run as systemd runs one.

An app's lint of its release arms builds two shapes: the app without debug assertions on its own (`--config 'profile.dev.package.<app>.debug-assertions=false'`), which Decision 4 keeps building, and with `--config 'profile.dev.package.host.debug-assertions=false'` added, as a release builds both, so a call to `Fallback::loopback` outside the app's own `cfg(debug_assertions)` fails in the lint rather than in the release build.

## Decisions

Where the apps' copies disagreed, Claude Fable 5.2 ruled on what the crate does (2026-12-10). Each ruling and its reason:

1. **The drain is the app's choice.** `Drain::UntilDone` waits for every request, so a stalled one holds the stop until systemd's 90-second `TimeoutStopSec`. `Drain::AtMost(d)` cuts what is still open after `d`. cameo cut its 1 s drain on purpose (13df803), and notion-rss documents none, because a 1 s drain cuts a media stream or a call to Notion. herald, spotter, reeve and testsvc keep 1 s. A second SIGTERM or SIGINT during the stop is ignored, as it is in every copy: tokio keeps the handlers for the life of the process.
2. **Arguments are strict.** Anything but no arguments or exactly `--version` exits 64. herald, spotter, testsvc and inkback pin that in tests, and no test pins cameo's lenient form. The lenient form lets `cameo --verison` serve in a debug build. The usage line has no prefix in any mode, since it answers a person.
3. **A release build does not look at a debug-only variable.** The crate reads no variable but `LISTEN_FDS` and `LISTEN_PID`, and in `Journal::Command` `JOURNAL_STREAM`. An app's config owns `BIND_ADDR` and its kin. The garden recommends ignoring them in a release, as cameo, spotter and notion-rss do. A refusal needs a list that tracks the debug config, and it turns a stray variable into restarts until systemd's start limit.
4. **The TCP fallback is `cfg(debug_assertions)` inside the crate, and no public item or enum variant changes with it except `Fallback::loopback`.** cameo's and herald's CI lint builds the app without debug assertions and its dependencies with them. That build passes `Fallback::none()`, so it carries the crate's TCP code but never reaches it. A release of the crate has no TCP code, and an app that calls `Fallback::loopback` outside its own `cfg(debug_assertions)` fails to build in a release.
5. **Two journal modes.** `Journal::Service` always prefixes, and writes errors to stderr and the rest to stdout, as cameo, herald and spotter do. `Journal::Command` prefixes only when `JOURNAL_STREAM` is set, and writes everything to stderr, as reeve and testsvc do, since reeve also runs commands in a terminal. Both drop a line that cannot be written. The capture records the prefix in both.
6. **Four socket refusals, all exit 78.** No socket and no fallback, more than one, not a Unix stream socket, and not listening. The listening check stays although notion-rss cut it in #139. Without it, a socket unit with `Accept=yes` passes a socket the service takes, READY=1 goes out, and axum's accept fails every second forever. A failure after the take, or a debug build's bind, exits 1.
7. **Signals before READY=1, and their failure exits 1.** notion-rss installs SIGTERM lazily through `.expect`, after READY=1. If that panicked, the server would stop and exit 0, and `Restart=on-failure` would leave it down. `ready` takes the `Signals`, so a service cannot report ready before it watches for the stop.
8. **The app passes the panic line.** The garden's rule is that a crate writes no line of its own. cameo, herald and spotter pass their `logs::panicked`. notion-rss, reeve, testsvc and inkback keep Rust's hook.
9. **herald's `GIT_SHA` rule.** Empty reads as unset, and anything but 7 to 40 lowercase hex digits fails the build of the `const`. A `GIT_SHA=$(git rev-parse …)` whose git failed sets it empty, and notion-rss then prints `notion-rss X ()`, which reeve refuses.

Smaller rulings:

- `LoopbackPort::parse` returns `NotLoopbackPort::{NotLoopback, Port}`, and the app words the refusal, since its line names its variable and its default port.
- What counts as passed is listenfd's reading of `LISTEN_FDS` and `LISTEN_PID`.
- A panic that unwinds out of `main` exits 101, Rust's code, and systemd retries it.
- The drain bounds connections only. Dropping the app's runtime still waits for its `spawn_blocking` work.
- A message with a newline goes through unchanged, so its second line has no prefix.

## Check

```sh
cargo clippy -p host --all-targets --all-features -- -D warnings
cargo clippy -p host --all-targets --no-default-features -- -D warnings
cargo test -p host
cargo test -p host --release
cargo test -p host --config 'profile.dev.package.host.debug-assertions=false'
RUSTDOCFLAGS='-D warnings' cargo doc -p host --no-deps
RUSTDOCFLAGS='-D warnings' cargo doc -p host --no-deps --no-default-features
```

The release and `debug-assertions=false` runs check the crate without debug assertions, as a release builds it. The doc builds keep every doc link resolving with and without the default features.
