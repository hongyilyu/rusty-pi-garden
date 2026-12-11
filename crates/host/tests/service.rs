//! The crate as a service uses it, run as systemd runs one.
//!
//! This file is its own small service, built on the crate the way an app is, and the checks that
//! run it. Run with `HOST_TEST_ROLE=service`, it is the service: it reads its arguments, takes its
//! socket, installs the signals, listens, sends READY=1, serves `/healthz` and a `/stall` that
//! answers late, and stops on SIGTERM or SIGINT, writing its lines through a [`Journal`]. Run any
//! other way, as `cargo test` runs it, it starts itself again as that service under `sh`, which
//! puts the socket a check hands it at fd 3 and sets `LISTEN_FDS` and `LISTEN_PID` as systemd
//! does, and checks what it does.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitCode, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use axum::Router;
use axum::routing::get;
use host::{
    Command, Drain, Exit, Fallback, Journal, Priority, Signals, Socket, Version, quiet_panics,
};

/// What `--version` prints, and the end of the `listening` line.
const VERSION: Version = Version::new("host-test", env!("CARGO_PKG_VERSION"), None);

/// The checks only a debug build of the crate can run.
#[cfg(debug_assertions)]
const DEBUG_CHECKS: &[(&str, fn())] = &[
    (
        "a debug build serves on its fallback port",
        a_debug_build_serves_on_its_fallback_port,
    ),
    (
        "a Serving dropped without stop closes its connections",
        a_dropped_serving_stops,
    ),
];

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
            "Drain::UntilDone waits for a stalled request",
            until_done_waits,
        ),
        ("Drain::AtMost cuts a stalled request", at_most_cuts),
        (
            "Journal::Service prefixes every line and splits them by priority",
            service_journal,
        ),
        (
            "Journal::Command writes stderr, prefixed only under JOURNAL_STREAM",
            command_journal,
        ),
        (
            "a panic writes the app's line alone and exits 101",
            a_panic_is_quiet,
        ),
    ];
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

/// The service: the order of `host::Listener::serve`'s docs, with the drain, the fallback, the
/// journal and the faults the checks set.
fn service() -> Exit {
    quiet_panics(panicked);
    match Command::parse(std::env::args_os().skip(1)) {
        Command::Serve => {}
        Command::Version => {
            println!("{VERSION}");
            return Exit::Clean;
        }
        Command::Usage => {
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
    let fallback = match std::env::var("HOST_TEST_PORT") {
        #[cfg(debug_assertions)]
        Ok(port) => Fallback::loopback(host::LoopbackPort::parse(&port).unwrap()),
        _ => Fallback::none(),
    };
    let drain = match std::env::var("HOST_TEST_DRAIN").as_deref() {
        Ok("until-done") => Drain::UntilDone,
        Ok("at-most-300ms") | Err(std::env::VarError::NotPresent) => {
            Drain::AtMost(Duration::from_millis(300))
        }
        other => {
            journal().line(
                Priority::Error,
                format_args!("stopped: HOST_TEST_DRAIN names no drain: {other:?}"),
            );
            return Exit::Config;
        }
    };
    let socket = match Socket::from_process(fallback) {
        Ok(socket) => socket,
        Err(refusal) => {
            journal().line(Priority::Error, format_args!("stopped: {refusal}"));
            return Exit::Config;
        }
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let mut signals = Signals::install().unwrap();
        let (listener, at) = socket.listen().await.unwrap();
        host::ready(&signals).unwrap();
        journal().line(Priority::Info, format_args!("listening on {at}, {VERSION}"));
        let app = Router::new().route("/healthz", get(|| async {})).route(
            "/stall",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                "finished"
            }),
        );
        let mut serving = listener.serve(app);
        tokio::select! {
            served = &mut serving => {
                journal().line(Priority::Error, format_args!("stopped: serving: {served:?}"));
                return Exit::Failure;
            }
            () = signals.recv() => {}
        }
        journal().line(Priority::Info, format_args!("shutting down"));
        match serving.stop(drain).await {
            Ok(()) => Exit::Clean,
            Err(_) => Exit::Failure,
        }
    })
}

/// How long a check waits on the service before it fails.
const DEADLINE: Duration = Duration::from_secs(10);

/// A path in the system's temporary folder short enough for a Unix socket, new to this run.
fn short_path(kind: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("host-{kind}-{}-{n}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

/// The running service, killed when dropped so a failed check leaves nothing running.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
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

impl Running {
    /// This binary as the service, given `passed`, its READY=1 to `notify`, `env` besides, and
    /// `args` after the program name.
    fn start(
        passed: Passed,
        notify: Option<&Path>,
        env: &[(&str, &str)],
        args: &[&str],
    ) -> Running {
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
            .arg(std::env::current_exe().unwrap())
            .args(args);
        command.stdin(stdin);
        let child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Running(child)
    }

    /// Sends `signal`, as `kill` names it.
    fn signal(&self, signal: &str) {
        let pid = self.0.id().to_string();
        let sent = std::process::Command::new("kill")
            .args([signal, &pid])
            .status()
            .unwrap();
        assert!(sent.success());
    }

    /// Its status once it exits, and how long that took from now.
    fn exit(&mut self) -> (ExitStatus, Duration) {
        let started = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return (status, started.elapsed());
            }
            assert!(
                started.elapsed() < DEADLINE,
                "still running after {DEADLINE:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Everything it wrote to stdout and stderr, once it has exited.
    fn output(&mut self) -> (String, String) {
        let mut out = String::new();
        let mut err = String::new();
        self.0
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        self.0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        (out, err)
    }
}

/// The service run with `passed`, expected to refuse: its exit and its stderr.
fn refused(passed: Passed) -> (ExitStatus, String) {
    let mut running = Running::start(passed, None, &[], &[]);
    let (status, _) = running.exit();
    let (_, err) = running.output();
    (status, err)
}

fn no_socket_exits_78() {
    let (status, err) = refused(Passed::None);
    assert_eq!(status.code(), Some(78));
    assert_eq!(
        err,
        "<3>stopped: LISTEN_FDS: names no socket for this process; a release build serves only on \
         the socket its socket unit passes\n"
    );
}

fn two_sockets_exit_78() {
    let socket = UnixListener::bind(short_path("two")).unwrap();
    let (status, err) = refused(Passed::Twice(socket.into()));
    assert_eq!(status.code(), Some(78));
    assert_eq!(err, "<3>stopped: LISTEN_FDS: must be one socket\n");
}

fn a_tcp_socket_exits_78() {
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let (status, err) = refused(Passed::Once(socket.into()));
    assert_eq!(status.code(), Some(78));
    assert_eq!(
        err,
        "<3>stopped: LISTEN_FDS: must be a Unix stream socket\n"
    );
}

fn a_datagram_socket_exits_78() {
    let socket = UnixDatagram::bind(short_path("dgram")).unwrap();
    let (status, err) = refused(Passed::Once(socket.into()));
    assert_eq!(status.code(), Some(78));
    assert_eq!(
        err,
        "<3>stopped: LISTEN_FDS: must be a Unix stream socket\n"
    );
}

fn a_connected_socket_exits_78() {
    let (socket, _other) = UnixStream::pair().unwrap();
    let (status, err) = refused(Passed::Once(socket.into()));
    assert_eq!(status.code(), Some(78));
    assert_eq!(
        err,
        "<3>stopped: LISTEN_FDS: must be a listening socket, as a socket unit without Accept=yes \
         passes\n"
    );
}

/// A listening socket and its path, and a notify socket bound to listen for READY=1.
fn passed() -> (PathBuf, UnixListener, PathBuf, UnixDatagram) {
    let path = short_path("http");
    let socket = UnixListener::bind(&path).unwrap();
    let notify_path = short_path("notify");
    let notify = UnixDatagram::bind(&notify_path).unwrap();
    notify.set_read_timeout(Some(DEADLINE)).unwrap();
    (path, socket, notify_path, notify)
}

/// What systemd's notify socket got: the service's one message.
fn notified(notify: &UnixDatagram) -> String {
    let mut buffer = [0; 256];
    let n = notify.recv(&mut buffer).unwrap();
    String::from_utf8(buffer[..n].to_vec()).unwrap()
}

/// `GET path` over the socket at `at`, and everything that came back.
fn get_unix(at: &Path, path: &str) -> String {
    let mut stream = UnixStream::connect(at).unwrap();
    stream.set_read_timeout(Some(DEADLINE)).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    answer
}

fn serves_and_stops_on_sigterm() {
    let (path, socket, notify_path, notify) = passed();
    let mut running = Running::start(Passed::Once(socket.into()), Some(&notify_path), &[], &[]);
    assert_eq!(notified(&notify), "READY=1\n");
    let answer = get_unix(&path, "/healthz");
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer:?}");
    running.signal("-TERM");
    let (status, _) = running.exit();
    assert_eq!(status.code(), Some(0));
    let (out, err) = running.output();
    assert_eq!(
        out,
        format!(
            "<6>listening on {}, host-test 0.1.0\n<6>shutting down\n",
            path.display()
        )
    );
    assert_eq!(err, "");
}

fn sigint_stops_it() {
    let (_, socket, notify_path, notify) = passed();
    let mut running = Running::start(Passed::Once(socket.into()), Some(&notify_path), &[], &[]);
    assert_eq!(notified(&notify), "READY=1\n");
    running.signal("-INT");
    assert_eq!(running.exit().0.code(), Some(0));
}

fn sigterm_at_ready_is_clean() {
    let (_, socket, notify_path, notify) = passed();
    let mut running = Running::start(Passed::Once(socket.into()), Some(&notify_path), &[], &[]);
    assert_eq!(notified(&notify), "READY=1\n");
    // No wait for the listening line: the signals were installed before READY=1 was sent.
    running.signal("-TERM");
    let (status, _) = running.exit();
    assert_eq!(status.code(), Some(0), "{status:?}");
}

/// Starts a `/stall` request, then SIGTERM once the service has it: the stop's exit, how long
/// the stop took, and what the request got.
fn stop_during_a_stalled_request(drain: &str) -> (ExitStatus, Duration, String) {
    let (path, socket, notify_path, notify) = passed();
    let env = [("HOST_TEST_DRAIN", drain)];
    let mut running = Running::start(Passed::Once(socket.into()), Some(&notify_path), &env, &[]);
    assert_eq!(notified(&notify), "READY=1\n");
    let request = thread::spawn(move || get_unix(&path, "/stall"));
    thread::sleep(Duration::from_millis(300));
    running.signal("-TERM");
    let (status, took) = running.exit();
    (status, took, request.join().unwrap())
}

fn until_done_waits() {
    let (status, took, answer) = stop_during_a_stalled_request("until-done");
    assert_eq!(status.code(), Some(0));
    assert!(took >= Duration::from_millis(900), "stopped after {took:?}");
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer:?}");
    assert!(answer.ends_with("finished"), "{answer:?}");
}

fn at_most_cuts() {
    let (status, took, answer) = stop_during_a_stalled_request("at-most-300ms");
    assert_eq!(status.code(), Some(0));
    assert!(took < Duration::from_millis(1000), "stopped after {took:?}");
    assert_eq!(answer, "");
}

#[cfg(debug_assertions)]
fn a_debug_build_serves_on_its_fallback_port() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    let mut running = Running::start(Passed::None, None, &[("HOST_TEST_PORT", &addr)], &[]);
    let started = Instant::now();
    let answer = loop {
        if let Ok(mut stream) = std::net::TcpStream::connect(&addr) {
            write!(
                stream,
                "GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut answer = String::new();
            let _ = stream.read_to_string(&mut answer);
            break answer;
        }
        assert!(started.elapsed() < DEADLINE, "never listened");
        thread::sleep(Duration::from_millis(10));
    };
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer:?}");
    running.signal("-TERM");
    assert_eq!(running.exit().0.code(), Some(0));
    let (out, _) = running.output();
    assert_eq!(
        out,
        format!("<6>listening on {addr}, host-test 0.1.0\n<6>shutting down\n")
    );
}

/// Run in this process on the fallback port, since dropping a `Serving` is the app's code and not
/// something a signal does. The runtime outlives the drop, so what closes the connection is the
/// server's own stop, not the runtime's end.
#[cfg(debug_assertions)]
fn a_dropped_serving_stops() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    let fallback = Fallback::loopback(host::LoopbackPort::parse(&addr).unwrap());
    let socket = Socket::from_process(fallback).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut client = runtime.block_on(async {
        let (listener, _) = socket.listen().await.unwrap();
        let mut serving = listener.serve(Router::new().route("/healthz", get(|| async {})));
        let connect = addr.clone();
        let answered = tokio::task::spawn_blocking(move || {
            let mut client = std::net::TcpStream::connect(&connect).unwrap();
            write!(client, "GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
            let mut head = Vec::new();
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") {
                assert_eq!(client.read(&mut byte).unwrap(), 1, "{head:?}");
                head.push(byte[0]);
            }
            assert!(head.starts_with(b"HTTP/1.1 200 OK\r\n"), "{head:?}");
            client
        });
        let client = tokio::select! {
            served = &mut serving => panic!("served ended on its own: {served:?}"),
            client = answered => client.unwrap(),
        };
        drop(serving);
        client
    });
    client.set_read_timeout(Some(DEADLINE)).unwrap();
    let read = client.read(&mut [0]);
    assert!(
        matches!(read, Ok(0)),
        "the kept-alive connection is still open: {read:?}"
    );
    assert!(
        std::net::TcpStream::connect(&addr).is_err(),
        "still listening"
    );
    drop(runtime);
}

/// The service run with `args` and `env` and no socket: its exit, stdout and stderr.
fn run(args: &[&str], env: &[(&str, &str)]) -> (ExitStatus, String, String) {
    let mut running = Running::start(Passed::None, None, env, args);
    let (status, _) = running.exit();
    let (out, err) = running.output();
    (status, out, err)
}

fn version_exits_0() {
    let (status, out, err) = run(&["--version"], &[]);
    assert_eq!(status.code(), Some(0));
    assert_eq!(out, "host-test 0.1.0\n");
    assert_eq!(err, "");
}

fn usage_exits_64() {
    for args in [&["--verison"][..], &["serve"], &["--version", "x"]] {
        let (status, out, err) = run(args, &[]);
        assert_eq!(status.code(), Some(64), "{args:?}");
        assert_eq!(out, "", "{args:?}");
        assert_eq!(err, "usage: host-test [--version]\n", "{args:?}");
    }
}

fn service_journal() {
    for env in [
        &[("HOST_TEST_LINES", "1")][..],
        &[("HOST_TEST_LINES", "1"), ("JOURNAL_STREAM", "8:1")],
    ] {
        let (status, out, err) = run(&[], env);
        assert_eq!(status.code(), Some(0));
        assert_eq!(out, "<6>news\n<4>refused\n", "{env:?}");
        assert_eq!(err, "<3>stopped\n", "{env:?}");
    }
}

fn command_journal() {
    let command = ("HOST_TEST_JOURNAL", "command");
    let (status, out, err) = run(&[], &[("HOST_TEST_LINES", "1"), command]);
    assert_eq!(status.code(), Some(0));
    assert_eq!(out, "");
    assert_eq!(err, "news\nrefused\nstopped\n");
    let (_, out, err) = run(
        &[],
        &[("HOST_TEST_LINES", "1"), command, ("JOURNAL_STREAM", "8:1")],
    );
    assert_eq!(out, "");
    assert_eq!(err, "<6>news\n<4>refused\n<3>stopped\n");
}

fn a_panic_is_quiet() {
    let (status, out, err) = run(&[], &[("HOST_TEST_PANIC", "1")]);
    assert_eq!(status.code(), Some(101));
    assert_eq!(out, "");
    assert_eq!(
        err,
        "<3>a thread panicked; its message and location are not logged\n"
    );
}
