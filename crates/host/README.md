# host

The app's side of reeve's hosting contract (reeve `docs/design.md`, section 1). cameo, notion-rss, inkback, herald, spotter, reeve and reeve's `testsvc` each keep a copy of this code today. This crate is one copy of it.

| Part | What it does |
|---|---|
| `Args::parse` | The arguments of a binary with no subcommands. No arguments serves. Exactly `--version` prints the `Version` line. Anything else is the `Usage` line and exit 64. |
| `Exit` | The exit table reeve's unit reads: `Clean` 0, `Usage` 64, `DataErr` 65, `Config` 78, `Failure` 1. |
| `Version` | `<name> <version>[ (<sha>)]`, the line reeve's `names_version` accepts. Built in a `const`, so a malformed `GIT_SHA` fails the build. |
| `Journal`, `Priority` | The line writer with its `<N>` prefix. `test-support` adds `journal::capture`, and `ListenAt::socket`, for an app's tests. |
| `quiet_panics` | A panic hook that reads neither the message nor the location, and calls the app's line. |
| `Socket`, `Fallback`, `Refusal` | The one listening Unix stream socket systemd passes in `LISTEN_FDS`, or a debug build's port on 127.0.0.1. |
| `Signals`, `ready`, `Socket::serve`, `Serving::stop`, `Drain` | SIGTERM and SIGINT watched before READY=1, then serving on axum until the stop and its drain. |
| `Clock` | The wall clock an app injects. |

The app keeps what is its own: every line's text, its errors and where each sits in `Exit`, its config and its variables' names, its routers, its start order, and its workers. The crate writes no line of its own.

## Use

```toml
[dependencies]
host = { git = "https://github.com/hongyilyu/rusty-pi-garden", rev = "<commit>" }

[dev-dependencies]
host = { git = "https://github.com/hongyilyu/rusty-pi-garden", rev = "<commit>", features = ["test-support"] }
```

An app whose library builds twice, once with `ssr` and once with `hydrate`, marks the dependency `optional = true` and adds `"dep:host"` to `ssr`. Any other app takes it as a plain dependency, as above. A crate that serves nothing and only places errors in `Exit` takes `default-features = false`, and adds `features = ["clock"]` if it uses `Clock`, as herald-core does. An app that serves but has no `Clock`, as inkback and testsvc do, takes `default-features = false, features = ["serve"]`, so it does not build jiff.

```rust
const VERSION: host::Version =
    host::Version::new("herald", env!("CARGO_PKG_VERSION"), option_env!("GIT_SHA"));
const DRAIN: host::Drain = host::Drain::AtMost(Duration::from_secs(1));

pub fn run(args: impl IntoIterator<Item = OsString>) -> ExitCode {
    host::quiet_panics(logs::panicked);
    match host::Args::parse(args) {
        host::Args::Serve => {}
        host::Args::Version => {
            logs::version(VERSION);
            return host::Exit::Clean.into();
        }
        host::Args::Usage => {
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
    let (mut serving, at) = socket.serve(router).await?;
    host::ready(&signals).map_err(StartError::Notify)?;
    logs::listening(&at, VERSION);
    tokio::select! {
        error = &mut serving => return Err(StartError::Serve(error)),
        () = signals.recv() => logs::shutting_down(),
    }
    serving.stop(DRAIN).await.map_err(StartError::Serve)
}
```

The app places `StartError::Serve` on `Exit::Failure`, so a server that stops on its own never exits 0, which `Restart=on-failure` would leave down. `tests/service/app.rs` is a whole service written this way, and `tests/service` runs it as systemd runs one.

An app whose debug build always passes a fallback keeps a unit test that maps every `Refusal` through its own error to its whole `<3>stopped: LISTEN_FDS: …` line and exit 78. A debug build of it binds its port where no socket is passed, so no test of its binary reaches the no-socket refusal. The scratch proofs in spotter, herald and cameo each needed one. reeve's app and testsvc pass no fallback, and notion-rss passes none when `LEPTOS_SITE_ADDR` is unset, so a test of their binary can reach it.

An app whose `clippy.toml` bans stdout and stderr outside its logs module, as cameo's, herald's, spotter's and reeve's do, adds `{ path = "host::Journal::line", reason = "…" }` to `disallowed-methods`, with the reason its stdout and stderr entries give. clippy lints only the app's own code, and `Journal::line` writes to stdout and stderr inside this crate, so without the entry a line written outside the app's logs module passes. The path must be exact. One that does not resolve only warns, even under `-D warnings`, as herald's proof found.

The debug build's bind lives in this crate, out of reach of an app's clippy bans on binds and of its bind sweep, which read only the app's own source. That a release binds nothing rests on this crate's `cfg(debug_assertions)`, which its checks build both ways.

An app's lint of its release arms builds two shapes: the app without debug assertions on its own (`--config 'profile.dev.package.<app>.debug-assertions=false'`), which Decision 4 keeps building, and with `--config 'profile.dev.package.host.debug-assertions=false'` added, as a release builds both, so a call to `Fallback::loopback` outside the app's own `cfg(debug_assertions)` fails in the lint rather than in the release build.

## Decisions

Where the apps' copies disagreed, Claude Fable 5.2 ruled on what the crate does (2026-12-10). Each ruling and its reason:

1. **The drain is the app's choice.** `Drain::UntilDone` waits for every request, so a stalled one holds the stop until systemd's 90-second `TimeoutStopSec`. `Drain::AtMost(d)` cuts what is still open after `d`. cameo cut its 1 s drain on purpose (13df803), and notion-rss documents none, because a 1 s drain cuts a media stream or a call to Notion. inkback passes none either. Those three take `Drain::UntilDone`, and herald, spotter, reeve and testsvc keep 1 s. cameo's cut also removed its `/proc` test of the drain. herald's test of its drain (herald `tests/cli.rs:353`) needs no `/proc`. The ruling named an `Option<Duration>`. The crate spells it `Drain`, since `None` would read as no drain. A second SIGTERM or SIGINT during the stop is ignored, as it is in every copy: tokio keeps the handlers for the life of the process, and systemd sends one SIGTERM, then SIGKILL at `TimeoutStopSec`. An app that wants a second signal to cut the drain awaits `Signals::recv` again itself.
2. **Arguments are strict.** Anything but no arguments or exactly `--version` exits 64. reeve's contract holds either way, since its unit starts the binary with no arguments and its deploy runs exactly `--version` (reeve `units.rs`, D91). herald, spotter, testsvc and inkback pin the strict form in tests, and no test pins the lenient form of cameo or notion-rss. In the crate the parse and the 64 exist once. The lenient form lets `cameo --verison` serve in a debug build. notion-rss was lenient too, so `notion-rss foo` now exits 64. The usage line has no prefix in any mode, since it answers a person, so testsvc's loses its `<3>` under `JOURNAL_STREAM`. reeve's own app keeps its parse of its subcommands and takes only `Exit::Usage`, so `Args::parse` is for a binary with no subcommands.
3. **A release build does not look at a debug-only variable.** The crate reads no variable but these: `LISTEN_FDS`, `LISTEN_PID` and `LISTEN_FDS_FIRST_FD`, through listenfd, in `Socket::from_process`; `NOTIFY_SOCKET`, through sd-notify, in `ready`; and `JOURNAL_STREAM` in `Journal::Command`. An app's config owns `BIND_ADDR` and its kin. The garden recommends ignoring them in a release, as cameo, spotter and notion-rss do. reeve gives a service no `Environment=`, so either policy is safe. A refusal needs a list that tracks the debug config, and it turns a stray variable into restarts until systemd's start limit. herald's refusal copies the rule notion-rss had before #139, which notion-rss cut. herald keeps it for now, since dropping it is a change of its own. reeve's own app keeps its refusal: it runs as root, its own unit sets `Environment=`, and `REEVE_DEV_GITHUB` moves its fetches.
4. **The TCP fallback is `cfg(debug_assertions)` inside the crate, with no cargo feature, and no public item or enum variant changes with it except `Fallback::loopback`.** spotter, herald and inkback promise no TCP arm in a release. A cargo feature cannot follow the build profile: features unify across a build, so a release whose dev build turned one on would carry TCP. cameo's and herald's CI lint builds the app without debug assertions and its dependencies with them, so no public signature or variant may exist only under the cfg. That build passes `Fallback::none()`, so it carries the crate's TCP code but never reaches it. A release of the crate has no TCP code, and an app that calls `Fallback::loopback` outside its own `cfg(debug_assertions)` fails to build in a release.
5. **Two journal modes, and no mix.** `Journal::Service` always prefixes, and writes errors to stderr and the rest to stdout, as cameo, herald and spotter do. `Journal::Command` prefixes only when `JOURNAL_STREAM` is set, and writes everything to stderr, as reeve and testsvc do, since reeve also runs commands in a terminal. `Journal::Command` checks only that `JOURNAL_STREAM` is set, not systemd's comparison of its device and inode with stderr's, which keeps reeve's behavior. There are three priorities, 3, 4 and 6. Both modes drop a line that cannot be written, where reeve's and testsvc's copies panicked. The capture records the prefix in both. The version and usage lines do not go through the writer.
6. **Four socket refusals, all exit 78 (reeve D68).** No socket and no fallback, more than one, not a Unix stream socket, and not listening. The listening check stays although notion-rss cut it in #139. #139's reason was code each app kept, and the crate is one copy of it. The check fits every app's written contract, and breaks none. notion-rss's contract lists three refusals, and gains this one. Without it, a socket unit with `Accept=yes` passes a socket the service takes, READY=1 goes out, and axum's accept fails every second forever. `Refusal::Several` carries no count, since a count does not fit a `Copy` error whose reason is a `&'static str`, so notion-rss and inkback lose theirs. A failure after the take, or a debug build's bind, exits 1. In reeve, testsvc gains the checks for more than one socket and for listening, and reeve's own app gains all three checks, so a socket of the wrong kind exits 78 where it exited 1, and the service stays stopped. reeve's fakegithub and `examples/stage.rs` stay as they are.
7. **Signals before READY=1, and their failure exits 1.** Six of the seven copies already do. notion-rss installs SIGTERM lazily through `.expect`, after READY=1. If that panicked, the server would stop and exit 0, and `Restart=on-failure` would leave it down. A handler the OS will not register is the OS's fault, not the host's setup, so it is 1 and not 78. `ready` takes the `Signals`, so a service cannot report ready before it watches for the stop.
8. **The app passes the panic line.** The garden's rule is that a crate writes no line of its own. cameo, herald and spotter pass their `logs::panicked`. The hook exists for cameo's rule that an upload's text never reaches the disk. notion-rss, reeve, testsvc and inkback keep Rust's hook, and reeve's terminal panic is its bug report. notion-rss keeps a Notion token, so if one of its `expect`s can format it, notion-rss should take the hook.
9. **herald's `GIT_SHA` rule.** Empty reads as unset, and anything but 7 to 40 lowercase hex digits fails the build of the `const`. A `GIT_SHA=$(git rev-parse …)` whose git failed sets it empty, and notion-rss then prints `notion-rss X ()`, which reeve refuses. The app binds the `Version` in a `const` item, since a `const fn` called at run time panics on `--version` rather than failing the build.

Smaller rulings:

- `LoopbackPort::parse` returns `NotLoopbackPort::{NotLoopback, Port}`, and the app words the refusal, since its line names its variable and its default port.
- What counts as passed is listenfd's reading of `LISTEN_FDS` and `LISTEN_PID`. `LISTEN_PID` naming another process, a `LISTEN_FDS` that is not a number, and `LISTEN_FDS=0` pass none. An unset `LISTEN_PID` is accepted, and `LISTEN_FDS_FIRST_FD` is honored.
- notion-rss's `LEPTOS_SITE_ADDR` narrows to `127.0.0.1:<port>`, and notion-rss passes no fallback when it is unset.
- A panic that unwinds out of `main` exits 101, Rust's code, and systemd retries it.
- The drain bounds connections only. Dropping the app's runtime still waits for its `spawn_blocking` work.
- A message with a newline goes through unchanged, so its second line has no prefix.
- Exit 64 is not in reeve's `RestartPreventExitStatus=`, so a unit started with a bad argument restarts until systemd's start limit. That is reeve's to decide, and the crate does nothing about it.

## Check

```sh
cargo fmt --check
cargo clippy -p host --all-targets --all-features -- -D warnings
cargo clippy -p host --all-targets --no-default-features -- -D warnings
cargo clippy -p host --all-targets --all-features --config 'profile.dev.package.host.debug-assertions=false' -- -D warnings
cargo test -p host
cargo test -p host --release
cargo test -p host --config 'profile.dev.package.host.debug-assertions=false'
RUSTDOCFLAGS='-D warnings' cargo doc -p host --no-deps
RUSTDOCFLAGS='-D warnings' cargo doc -p host --no-deps --no-default-features
```

The release and `debug-assertions=false` runs check the crate without debug assertions, as a release builds it. The clippy run with `debug-assertions=false` lints the crate's release shape too. The doc builds keep every doc link resolving with and without the default features.
