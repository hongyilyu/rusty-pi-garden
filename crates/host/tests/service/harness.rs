//! How a check runs the service: as systemd runs one, under `sh`, which puts the socket a check
//! hands it at fd 3 and sets `LISTEN_FDS` and `LISTEN_PID` as systemd does, with a notify socket
//! the check reads for READY=1 and the service's other notices, and what it did.

use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use socket2::{Domain, SockAddr, Type};

/// How long a check waits on the service before it fails.
pub const DEADLINE: Duration = Duration::from_secs(10);

/// How long [`Running::stays_running`] watches the service. A check that holds a stop this long
/// pins that the stop waits at least this long: one that ends within it, such as a drain cut
/// short or one a second signal ends, fails, and one that ends later passes.
const HOLD: Duration = Duration::from_secs(1);

/// How long the `/stall` client waits for its answer: longer than the longest chain of waits a
/// check makes while it holds the request, about 41 s (a [`DEADLINE`] each for STALLING=1,
/// STOPPING=1, the refused connect, and the exit, and a [`HOLD`]). So the check's own deadline
/// always fires first, and the client never ends the request itself.
const STALL_READ: Duration = Duration::from_secs(60);

/// How often a check looks again while it waits.
const POLL: Duration = Duration::from_millis(10);

/// The folder of this run's sockets, which the run removes when its checks end.
pub fn run_dir() -> PathBuf {
    std::env::temp_dir().join(format!("host-test-{}", std::process::id()))
}

/// A path in [`run_dir`] new to this run, short enough for a Unix socket.
pub fn short_path(kind: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    run_dir().join(format!("{kind}-{n}.sock"))
}

/// What a check passes the service, as systemd passes sockets in `LISTEN_FDS`.
pub enum Passed {
    /// No socket, and no `LISTEN_FDS`.
    None,
    /// The socket at fd 3.
    Once(OwnedFd),
    /// The same socket at fd 3 and fd 4.
    Twice(OwnedFd),
    /// The socket at fd 3, with `LISTEN_PID` naming pid 1, another process.
    OtherPid(OwnedFd),
}

/// This binary as the service, given `passed`, `env` besides, and `args` after the program name,
/// with its stdout and stderr piped to the check.
pub fn service_command(
    passed: Passed,
    env: &[(&str, &str)],
    args: &[&str],
) -> std::process::Command {
    let mut command = std::process::Command::new("sh");
    command
        .env_clear()
        .env("HOST_TEST_ROLE", "service")
        .envs(env.iter().copied());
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
        Passed::OtherPid(socket) => (
            r#"exec 3<&0 0</dev/null; LISTEN_PID=1 LISTEN_FDS=1 exec "$0" "$@""#,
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
pub struct Running {
    child: Child,
    /// How it was started, for [`Outcome`].
    command: String,
    /// The socket its `NOTIFY_SOCKET` names, which the check reads.
    notify: UnixDatagram,
    /// When the check sent its first signal.
    signaled: Option<Instant>,
}

/// What the service did. Its `Debug` goes into every assertion a check makes on it.
#[derive(Debug)]
pub struct Outcome {
    #[expect(dead_code, reason = "read through Debug, in the assertions' messages")]
    command: String,
    pub status: ExitStatus,
    /// From the check's first signal to the service's exit, or to its kill when the check
    /// failed. `None` when the check sent no signal.
    pub took: Option<Duration>,
    pub out: String,
    pub err: String,
}

impl Outcome {
    /// Fails the check unless the service exited `code` having written exactly `out` and `err`.
    pub fn wrote(&self, code: i32, out: &str, err: &str) {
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
    /// Starts `command` with a notify socket of its own, as systemd starts a `Type=notify`
    /// unit. `command` holds this process's copy of any socket it passes, and goes with this
    /// call, so once the service closes its own, a connection to the socket is refused.
    pub fn spawn(mut command: std::process::Command) -> Running {
        let path = short_path("notify");
        let notify = UnixDatagram::bind(&path).expect("binding the notify socket");
        notify.set_read_timeout(Some(POLL)).expect("a read timeout");
        command.env("NOTIFY_SOCKET", &path);
        let started = format!("{command:?}");
        let child = command.spawn().expect("starting the service");
        Running {
            child,
            command: started,
            notify,
            signaled: None,
        }
    }

    pub fn start(passed: Passed, env: &[(&str, &str)], args: &[&str]) -> Running {
        Running::spawn(service_command(passed, env, args))
    }

    /// Sends `signal`, as `kill` names it, to the service, which must still be running. Once it
    /// has been reaped its pid can be another process's, so the check fails instead.
    pub fn signal(&mut self, signal: &str) {
        self.running(format_args!("before kill {signal}"));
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

    /// Fails the check if the service exits within [`HOLD`] from now, `when` naming the step.
    pub fn stays_running(&mut self, when: &str) {
        let held = Instant::now();
        loop {
            self.running(format_args!("{when}"));
            if held.elapsed() >= HOLD {
                return;
            }
            thread::sleep(POLL);
        }
    }

    /// Fails the check if the service has exited, `when` naming the step.
    fn running(&mut self, when: fmt::Arguments<'_>) {
        if self.exited().is_some() {
            self.fail(format_args!("it had already exited {when}"));
        }
    }

    /// Its status once it has exited. `Child::try_wait` keeps returning the status of a child it
    /// has reaped, so this stays `Some` from then on.
    fn exited(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().expect("waiting on the service")
    }

    /// Waits for the service to send `expected` to its notify socket, or gives what it did if it
    /// exits first. Fails the check with `otherwise` if it sends anything else, or nothing by
    /// the deadline.
    pub fn notified(&mut self, expected: &str, otherwise: &str) -> Result<(), Outcome> {
        let waited = Instant::now();
        let mut buffer = [0; 256];
        loop {
            // Before the read, so a notice the service sent before it exited is read first.
            let exited = self.exited();
            match self.notify.recv(&mut buffer) {
                Ok(n) if buffer[..n] == *expected.as_bytes() => return Ok(()),
                Ok(n) => self.fail(format_args!(
                    "{otherwise}: it sent {:?}",
                    String::from_utf8_lossy(&buffer[..n])
                )),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => self.fail(format_args!("{otherwise}: {error}")),
            }
            match exited {
                Some(status) => return Err(self.outcome(status)),
                None if waited.elapsed() >= DEADLINE => {
                    self.fail(format_args!("{otherwise}: nothing after {DEADLINE:?}"))
                }
                None => {}
            }
        }
    }

    /// What it did once it exits, which the check fails at if it runs past [`DEADLINE`].
    pub fn exit(&mut self) -> Outcome {
        let waited = Instant::now();
        loop {
            match self.exited() {
                Some(status) => return self.outcome(status),
                None if waited.elapsed() >= DEADLINE => {
                    self.fail(format_args!("still running after {DEADLINE:?}"))
                }
                None => thread::sleep(POLL),
            }
        }
    }

    /// Kills the service, and fails the check with `why` and what the service did.
    pub fn fail(&mut self, why: fmt::Arguments<'_>) -> ! {
        let _ = self.child.kill();
        let status = self.child.wait().expect("waiting on the service");
        let outcome = self.outcome(status);
        panic!("{why}: {outcome:?}");
    }

    fn outcome(&mut self, status: ExitStatus) -> Outcome {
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
            took: self.signaled.map(|since| since.elapsed()),
            out,
            err,
        }
    }
}

/// The service run with `args` and `env` and no socket.
pub fn run(args: &[&str], env: &[(&str, &str)]) -> Outcome {
    Running::start(Passed::None, env, args).exit()
}

/// The service run with `passed`, expected to refuse it.
pub fn refused(passed: Passed) -> Outcome {
    Running::start(passed, &[], &[]).exit()
}

/// The service passed a listening socket, from its READY=1 on.
pub struct Service {
    pub running: Running,
    /// The passed socket's path.
    pub socket: PathBuf,
    /// Where `/stall` waits for the check's release.
    release: PathBuf,
}

impl Service {
    /// The service with `env`, passed a socket to serve on, once it has sent READY=1.
    pub fn start(env: &[(&str, &str)]) -> Service {
        let socket = short_path("http");
        let listener = UnixListener::bind(&socket).expect("binding the passed socket");
        let release = short_path("release");
        let mut command = service_command(Passed::Once(listener.into()), env, &[]);
        command.env("HOST_TEST_RELEASE", &release);
        let mut service = Service {
            running: Running::spawn(command),
            socket,
            release,
        };
        service.wait_for("READY=1\n", "the service never sent READY=1");
        service
    }

    /// Waits for the service to send `expected`, or fails the check with `otherwise`.
    pub fn wait_for(&mut self, expected: &str, otherwise: &str) {
        if let Err(outcome) = self.running.notified(expected, otherwise) {
            panic!("{otherwise}: it exited: {outcome:?}");
        }
    }

    /// Waits until the service's stop has begun: it has announced STOPPING=1, and a new
    /// connection to its socket is refused. axum drops its listener once the stop begins, before
    /// it drains (axum 0.8.9 `src/serve/mod.rs`, `WithGracefulShutdown::run`).
    pub fn stopping(&mut self) {
        self.wait_for("STOPPING=1\n", "the service never announced its stop");
        let waited = Instant::now();
        loop {
            match listening(&self.socket) {
                Ok(false) => return,
                Ok(true) if waited.elapsed() < DEADLINE => thread::sleep(POLL),
                Ok(true) => self.running.fail(format_args!(
                    "its socket still listened {DEADLINE:?} after STOPPING=1"
                )),
                Err(error) => self.running.fail(format_args!(
                    "connecting to {}: {error}",
                    self.socket.display()
                )),
            }
        }
    }

    /// A new connection to the passed socket, whose reads time out at the deadline.
    pub fn connect(&mut self) -> UnixStream {
        self.connect_for(DEADLINE)
    }

    /// A new connection to the passed socket, whose reads time out after `read`. A connect that
    /// fails, fails the check.
    fn connect_for(&mut self, read: Duration) -> UnixStream {
        let connected = UnixStream::connect(&self.socket).and_then(|stream| {
            stream.set_read_timeout(Some(read))?;
            Ok(stream)
        });
        connected.unwrap_or_else(|error| {
            self.running.fail(format_args!(
                "connecting to {}: {error}",
                self.socket.display()
            ))
        })
    }

    /// `GET path`, and what came back.
    pub fn get(&mut self, path: &str) -> String {
        let stream = self.connect();
        request(stream, path).unwrap_or_else(|error| {
            self.running
                .fail(format_args!("sending GET {path}: {error}"))
        })
    }

    /// `GET /stall` from a thread of its own, once the service holds the request, which it does
    /// until [`Service::release`]. The thread returns what came back.
    ///
    /// The check connects before the thread starts, so a connect that fails, fails the check at
    /// once. The read waits up to [`STALL_READ`].
    pub fn stall(&mut self) -> JoinHandle<io::Result<String>> {
        let stream = self.connect_for(STALL_READ);
        let request = thread::spawn(move || request(stream, "/stall"));
        self.wait_for(
            "STALLING=1\n",
            "the /stall request never reached the service",
        );
        request
    }

    /// Lets `/stall` answer. The service bound the socket `/stall` reads before READY=1, so the
    /// release waits there until `/stall` reads it.
    pub fn release(&mut self) {
        let sent = UnixDatagram::unbound().and_then(|out| out.send_to(b"release", &self.release));
        if let Err(error) = sent {
            self.running.fail(format_args!("releasing /stall: {error}"));
        }
    }
}

/// Whether the socket at `at` still listens, asked by a connect that never waits, so a listener
/// nothing accepts from cannot hold the check once its backlog fills. A connect the backlog
/// takes, or one a full backlog turns away (`EAGAIN`, never `EINPROGRESS`, for a Unix stream
/// socket), means it listens, and a refused one that it is gone.
fn listening(at: &Path) -> io::Result<bool> {
    let probe = socket2::Socket::new(Domain::UNIX, Type::STREAM.nonblocking(), None)?;
    match probe.connect(&SockAddr::unix(at)?) {
        Ok(()) => Ok(true),
        Err(error) => match error.kind() {
            io::ErrorKind::WouldBlock => Ok(true),
            io::ErrorKind::ConnectionRefused => Ok(false),
            _ => Err(error),
        },
    }
}

/// `GET path` on `stream`, and what came back before the server closed it or the read timed
/// out. A read that fails ends the answer; the check asserts what arrived.
pub fn request(mut stream: impl Read + Write, path: &str) -> io::Result<String> {
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )?;
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    Ok(answer)
}

/// What a client thread's request got back, or a failure that quotes why it got nothing and
/// what the service did.
pub fn joined(client: JoinHandle<io::Result<String>>, outcome: &Outcome) -> String {
    let answer = client
        .join()
        .unwrap_or_else(|_| panic!("the client thread panicked: {outcome:?}"));
    answer.unwrap_or_else(|error| panic!("the request failed: {error}: {outcome:?}"))
}
