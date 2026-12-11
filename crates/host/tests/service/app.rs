//! The service the checks run, built on the crate the way an app is. It reads its arguments, then
//! the [`Scenario`] its check names, takes its socket, installs the signals, serves on the
//! socket, sends READY=1, answers `/healthz`, and `/stall` once its check releases it, and stops
//! on SIGTERM or SIGINT as the scenario says, writing its lines through a [`Journal`]. It
//! maps each of its own failures to a `<3>stopped:` line and an [`Exit`], as an app does, so a
//! failing check quotes what broke.

use std::env::VarError;
use std::fmt;
use std::io;
use std::os::unix::net::UnixDatagram;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use host::{
    Args, Drain, Exit, Fallback, Journal, Priority, Signals, Socket, Version, quiet_panics,
};

/// What `--version` prints, and the end of the `listening` line.
const VERSION: Version = Version::new("host-test", env!("CARGO_PKG_VERSION"), None);

/// The service: its arguments, then the scenario its check names.
pub fn main() -> Exit {
    quiet_panics(panicked);
    match Args::parse(std::env::args_os().skip(1)) {
        Args::Serve => {}
        Args::Version => {
            println!("{VERSION}");
            return Exit::Clean;
        }
        Args::Usage => {
            eprintln!("{}", VERSION.usage());
            return Exit::Usage;
        }
    }
    match Scenario::from_env().and_then(Scenario::run) {
        Ok(()) => Exit::Clean,
        Err(Stopped(exit, why)) => {
            journal().line(Priority::Error, format_args!("stopped: {why}"));
            exit
        }
    }
}

/// The service's one journal, `HOST_TEST_JOURNAL=command` for [`Journal::Command`].
fn journal() -> Journal {
    match std::env::var("HOST_TEST_JOURNAL").as_deref() {
        Ok("command") => Journal::Command,
        _ => Journal::Service,
    }
}

/// The app's panic line, as cameo, herald and spotter write it.
fn panicked() {
    journal().line(
        Priority::Error,
        format_args!("a thread panicked; its message and location are not logged"),
    );
}

/// Why the service stopped short of a clean stop: its exit, and the words of its `stopped` line.
struct Stopped(Exit, String);

/// A failure at `step` that a restart may pass.
fn failed<E: fmt::Display>(step: &'static str) -> impl FnOnce(E) -> Stopped {
    move |error| Stopped(Exit::Failure, format!("{step}: {error}"))
}

/// What a check has the service do, named by `HOST_TEST_SCENARIO`.
enum Scenario {
    /// `lines`: a line at each priority, and one message with a newline in it, then exit 0.
    Lines,
    /// `panic`: a panic whose message would put a person's data in the journal.
    Panic,
    /// Unset, or a [`Stop`]'s name: serve, then stop as it says.
    Serve(Stop),
}

/// What a serving service does from READY=1 to its exit.
enum Stop {
    /// `until-done`, `at-most-300ms` (also the scenario when none is named), or `at-most-60s`: on
    /// a signal, `Serving::stop` with that drain. A signal during the stop is ignored (ruling 1).
    Drain(Drain),
    /// `term-at-ready` or `int-at-ready`: SIGTERM or SIGINT, as `kill` names it, to itself as
    /// soon as READY=1 is out, before anything awaits [`Signals::recv`], then as `until-done`.
    AtReady(&'static str),
    /// `second-signal-cuts`: on a signal, `Drain::UntilDone`, which a second signal cuts, as
    /// `Signals::install`'s docs tell an app that wants one to.
    SecondSignalCuts,
    /// `drop`: on a signal, the `Serving` dropped without `Serving::stop`, then exit 0 on the
    /// next signal.
    Drop,
}

impl Scenario {
    fn from_env() -> Result<Scenario, Stopped> {
        Ok(match std::env::var("HOST_TEST_SCENARIO").as_deref() {
            Ok("lines") => Scenario::Lines,
            Ok("panic") => Scenario::Panic,
            Ok("until-done") => Scenario::Serve(Stop::Drain(Drain::UntilDone)),
            Ok("at-most-300ms") | Err(VarError::NotPresent) => {
                Scenario::Serve(Stop::Drain(Drain::AtMost(Duration::from_millis(300))))
            }
            Ok("at-most-60s") => {
                Scenario::Serve(Stop::Drain(Drain::AtMost(Duration::from_secs(60))))
            }
            Ok("term-at-ready") => Scenario::Serve(Stop::AtReady("-TERM")),
            Ok("int-at-ready") => Scenario::Serve(Stop::AtReady("-INT")),
            Ok("second-signal-cuts") => Scenario::Serve(Stop::SecondSignalCuts),
            Ok("drop") => Scenario::Serve(Stop::Drop),
            other => {
                let why = format!("HOST_TEST_SCENARIO names no scenario: {other:?}");
                return Err(Stopped(Exit::Config, why));
            }
        })
    }

    fn run(self) -> Result<(), Stopped> {
        match self {
            Scenario::Lines => {
                journal().line(Priority::Info, format_args!("news"));
                journal().line(Priority::Info, format_args!("two\nlines"));
                journal().line(Priority::Warning, format_args!("refused"));
                journal().line(Priority::Error, format_args!("stopped"));
                Ok(())
            }
            Scenario::Panic => panic!("someone@example.com squatted 140 kg"),
            Scenario::Serve(stop) => start(stop),
        }
    }
}

fn start(stop: Stop) -> Result<(), Stopped> {
    let fallback = match std::env::var("HOST_TEST_PORT") {
        #[cfg(debug_assertions)]
        Ok(port) => Fallback::loopback(
            host::LoopbackPort::parse(&port)
                .map_err(|refused| Stopped(Exit::Config, format!("HOST_TEST_PORT: {refused:?}")))?,
        ),
        _ => Fallback::none(),
    };
    let socket = Socket::from_process(fallback)
        .map_err(|refusal| Stopped(Exit::Config, refusal.to_string()))?;
    let runtime = tokio::runtime::Runtime::new().map_err(failed("runtime"))?;
    runtime.block_on(serve(socket, stop))
}

/// Serves on `socket` until `stop`, in the order of `host::Socket::serve`'s docs. When the check
/// names a socket in `HOST_TEST_RELEASE`, `/stall` waits on it for the check's release.
async fn serve(socket: Socket, stop: Stop) -> Result<(), Stopped> {
    let mut app = Router::new().route("/healthz", get(|| async {}));
    if let Some(release) = std::env::var_os("HOST_TEST_RELEASE") {
        let release = tokio::net::UnixDatagram::bind(release).map_err(failed("release"))?;
        let release = Arc::new(release);
        app = app.route("/stall", get(move || stall(Arc::clone(&release))));
    }
    let mut signals = Signals::install().map_err(failed("signals"))?;
    let (mut serving, at) = socket.serve(app).await.map_err(failed("serve"))?;
    host::ready(&signals).map_err(failed("ready"))?;
    if let Stop::AtReady(signal) = stop {
        signal_itself(signal)?;
    }
    journal().line(Priority::Info, format_args!("listening on {at}, {VERSION}"));
    tokio::select! {
        error = &mut serving => return Err(failed("serving")(error)),
        () = signals.recv() => {}
    }
    journal().line(Priority::Info, format_args!("shutting down"));
    announce("STOPPING=1\n");
    match stop {
        Stop::Drain(drain) => serving.stop(drain).await,
        Stop::AtReady(_) => serving.stop(Drain::UntilDone).await,
        Stop::SecondSignalCuts => tokio::select! {
            stopped = serving.stop(Drain::UntilDone) => stopped,
            () = signals.recv() => Ok(()),
        },
        Stop::Drop => {
            drop(serving);
            signals.recv().await;
            Ok(())
        }
    }
    .map_err(failed("serving"))
}

/// Sends this process `signal`, as `kill` names it and a check sends it, and returns once `kill`
/// has sent it.
fn signal_itself(signal: &str) -> Result<(), Stopped> {
    let pid = std::process::id().to_string();
    let sent = std::process::Command::new("kill")
        .args([signal, &pid])
        .status()
        .map_err(failed("kill"))?;
    if !sent.success() {
        return Err(failed("kill")(sent));
    }
    Ok(())
}

/// `/stall`: tells the check it holds the request, then answers once the check sends a datagram
/// to `release`, which the service bound before READY=1, so no release is lost.
async fn stall(release: Arc<tokio::net::UnixDatagram>) -> &'static str {
    announce("STALLING=1\n");
    match release.recv(&mut [0; 16]).await {
        Ok(_) => "finished",
        Err(error) => {
            journal().line(
                Priority::Error,
                format_args!("waiting for the release: {error}"),
            );
            "never released"
        }
    }
}

/// Sends `message` to the notify socket READY=1 went to, which the check reads, or writes why it
/// could not.
fn announce(message: &str) {
    let sent = std::env::var_os("NOTIFY_SOCKET")
        .ok_or_else(|| io::Error::other("NOTIFY_SOCKET is unset"))
        .and_then(|notify| UnixDatagram::unbound()?.send_to(message.as_bytes(), notify));
    if let Err(error) = sent {
        journal().line(
            Priority::Error,
            format_args!("announcing {message:?}: {error}"),
        );
    }
}
