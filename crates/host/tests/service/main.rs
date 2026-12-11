//! The crate as a service uses it, run as systemd runs one.
//!
//! This test is its own small service, in `app`, built on the crate the way an app is, and the
//! checks that run it, here and in `harness`. Run with `HOST_TEST_ROLE=service`, it is the
//! service. Run any other way, as `cargo test` runs it, it starts itself again as that service,
//! once for each check, and checks what it does.

mod app;
mod harness;

use std::fmt;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::process::ExitCode;
use std::time::Duration;

use harness::{
    DEADLINE, Passed, Running, Service, get_unix, joined, refused, run, run_dir, service_command,
    short_path,
};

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
        return app::main().into();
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
        (
            "a second SIGTERM cuts the drain of an app that awaits Signals::recv again",
            a_second_signal_can_cut_the_drain,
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

/// What the service writes when it has served at `at` and stopped on a signal.
fn served_lines(at: impl fmt::Display) -> String {
    format!(
        "<6>listening on {at}, host-test {}\n<6>shutting down\n",
        env!("CARGO_PKG_VERSION")
    )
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

fn serves_and_stops_on_sigterm() {
    let mut service = Service::start(&[]);
    let answer = get_unix(&service.socket, "/healthz");
    service.running.signal("-TERM");
    let outcome = service.running.exit();
    assert!(
        answer.starts_with("HTTP/1.1 200 OK\r\n"),
        "{answer:?}, {outcome:?}"
    );
    outcome.wrote(0, &served_lines(service.socket.display()), "");
}

fn sigint_stops_it() {
    let mut service = Service::start(&[]);
    service.running.signal("-INT");
    let outcome = service.running.exit();
    assert_eq!(outcome.status.code(), Some(0), "{outcome:?}");
}

/// The service sends itself SIGTERM as soon as READY=1 is out, while nothing awaits
/// `Signals::recv`, so the signal kills it unless the handlers were installed before.
fn sigterm_at_ready_is_clean() {
    let mut service = Service::start(&[("HOST_TEST_SCENARIO", "term-at-ready")]);
    let outcome = service.running.exit();
    outcome.wrote(0, &served_lines(service.socket.display()), "");
}

fn until_done_waits() {
    let mut service = Service::start(&[
        ("HOST_TEST_SCENARIO", "until-done"),
        ("HOST_TEST_STALL", "1s"),
    ]);
    let request = service.stall();
    service.running.signal("-TERM");
    service.wait_for("STOPPING=1\n", "the service never announced its stop");
    // The second lands during the stop, where ruling 1 has it ignored.
    service.running.signal("-TERM");
    let outcome = service.running.exit();
    let answer = joined(request, &outcome);
    assert_eq!(outcome.status.code(), Some(0), "{outcome:?}");
    assert!(answer.ends_with("finished"), "{answer:?}, {outcome:?}");
}

/// The stall outlasts [`DEADLINE`], so a second signal that never reaches the app fails at it.
fn a_second_signal_can_cut_the_drain() {
    let mut service = Service::start(&[
        ("HOST_TEST_SCENARIO", "second-signal-cuts"),
        ("HOST_TEST_STALL", "30s"),
    ]);
    let request = service.stall();
    service.running.signal("-TERM");
    service.wait_for("STOPPING=1\n", "the service never announced its stop");
    service.running.signal("-TERM");
    let outcome = service.running.exit();
    let answer = joined(request, &outcome);
    assert_eq!(outcome.status.code(), Some(0), "{outcome:?}");
    assert_eq!(answer, "", "{outcome:?}");
}

/// The stall outlasts [`DEADLINE`], so a drain that never cuts fails at it.
fn at_most_cuts() {
    let mut service = Service::start(&[
        ("HOST_TEST_SCENARIO", "at-most-300ms"),
        ("HOST_TEST_STALL", "30s"),
    ]);
    let request = service.stall();
    service.running.signal("-TERM");
    let outcome = service.running.exit();
    let answer = joined(request, &outcome);
    assert_eq!(outcome.status.code(), Some(0), "{outcome:?}");
    assert_eq!(answer, "", "{outcome:?}");
    assert!(
        outcome
            .took
            .is_some_and(|took| took >= Duration::from_millis(250)),
        "{outcome:?}"
    );
}

/// The limit outlasts [`DEADLINE`], so a stop that always waits the whole limit fails at it.
fn at_most_lets_a_request_finish() {
    let mut service = Service::start(&[
        ("HOST_TEST_SCENARIO", "at-most-60s"),
        ("HOST_TEST_STALL", "1s"),
    ]);
    let request = service.stall();
    service.running.signal("-TERM");
    let outcome = service.running.exit();
    let answer = joined(request, &outcome);
    assert_eq!(outcome.status.code(), Some(0), "{outcome:?}");
    assert!(answer.ends_with("finished"), "{answer:?}, {outcome:?}");
}

/// On SIGTERM the service drops its `Serving` without a stop, and a kept-alive connection must
/// close: dropping it stops the server as `Serving::stop` does.
fn a_dropped_serving_stops() {
    let mut service = Service::start(&[("HOST_TEST_SCENARIO", "drop")]);
    let mut client = UnixStream::connect(&service.socket)
        .unwrap_or_else(|error| panic!("connecting to {}: {error}", service.socket.display()));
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
    service.running.signal("-TERM");
    service.wait_for("STOPPING=1\n", "the service never announced its stop");
    let after = client.read(&mut byte);
    service.running.signal("-TERM");
    let outcome = service.running.exit();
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

/// Another process can take the port picked here before the service binds it, so a bind that
/// fails is tried again on a new port, 3 times in all.
#[cfg(debug_assertions)]
fn a_debug_build_serves_on_its_fallback_port() {
    let notify_path = short_path("notify");
    let notify = harness::notify_socket(&notify_path);
    let mut tries = 1;
    let (mut running, addr) = loop {
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|picked| picked.local_addr())
            .expect("a free port")
            .port();
        let addr = format!("127.0.0.1:{port}");
        let env = [("HOST_TEST_PORT", addr.as_str())];
        let mut running = Running::start(Passed::None, Some(&notify_path), &env, &[]);
        let otherwise = "the service never sent READY=1";
        match running.notified(&notify, "READY=1\n", otherwise) {
            Ok(()) => break (running, addr),
            Err(lost)
                if tries < 3
                    && lost.status.code() == Some(1)
                    && lost
                        .err
                        .starts_with("<3>stopped: serve: binding the loopback port: ") =>
            {
                tries += 1;
            }
            Err(outcome) => panic!("{otherwise}: it exited: {outcome:?}"),
        }
    };
    let stream = std::net::TcpStream::connect(&addr)
        .unwrap_or_else(|error| panic!("connecting to {addr}: {error}"));
    stream
        .set_read_timeout(Some(DEADLINE))
        .expect("a read timeout");
    let answer = harness::request(stream, "/healthz");
    running.signal("-TERM");
    let outcome = running.exit();
    assert!(
        answer.starts_with("HTTP/1.1 200 OK\r\n"),
        "{answer:?}, {outcome:?}"
    );
    outcome.wrote(0, &served_lines(&addr), "");
}

fn service_journal() {
    for env in [
        &[("HOST_TEST_SCENARIO", "lines")][..],
        &[("HOST_TEST_SCENARIO", "lines"), ("JOURNAL_STREAM", "8:1")],
    ] {
        run(&[], env).wrote(0, "<6>news\n<4>refused\n", "<3>stopped\n");
    }
}

fn command_journal() {
    let lines = ("HOST_TEST_SCENARIO", "lines");
    let command = ("HOST_TEST_JOURNAL", "command");
    run(&[], &[lines, command]).wrote(0, "", "news\nrefused\nstopped\n");
    run(&[], &[lines, command, ("JOURNAL_STREAM", "8:1")]).wrote(
        0,
        "",
        "<6>news\n<4>refused\n<3>stopped\n",
    );
}

/// Both journals, with stdout and stderr on `/dev/full`, where every write fails.
fn an_unwritable_line_is_dropped() {
    for env in [
        &[("HOST_TEST_SCENARIO", "lines")][..],
        &[
            ("HOST_TEST_SCENARIO", "lines"),
            ("HOST_TEST_JOURNAL", "command"),
        ],
    ] {
        let full = || {
            std::fs::File::options()
                .write(true)
                .open("/dev/full")
                .expect("opening /dev/full")
        };
        let mut command = service_command(Passed::None, None, env, &[]);
        command.stdout(full()).stderr(full());
        let outcome = Running::spawn(command).exit();
        assert_eq!(outcome.status.code(), Some(0), "{outcome:?}");
    }
}

fn a_panic_is_quiet() {
    run(&[], &[("HOST_TEST_SCENARIO", "panic")]).wrote(
        101,
        "",
        "<3>a thread panicked; its message and location are not logged\n",
    );
}
