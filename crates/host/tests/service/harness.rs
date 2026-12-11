//! How a check runs the service: as systemd runs one, under `sh`, which puts the socket a check
//! hands it at fd 3 and sets `LISTEN_FDS` and `LISTEN_PID` as systemd does, with a notify socket
//! the check reads for READY=1 and the service's other notices, and what it did.

use std::any::Any;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How long a check waits on the service before it fails.
pub const DEADLINE: Duration = Duration::from_secs(10);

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
}

/// This binary as the service, given `passed`, its READY=1 to `notify`, `env` besides, and
/// `args` after the program name, with its stdout and stderr piped to the check.
pub fn service_command(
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
pub struct Running {
    child: Child,
    /// How it was started, for [`Outcome`].
    command: String,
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
    pub fn spawn(mut command: std::process::Command) -> Running {
        let started = format!("{command:?}");
        let child = command.spawn().expect("starting the service");
        Running {
            child,
            command: started,
            signaled: None,
        }
    }

    pub fn start(
        passed: Passed,
        notify: Option<&Path>,
        env: &[(&str, &str)],
        args: &[&str],
    ) -> Running {
        Running::spawn(service_command(passed, notify, env, args))
    }

    /// Sends `signal`, as `kill` names it.
    pub fn signal(&mut self, signal: &str) {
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

    /// Waits for the service to send `expected` to `notify`, or gives what it did if it exits
    /// first. Fails the check with `otherwise` if it sends anything else, or nothing by the
    /// deadline.
    pub fn notified(
        &mut self,
        notify: &UnixDatagram,
        expected: &str,
        otherwise: &str,
    ) -> Result<(), Outcome> {
        let waited = Instant::now();
        let mut buffer = [0; 256];
        loop {
            // Before the read, so a notice the service sent before it exited is read first.
            let exited = self.child.try_wait().expect("waiting on the service");
            match notify.recv(&mut buffer) {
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
            match self.child.try_wait().expect("waiting on the service") {
                Some(status) => return self.outcome(status),
                None if waited.elapsed() >= DEADLINE => {
                    self.fail(format_args!("still running after {DEADLINE:?}"))
                }
                None => thread::sleep(POLL),
            }
        }
    }

    /// Kills the service, and fails the check with `why` and what the service did.
    fn fail(&mut self, why: fmt::Arguments<'_>) -> ! {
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
    Running::start(Passed::None, None, env, args).exit()
}

/// The service run with `passed`, expected to refuse it.
pub fn refused(passed: Passed) -> Outcome {
    Running::start(passed, None, &[], &[]).exit()
}

/// A notify socket bound at `path`, as systemd's is, for the service's READY=1 and its other
/// notices.
pub fn notify_socket(path: &Path) -> UnixDatagram {
    let notify = UnixDatagram::bind(path).expect("binding the notify socket");
    notify.set_read_timeout(Some(POLL)).expect("a read timeout");
    notify
}

/// The service passed a listening socket, from its READY=1 on.
pub struct Service {
    pub running: Running,
    /// The passed socket's path.
    pub socket: PathBuf,
    notify: UnixDatagram,
}

impl Service {
    /// The service with `env`, passed a socket to serve on, once it has sent READY=1.
    pub fn start(env: &[(&str, &str)]) -> Service {
        let socket = short_path("http");
        let listener = UnixListener::bind(&socket).expect("binding the passed socket");
        let notify_path = short_path("notify");
        let notify = notify_socket(&notify_path);
        let running = Running::start(Passed::Once(listener.into()), Some(&notify_path), env, &[]);
        let mut service = Service {
            running,
            socket,
            notify,
        };
        service.wait_for("READY=1\n", "the service never sent READY=1");
        service
    }

    /// Waits for the service to send `expected`, or fails the check with `otherwise`.
    pub fn wait_for(&mut self, expected: &str, otherwise: &str) {
        if let Err(outcome) = self.running.notified(&self.notify, expected, otherwise) {
            panic!("{otherwise}: it exited: {outcome:?}");
        }
    }

    /// `GET /stall` from a thread of its own, once the service holds the request. The thread
    /// returns what came back.
    pub fn stall(&mut self) -> JoinHandle<String> {
        let socket = self.socket.clone();
        let request = thread::spawn(move || get_unix(&socket, "/stall"));
        self.wait_for(
            "STALLING=1\n",
            "the /stall request never reached the service",
        );
        request
    }
}

/// `GET path` on `stream`, and what came back before the server closed it or the read timed
/// out. A read that fails ends the answer; the check asserts what arrived.
pub fn request(mut stream: impl Read + Write, path: &str) -> String {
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
pub fn get_unix(at: &Path, path: &str) -> String {
    let stream = UnixStream::connect(at)
        .unwrap_or_else(|error| panic!("connecting to {}: {error}", at.display()));
    stream
        .set_read_timeout(Some(DEADLINE))
        .expect("a read timeout");
    request(stream, path)
}

/// What a client thread returned, or a failure that quotes its panic and what the service did.
pub fn joined<T>(client: JoinHandle<T>, outcome: &Outcome) -> T {
    client.join().unwrap_or_else(|panic: Box<dyn Any + Send>| {
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("a panic with no message");
        panic!("the client failed: {message}: {outcome:?}")
    })
}
