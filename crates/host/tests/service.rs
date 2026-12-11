//! The crate as a service uses it, run as systemd runs one.
//!
//! This file is its own small service, built on the crate the way an app is, and the checks that
//! run it. Run with `HOST_TEST_ROLE=service`, it is the service: it reads its arguments, takes its
//! socket, installs the signals, serves on the socket, sends READY=1, answers `/healthz`, and
//! `/stall` late when a check names how late, and stops on SIGTERM or SIGINT, writing its lines
//! through a [`Journal`]. It maps each of its own failures to a `<3>stopped:` line and an
//! [`Exit`], as an app does, so a failing check quotes what broke. Run any other way, as
//! `cargo test` runs it, it starts itself again as that service under `sh`, which puts the socket
//! a check hands it at fd 3 and sets `LISTEN_FDS` and `LISTEN_PID` as systemd does, and checks
//! what it does.

use std::any::Any;
use std::env::VarError;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitCode, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use axum::Router;
use axum::routing::get;
use host::{
    Args, Drain, Exit, Fallback, Journal, Priority, Signals, Socket, Version, quiet_panics,
};
use tokio::sync::Notify;

/// What `--version` prints, and the end of the `listening` line.
const VERSION: Version = Version::new("host-test", env!("CARGO_PKG_VERSION"), None);

/// The checks only a debug build of the crate can run.
#[cfg(debug_assertions)]
const DEBUG_CHECKS: &[(&str, fn())] = &[(
    "a debug build serves on its fallback port",
    a_debug_build_serves_on_its_fallback_port,
)];

/// A build without debug assertions has no fallback to check.
#[cfg(not(debug_assertions))]
const DEBUG_CHECKS: &[(&str, fn())] = &[];

fn main() -> ExitCode {
    if std::env::var_os("HOST_TEST_ROLE").is_some_and(|role| role == "service") {
        return service().into();
    }
    let checks: &[(&str, fn())] = &[
        (
            "--version prints the version line and exits 0",
            version_exits_0,
        ),
        (
            "any other argument prints the usage line and exits 64",
            usage_exits_64,
        ),
        ("no socket and no fallback exits 78", no_socket_exits_78),
        ("two sockets exit 78", two_sockets_exit_78),
        ("a TCP socket exits 78", a_tcp_socket_exits_78),
        ("a datagram socket exits 78", a_datagram_socket_exits_78),
        (
            "a socket that is not listening exits 78",
            a_connected_socket_exits_78,
        ),
        (
            "it serves on the passed socket and stops on SIGTERM",
            serves_and_stops_on_sigterm,
        ),
        ("SIGINT stops it too", sigint_stops_it),
        (
            "a SIGTERM right after READY=1 is a clean stop",
            sigterm_at_ready_is_clean,
        ),
        (
            "Drain::UntilDone waits for a stalled request through a second SIGTERM",
            until_done_waits,
        ),
        ("Drain::AtMost cuts a stalled request", at_most_cuts),
        (
            "Drain::AtMost lets a request that ends in time finish",
            at_most_lets_a_request_finish,
        ),
        (
            "a Serving dropped without stop closes its connections",
            a_dropped_serving_stops,
        ),
        (
            "Journal::Service prefixes every line and splits them by priority",
            service_journal,
        ),
        (
            "Journal::Command writes stderr, prefixed only under JOURNAL_STREAM",
            command_journal,
        ),
        (
            "a line that cannot be written is dropped",
            an_unwritable_line_is_dropped,
        ),
        (
            "a panic writes the app's line alone and exits 101",
            a_panic_is_quiet,
        ),
    ];
    std::fs::create_dir_all(run_dir()).expect("making the folder for this run's sockets");
    let mut failed = 0;
    for (name, check) in checks.iter().chain(DEBUG_CHECKS) {
        match std::panic::catch_unwind(check) {
            Ok(()) => println!("ok: {name}"),
            Err(_) => {
                println!("FAILED: {name}");
                failed += 1;
            }
        }
    }
    std::fs::remove_dir_all(run_dir()).expect("removing the folder of this run's sockets");
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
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

/// The service: the order of `host::Socket::serve`'s docs, with the faults the checks set.
fn service() -> Exit {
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
    if std::env::var_os("HOST_TEST_PANIC").is_some() {
        panic!("someone@example.com squatted 140 kg");
    }
    if std::env::var_os("HOST_TEST_LINES").is_some() {
        journal().line(Priority::Info, format_args!("news"));
        journal().line(Priority::Warning, format_args!("refused"));
        journal().line(Priority::Error, format_args!("stopped"));
        return Exit::Clean;
    }
    match start() {
        Ok(()) => Exit::Clean,
        Err(Stopped(exit, why)) => {
            journal().line(Priority::Error, format_args!("stopped: {why}"));
            exit
        }
    }
}

/// Why the service stopped short of a clean stop: its exit, and the words of its `stopped` line.
struct Stopped(Exit, String);

/// A failure at `step` that a restart may pass.
fn failed<E: fmt::Display>(step: &'static str) -> impl FnOnce(E) -> Stopped {
    move |error| Stopped(Exit::Failure, format!("{step}: {error}"))
}

/// What a check sets besides the socket.
struct Setup {
    drain: Drain,
    /// How late `/stall` answers. Without one, there is no `/stall`.
    stall: Option<Duration>,
    /// `HOST_TEST_DROP`: once `/healthz` has answered, drop the `Serving` without
    /// `Serving::stop`, then exit 0 on SIGTERM.
    drop_serving: bool,
}

fn start() -> Result<(), Stopped> {
    let fallback = match std::env::var("HOST_TEST_PORT") {
        #[cfg(debug_assertions)]
        Ok(port) => Fallback::loopback(
            host::LoopbackPort::parse(&port)
                .map_err(|refused| Stopped(Exit::Config, format!("HOST_TEST_PORT: {refused:?}")))?,
        ),
        _ => Fallback::none(),
    };
    let drain = match std::env::var("HOST_TEST_DRAIN").as_deref() {
        Ok("until-done") => Drain::UntilDone,
        Ok("at-most-300ms") | Err(VarError::NotPresent) => {
            Drain::AtMost(Duration::from_millis(300))
        }
        Ok("at-most-5s") => Drain::AtMost(Duration::from_secs(5)),
        other => {
            let why = format!("HOST_TEST_DRAIN names no drain: {other:?}");
            return Err(Stopped(Exit::Config, why));
        }
    };
    let stall = match std::env::var("HOST_TEST_STALL").as_deref() {
        Err(VarError::NotPresent) => None,
        Ok("1s") => Some(Duration::from_secs(1)),
        Ok("30s") => Some(Duration::from_secs(30)),
        other => {
            let why = format!("HOST_TEST_STALL names no stall: {other:?}");
            return Err(Stopped(Exit::Config, why));
        }
    };
    let setup = Setup {
        drain,
        stall,
        drop_serving: std::env::var_os("HOST_TEST_DROP").is_some(),
    };
    let socket = Socket::from_process(fallback)
        .map_err(|refusal| Stopped(Exit::Config, refusal.to_string()))?;
    let runtime = tokio::runtime::Runtime::new().map_err(failed("runtime"))?;
    runtime.block_on(serve(socket, setup))
}

/// `/healthz` answered, for `HOST_TEST_DROP`.
static ANSWERED: Notify = Notify::const_new();

async fn serve(socket: Socket, setup: Setup) -> Result<(), Stopped> {
    let mut app = Router::new().route("/healthz", get(|| async { ANSWERED.notify_one() }));
    if let Some(late) = setup.stall {
        app = app.route("/stall", get(move || stall(late)));
    }
    let mut signals = Signals::install().map_err(failed("signals"))?;
    let (mut serving, at) = socket.serve(app).await.map_err(failed("serve"))?;
    host::ready(&signals).map_err(failed("ready"))?;
    journal().line(Priority::Info, format_args!("listening on {at}, {VERSION}"));
    if setup.drop_serving {
        tokio::select! {
            error = &mut serving => return Err(failed("serving")(error)),
            () = ANSWERED.notified() => {}
        }
        drop(serving);
        signals.recv().await;
        return Ok(());
    }
    tokio::select! {
        error = &mut serving => return Err(failed("serving")(error)),
        () = signals.recv() => {}
    }
    journal().line(Priority::Info, format_args!("shutting down"));
    serving.stop(setup.drain).await.map_err(failed("serving"))
}

/// `/stall`: tells the check it holds the request, then answers `late`.
async fn stall(late: Duration) -> &'static str {
    if let Err(error) = announce("STALLING=1\n") {
        journal().line(
            Priority::Error,
            format_args!("announcing the stall: {error}"),
        );
    }
    tokio::time::sleep(late).await;
    "finished"
}

/// Sends `message` to the notify socket READY=1 went to, which the check reads.
fn announce(message: &str) -> io::Result<()> {
    let notify = std::env::var_os("NOTIFY_SOCKET")
        .ok_or_else(|| io::Error::other("NOTIFY_SOCKET is unset"))?;
    UnixDatagram::unbound()?.send_to(message.as_bytes(), notify)?;
    Ok(())
}

/// How long a check waits on the service before it fails.
const DEADLINE: Duration = Duration::from_secs(10);

/// The folder of this run's sockets, which the run removes when its checks end.
fn run_dir() -> PathBuf {
    std::env::temp_dir().join(format!("host-test-{}", std::process::id()))
}

/// A path in [`run_dir`] new to this run, short enough for a Unix socket.
fn short_path(kind: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    run_dir().join(format!("{kind}-{n}.sock"))
}

/// What a check passes the service, as systemd passes sockets in `LISTEN_FDS`.
enum Passed {
    /// No socket, and no `LISTEN_FDS`.
    None,
    /// The socket at fd 3.
    Once(OwnedFd),
    /// The same socket at fd 3 and fd 4.
    Twice(OwnedFd),
}

/// This binary as the service, given `passed`, its READY=1 to `notify`, `env` besides, and
/// `args` after the program name, with its stdout and stderr piped to the check.
fn command(
    passed: Passed,
    notify: Option<&Path>,
    env: &[(&str, &str)],
    args: &[&str],
) -> std::process::Command {
    let mut command = std::process::Command::new("sh");
    command.env_clear().env("HOST_TEST_ROLE", "service");
    if let Some(notify) = notify {
        command.env("NOTIFY_SOCKET", notify);
    }
    command.envs(env.iter().copied());
    let (script, stdin) = match passed {
        Passed::None => (r#"exec "$0" "$@""#, Stdio::null()),
        Passed::Once(socket) => (
            r#"exec 3<&0 0</dev/null; LISTEN_PID=$$ LISTEN_FDS=1 exec "$0" "$@""#,
            Stdio::from(socket),
        ),
        Passed::Twice(socket) => (
            r#"exec 3<&0 4<&0 0</dev/null; LISTEN_PID=$$ LISTEN_FDS=2 exec "$0" "$@""#,
            Stdio::from(socket),
        ),
    };
    command
        .arg("-c")
        .arg(script)
        .arg(std::env::current_exe().expect("this binary's path"))
        .args(args)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// The running service, killed when dropped so a failed check leaves nothing running.
struct Running {
    child: Child,
    /// How it was started, for [`Outcome`].
    command: String,
    /// When the check sent its first signal.
    signaled: Option<Instant>,
}

/// What the service did. Its `Debug` goes into every assertion a check makes on it.
#[derive(Debug)]
struct Outcome {
    #[expect(dead_code, reason = "read through Debug, in the assertions' messages")]
    command: String,
    status: ExitStatus,
    /// From the first signal, or from the wait when the check sent none, to the exit.
    took: Duration,
    out: String,
    err: String,
}

impl Outcome {
    /// Fails the check unless the service exited `code` having written exactly `out` and `err`.
    fn wrote(&self, code: i32, out: &str, err: &str) {
        assert_eq!(
            (self.status.code(), self.out.as_str(), self.err.as_str()),
            (Some(code), out, err),
            "{self:?}"
        );
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Running {
    fn spawn(mut command: std::process::Command) -> Running {
        let started = format!("{command:?}");
        let child = command.spawn().expect("starting the service");
        Running {
            child,
            command: started,
            signaled: None,
        }
    }

    fn start(
        passed: Passed,
        notify: Option<&Path>,
        env: &[(&str, &str)],
        args: &[&str],
    ) -> Running {
        Running::spawn(command(passed, notify, env, args))
    }

    /// Sends `signal`, as `kill` names it.
    fn signal(&mut self, signal: &str) {
        self.signaled.get_or_insert_with(Instant::now);
        let pid = self.child.id().to_string();
        let sent = std::process::Command::new("kill")
            .args([signal, &pid])
            .status()
            .expect("running kill");
        if !sent.success() {
            self.fail(format_args!("kill {signal} failed"));
        }
    }

    /// Waits for the service to send `expected` to the notify socket, or fails the check with
    /// `otherwise` and what the service did.
    fn notified(&mut self, notify: &UnixDatagram, expected: &str, otherwise: &str) {
        let mut buffer = [0; 256];
        match notify.recv(&mut buffer) {
            Ok(n) if buffer[..n] == *expected.as_bytes() => {}
            Ok(n) => self.fail(format_args!(
                "{otherwise}: it sent {:?}",
                String::from_utf8_lossy(&buffer[..n])
            )),
            Err(error) => self.fail(format_args!("{otherwise}: {error}")),
        }
    }

    /// What it did once it exits, which the check fails at if it runs past [`DEADLINE`].
    fn exit(&mut self) -> Outcome {
        let waited = Instant::now();
        let since = self.signaled.unwrap_or(waited);
        loop {
            match self.child.try_wait().expect("waiting on the service") {
                Some(status) => return self.outcome(status, since.elapsed()),
                None if waited.elapsed() >= DEADLINE => {
                    self.fail(format_args!("still running after {DEADLINE:?}"))
                }
                None => thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    /// Kills the service, and fails the check with `why` and what the service did.
    fn fail(&mut self, why: fmt::Arguments<'_>) -> ! {
        let _ = self.child.kill();
        let status = self.child.wait().expect("waiting on the service");
        let took = self
            .signaled
            .map_or(Duration::ZERO, |since| since.elapsed());
        let outcome = self.outcome(status, took);
        panic!("{why}: {outcome:?}");
    }

    fn outcome(&mut self, status: ExitStatus, took: Duration) -> Outcome {
        let mut out = String::new();
        let mut err = String::new();
        if let Some(mut stdout) = self.child.stdout.take() {
            stdout.read_to_string(&mut out).expect("reading its stdout");
        }
        if let Some(mut stderr) = self.child.stderr.take() {
            stderr.read_to_string(&mut err).expect("reading its stderr");
        }
        Outcome {
            command: self.command.clone(),
            status,
            took,
            out,
            err,
        }
    }
}

/// The service run with `args` and `env` and no socket.
fn run(args: &[&str], env: &[(&str, &str)]) -> Outcome {
    Running::start(Passed::None, None, env, args).exit()
}

/// The service run with `passed`, expected to refuse it.
fn refused(passed: Passed) -> Outcome {
    Running::start(passed, None, &[], &[]).exit()
}

fn version_exits_0() {
    let line = format!("host-test {}\n", env!("CARGO_PKG_VERSION"));
    run(&["--version"], &[]).wrote(0, &line, "");
}

fn usage_exits_64() {
    for args in [&["--verison"][..], &["serve"], &["--version", "x"]] {
        run(args, &[]).wrote(64, "", "usage: host-test [--version]\n");
    }
}

fn no_socket_exits_78() {
    refused(Passed::None).wrote(
        78,
        "",
        "<3>stopped: LISTEN_FDS: names no socket for this process; a release build serves only on \
         the socket its socket unit passes\n",
    );
}

fn two_sockets_exit_78() {
    let socket = UnixListener::bind(short_path("two")).expect("binding a socket");
    refused(Passed::Twice(socket.into())).wrote(
        78,
        "",
        "<3>stopped: LISTEN_FDS: must be one socket\n",
    );
}

fn a_tcp_socket_exits_78() {
    let socket = TcpListener::bind("127.0.0.1:0").expect("binding a TCP port");
    refused(Passed::Once(socket.into())).wrote(
        78,
        "",
        "<3>stopped: LISTEN_FDS: must be a Unix stream socket\n",
    );
}

fn a_datagram_socket_exits_78() {
    let socket = UnixDatagram::bind(short_path("dgram")).expect("binding a datagram socket");
    refused(Passed::Once(socket.into())).wrote(
        78,
        "",
        "<3>stopped: LISTEN_FDS: must be a Unix stream socket\n",
    );
}

fn a_connected_socket_exits_78() {
    let (socket, _other) = UnixStream::pair().expect("a socket pair");
    refused(Passed::Once(socket.into())).wrote(
        78,
        "",
        "<3>stopped: LISTEN_FDS: must be a listening socket, as a socket unit without Accept=yes \
         passes\n",
    );
}

/// A notify socket bound to listen for READY=1, whose reads give up at the deadline.
fn notify_socket() -> (PathBuf, UnixDatagram) {
    let path = short_path("notify");
    let notify = UnixDatagram::bind(&path).expect("binding the notify socket");
    notify
        .set_read_timeout(Some(DEADLINE))
        .expect("a read timeout");
    (path, notify)
}

/// A listening socket and its path, and a notify socket.
fn passed() -> (PathBuf, UnixListener, PathBuf, UnixDatagram) {
    let path = short_path("http");
    let socket = UnixListener::bind(&path).expect("binding the passed socket");
    let (notify_path, notify) = notify_socket();
    (path, socket, notify_path, notify)
}

/// The service, passed a socket, once it has sent READY=1: it, the socket's path, and the
/// notify socket.
fn ready(env: &[(&str, &str)]) -> (Running, PathBuf, UnixDatagram) {
    let (path, socket, notify_path, notify) = passed();
    let mut running = Running::start(Passed::Once(socket.into()), Some(&notify_path), env, &[]);
    running.notified(&notify, "READY=1\n", "the service never sent READY=1");
    (running, path, notify)
}

/// `GET path` on `stream`, and what came back before the server closed it or the read timed
/// out. A read that fails ends the answer; the check asserts what arrived.
fn request(mut stream: impl Read + Write, path: &str) -> String {
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .expect("sending the request");
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    answer
}

/// [`request`] over the socket at `at`, reading until the deadline at most.
fn get_unix(at: &Path, path: &str) -> String {
    let stream = UnixStream::connect(at)
        .unwrap_or_else(|error| panic!("connecting to {}: {error}", at.display()));
    stream
        .set_read_timeout(Some(DEADLINE))
        .expect("a read timeout");
    request(stream, path)
}

/// What a client thread returned, or a failure that quotes its panic and what the service did.
fn joined<T>(client: JoinHandle<T>, outcome: &Outcome) -> T {
    client.join().unwrap_or_else(|panic: Box<dyn Any + Send>| {
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("a panic with no message");
        panic!("the client failed: {message}: {outcome:?}")
    })
}

fn serves_and_stops_on_sigterm() {
    let (mut running, path, _) = ready(&[]);
    let answer = get_unix(&path, "/healthz");
    running.signal("-TERM");
    let outcome = running.exit();
    assert!(
        answer.starts_with("HTTP/1.1 200 OK\r\n"),
        "{answer:?}, {outcome:?}"
    );
    let lines = format!(
        "<6>listening on {}, host-test {}\n<6>shutting down\n",
        path.display(),
        env!("CARGO_PKG_VERSION")
    );
    outcome.wrote(0, &lines, "");
}

fn sigint_stops_it() {
    let (mut running, _, _) = ready(&[]);
    running.signal("-INT");
    let outcome = running.exit();
    assert_eq!(outcome.status.code(), Some(0), "{outcome:?}");
}

fn sigterm_at_ready_is_clean() {
    // No wait for the listening line: the signals were installed before READY=1 was sent.
    let (mut running, _, _) = ready(&[]);
    running.signal("-TERM");
    let outcome = running.exit();
    assert_eq!(outcome.status.code(), Some(0), "{outcome:?}");
}

/// The service with `drain`, holding a `/stall` request that answers after `stall`: it, and
/// the client thread with the request's answer to come.
fn stalling(drain: &str, stall: &str) -> (Running, JoinHandle<String>) {
    let (mut running, path, notify) =
        ready(&[("HOST_TEST_DRAIN", drain), ("HOST_TEST_STALL", stall)]);
    let request = thread::spawn(move || get_unix(&path, "/stall"));
    running.notified(
        &notify,
        "STALLING=1\n",
        "the /stall request never reached the service",
    );
    (running, request)
}

fn until_done_waits() {
    let (mut running, request) = stalling("until-done", "1s");
    running.signal("-TERM");
    // The second lands during the stop, where ruling 1 has it ignored.
    thread::sleep(Duration::from_millis(100));
    running.signal("-TERM");
    let outcome = running.exit();
    let answer = joined(request, &outcome);
    assert_eq!(outcome.status.code(), Some(0), "{outcome:?}");
    assert!(answer.ends_with("finished"), "{answer:?}, {outcome:?}");
}

/// [`Running::exit`] fails past the deadline, so a drain that never cuts fails here too.
fn at_most_cuts() {
    let (mut running, request) = stalling("at-most-300ms", "30s");
    running.signal("-TERM");
    let outcome = running.exit();
    let answer = joined(request, &outcome);
    assert_eq!(outcome.status.code(), Some(0), "{outcome:?}");
    assert_eq!(answer, "", "{outcome:?}");
    assert!(outcome.took >= Duration::from_millis(250), "{outcome:?}");
}

fn at_most_lets_a_request_finish() {
    let (mut running, request) = stalling("at-most-5s", "1s");
    running.signal("-TERM");
    let outcome = running.exit();
    let answer = joined(request, &outcome);
    assert_eq!(outcome.status.code(), Some(0), "{outcome:?}");
    assert!(answer.ends_with("finished"), "{answer:?}, {outcome:?}");
    assert!(outcome.took < Duration::from_secs(4), "{outcome:?}");
}

/// The service drops its `Serving` once it has answered a kept-alive request, and the
/// connection must close: dropping it stops the server as `Serving::stop` does.
fn a_dropped_serving_stops() {
    let (mut running, path, _) = ready(&[("HOST_TEST_DROP", "1")]);
    let mut client = UnixStream::connect(&path)
        .unwrap_or_else(|error| panic!("connecting to {}: {error}", path.display()));
    client
        .set_read_timeout(Some(DEADLINE))
        .expect("a read timeout");
    write!(client, "GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .expect("sending the request");
    // A byte at a time, so the read after the head is the connection's next byte, or its end.
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") && matches!(client.read(&mut byte), Ok(1)) {
        head.push(byte[0]);
    }
    let after = client.read(&mut byte);
    running.signal("-TERM");
    let outcome = running.exit();
    let head = String::from_utf8_lossy(&head);
    assert!(
        head.starts_with("HTTP/1.1 200 OK\r\n"),
        "{head:?}, {outcome:?}"
    );
    assert!(
        matches!(after, Ok(0)),
        "the kept-alive connection is still open: {after:?}, {outcome:?}"
    );
    assert_eq!(outcome.status.code(), Some(0), "{outcome:?}");
}

#[cfg(debug_assertions)]
fn a_debug_build_serves_on_its_fallback_port() {
    let port = TcpListener::bind("127.0.0.1:0")
        .and_then(|picked| picked.local_addr())
        .expect("a free port")
        .port();
    let addr = format!("127.0.0.1:{port}");
    let (notify_path, notify) = notify_socket();
    let env = [("HOST_TEST_PORT", addr.as_str())];
    let mut running = Running::start(Passed::None, Some(&notify_path), &env, &[]);
    running.notified(&notify, "READY=1\n", "the service never sent READY=1");
    let stream = std::net::TcpStream::connect(&addr)
        .unwrap_or_else(|error| panic!("connecting to {addr}: {error}"));
    stream
        .set_read_timeout(Some(DEADLINE))
        .expect("a read timeout");
    let answer = request(stream, "/healthz");
    running.signal("-TERM");
    let outcome = running.exit();
    assert!(
        answer.starts_with("HTTP/1.1 200 OK\r\n"),
        "{answer:?}, {outcome:?}"
    );
    let lines = format!(
        "<6>listening on {addr}, host-test {}\n<6>shutting down\n",
        env!("CARGO_PKG_VERSION")
    );
    outcome.wrote(0, &lines, "");
}

fn service_journal() {
    for env in [
        &[("HOST_TEST_LINES", "1")][..],
        &[("HOST_TEST_LINES", "1"), ("JOURNAL_STREAM", "8:1")],
    ] {
        run(&[], env).wrote(0, "<6>news\n<4>refused\n", "<3>stopped\n");
    }
}

fn command_journal() {
    let command = ("HOST_TEST_JOURNAL", "command");
    run(&[], &[("HOST_TEST_LINES", "1"), command]).wrote(0, "", "news\nrefused\nstopped\n");
    run(
        &[],
        &[("HOST_TEST_LINES", "1"), command, ("JOURNAL_STREAM", "8:1")],
    )
    .wrote(0, "", "<6>news\n<4>refused\n<3>stopped\n");
}

/// Both journals, with stdout and stderr on `/dev/full`, where every write fails.
fn an_unwritable_line_is_dropped() {
    for env in [
        &[("HOST_TEST_LINES", "1")][..],
        &[("HOST_TEST_LINES", "1"), ("HOST_TEST_JOURNAL", "command")],
    ] {
        let full = || {
            File::options()
                .write(true)
                .open("/dev/full")
                .expect("opening /dev/full")
        };
        let mut command = command(Passed::None, None, env, &[]);
        command.stdout(full()).stderr(full());
        let outcome = Running::spawn(command).exit();
        assert_eq!(outcome.status.code(), Some(0), "{outcome:?}");
    }
}

fn a_panic_is_quiet() {
    run(&[], &[("HOST_TEST_PANIC", "1")]).wrote(
        101,
        "",
        "<3>a thread panicked; its message and location are not logged\n",
    );
}
