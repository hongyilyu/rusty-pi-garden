use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroU16;
use std::os::unix::net::UnixListener as StdUnixListener;

use axum::Router;
use listenfd::ListenFd;
use socket2::SockRef;
use tokio::net::UnixListener;

use crate::serve::Serving;

/// The variable systemd passes the sockets in, which every [`Refusal`] names.
pub const LISTEN_FDS: &str = "LISTEN_FDS";

/// Where the server is to listen, found before the runtime starts.
///
/// A service listens on the one socket systemd passes the process (`LISTEN_FDS`), a Unix stream
/// socket that the service's socket unit holds at `/run/<service>/http.sock` (reeve D14, D66).
/// Outside a debug build's [`Fallback`], the service binds nothing of its own, and a request
/// that arrives while it starts or restarts waits in the socket's backlog rather than being
/// refused.
#[derive(Debug)]
pub struct Socket(Taken);

#[derive(Debug)]
enum Taken {
    /// The Unix stream socket systemd passed, already listening.
    Systemd(StdUnixListener),
    /// A debug build's port on 127.0.0.1.
    #[cfg(debug_assertions)]
    Loopback(LoopbackPort),
}

/// What a process that systemd passes no socket listens on instead: nothing, or in a debug
/// build, a port on 127.0.0.1.
///
/// An app builds one in a function of its own, split on its own `cfg(debug_assertions)`, and
/// calls [`Fallback::loopback`] only in its debug arm:
///
/// ```ignore
/// # struct Config { port: host::LoopbackPort }
/// #[cfg(debug_assertions)]
/// fn fallback(config: &Config) -> host::Fallback {
///     host::Fallback::loopback(config.port)
/// }
///
/// #[cfg(not(debug_assertions))]
/// fn fallback(_: &Config) -> host::Fallback {
///     host::Fallback::none()
/// }
/// ```
///
/// [`Fallback::none`] exists in every build, so an app whose own debug assertions a profile
/// turns off, while this crate keeps its own, still builds, as cameo's and herald's release lint
/// does. That binary still carries this crate's TCP code, which its `Fallback::none` never
/// reaches; only a build of this crate without debug assertions, such as a release, has none.
/// The reverse, an app with debug assertions on a build of this crate without them, fails
/// to build at `Fallback::loopback`, so no release of this crate binds a port. That is also why
/// the example is not a doctest: `cargo test --release` builds doctests with debug assertions
/// on.
#[derive(Debug, Clone, Copy)]
pub struct Fallback(Option<LoopbackPort>);

impl Fallback {
    /// No fallback: a process that systemd passes no socket refuses to start.
    pub const fn none() -> Fallback {
        Fallback(None)
    }

    /// `port` on 127.0.0.1. Only a debug build of this crate has it.
    #[cfg(debug_assertions)]
    pub const fn loopback(port: LoopbackPort) -> Fallback {
        Fallback(Some(port))
    }
}

/// A port on `127.0.0.1`, the only address a debug build listens on. The type holds only the
/// port, never 0, so nothing can make it another address or a port the OS picks.
///
/// The variable that names a debug build's port, such as `BIND_ADDR`, is the app's: its config
/// reads it and parses it with [`LoopbackPort::parse`]. The garden's rule for it, and for any
/// other debug-only variable, is that a release build does not look: it has no field for one and
/// never reads it, so a release started with one set ignores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopbackPort(NonZeroU16);

impl LoopbackPort {
    /// `port` on 127.0.0.1, such as the app's default.
    pub const fn new(port: NonZeroU16) -> LoopbackPort {
        LoopbackPort(port)
    }

    /// `raw` as exactly `127.0.0.1:<port>`, the port written in ASCII digits only, from 1 to
    /// 65535. `u16`'s own parse would also take a leading `+`. The app words the refusal, since
    /// its line names its variable and its default port.
    pub fn parse(raw: &str) -> Result<LoopbackPort, NotLoopbackPort> {
        let digits = raw
            .strip_prefix("127.0.0.1:")
            .ok_or(NotLoopbackPort::NotLoopback)?;
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(NotLoopbackPort::Port);
        }
        digits
            .parse()
            .map(LoopbackPort)
            .map_err(|_| NotLoopbackPort::Port)
    }

    /// The port.
    pub const fn port(self) -> NonZeroU16 {
        self.0
    }

    /// `127.0.0.1:<port>`, the address to bind.
    pub fn addr(self) -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, self.0.get()))
    }
}

/// Why [`LoopbackPort::parse`] refused a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotLoopbackPort {
    /// It does not start `127.0.0.1:`, such as `localhost:3900`, `0.0.0.0:3900`, or
    /// `[::1]:3900`.
    NotLoopback,
    /// What follows `127.0.0.1:` is not a port from 1 to 65535 in ASCII digits.
    Port,
}

/// Why the sockets systemd passed cannot be served on. Each is a host setup that a restart
/// cannot fix, so an app exits [`crate::Exit::Config`] for every one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// No socket, and no [`Fallback`].
    NoSocket,
    /// More than one socket.
    Several,
    /// The one socket is not a Unix stream socket.
    NotUnixStream,
    /// The one socket is a Unix stream socket that is not listening, as a socket unit with
    /// `Accept=yes` passes.
    NotListening,
}

impl Refusal {
    /// Why, in words that name [`LISTEN_FDS`]'s socket and quote nothing from the environment.
    pub const fn reason(self) -> &'static str {
        match self {
            Refusal::NoSocket => {
                "names no socket for this process; a release build serves only on the socket its \
                 socket unit passes"
            }
            Refusal::Several => "must be one socket",
            Refusal::NotUnixStream => "must be a Unix stream socket",
            Refusal::NotListening => {
                "must be a listening socket, as a socket unit without Accept=yes passes"
            }
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{LISTEN_FDS}: {}", self.reason())
    }
}

impl std::error::Error for Refusal {}

impl Socket {
    /// The socket systemd passed this process, or else `fallback`. When `LISTEN_FDS` is a
    /// number, listenfd unsets it and `LISTEN_PID`, so this runs before any thread starts, and a
    /// process the service starts does not take the socket for its own.
    ///
    /// What counts as passed is listenfd's reading of the environment. `LISTEN_FDS` unset, `0`,
    /// or not a number, or `LISTEN_PID` naming another process, passes no socket. An unset
    /// `LISTEN_PID` is accepted, and `LISTEN_FDS_FIRST_FD` moves the first fd from 3. The checks
    /// of kind and of listening apply to whichever fd that names.
    pub fn from_process(fallback: Fallback) -> Result<Socket, Refusal> {
        Socket::from_passed(ListenFd::from_env(), fallback)
    }

    /// The one socket in `passed`, or `fallback` when it holds none.
    fn from_passed(mut passed: ListenFd, fallback: Fallback) -> Result<Socket, Refusal> {
        match passed.len() {
            0 => match fallback.0 {
                #[cfg(debug_assertions)]
                Some(port) => Ok(Socket(Taken::Loopback(port))),
                _ => Err(Refusal::NoSocket),
            },
            1 => {
                let listener = passed
                    .take_unix_listener(0)
                    .ok()
                    .flatten()
                    .ok_or(Refusal::NotUnixStream)?;
                if !SockRef::from(&listener).is_listener().unwrap_or(false) {
                    return Err(Refusal::NotListening);
                }
                Ok(Socket(Taken::Systemd(listener)))
            }
            _ => Err(Refusal::Several),
        }
    }

    /// Serves `app` on the socket, from the [`Serving`]'s first poll until [`Serving::stop`],
    /// and says where, for the app's `listening` line: the socket systemd passed, or a debug
    /// build's port, bound here, so a bind that fails, fails before READY=1. Inside a tokio
    /// runtime.
    ///
    /// The order an app keeps, which reeve's `Type=notify` unit relies on (reeve D66, D93):
    ///
    /// 1. The app's router, and whatever else it needs to answer, so a start fails for a
    ///    release that cannot get that far.
    /// 2. [`crate::Signals::install`], so neither SIGTERM nor SIGINT can arrive unwatched once
    ///    systemd sees the service ready.
    /// 3. `Socket::serve`, then [`crate::ready`], then the app's `listening` line.
    /// 4. A wait on `&mut serving` beside [`crate::Signals::recv`] and whatever else stops the
    ///    app, such as a worker's end, which the app supervises itself. The server takes no
    ///    connection before this first polls it. Until then each waits in the socket's backlog.
    /// 5. [`Serving::stop`], with the app's [`crate::Drain`].
    pub async fn serve(self, app: Router) -> Result<(Serving, ListenAt), ListenError> {
        match self.0 {
            Taken::Systemd(listener) => {
                let at = listener.local_addr().map_err(ListenError::Socket)?;
                let at = ListenAt(match at.as_pathname() {
                    Some(path) => path.display().to_string(),
                    None => "an unnamed Unix socket".to_owned(),
                });
                listener
                    .set_nonblocking(true)
                    .map_err(ListenError::Socket)?;
                let listener = UnixListener::from_std(listener).map_err(ListenError::Socket)?;
                Ok((Serving::new(listener, app), at))
            }
            #[cfg(debug_assertions)]
            Taken::Loopback(port) => {
                let listener = tokio::net::TcpListener::bind(port.addr())
                    .await
                    .map_err(ListenError::Bind)?;
                let at = listener.local_addr().map_err(ListenError::Bind)?;
                Ok((Serving::new(listener, app), ListenAt(at.to_string())))
            }
        }
    }
}

/// Why [`Socket::serve`] could not serve on the socket. Neither is the host's setup, so an app
/// exits [`crate::Exit::Failure`] for both, and systemd tries again.
#[derive(Debug)]
pub enum ListenError {
    /// The socket systemd passed could not be served on.
    Socket(io::Error),
    /// A debug build's port could not be bound, such as one in use, or its address read. Only a
    /// debug build of this crate makes one, but the variant is in every build, so an app's match
    /// on it builds whatever its own debug assertions are.
    Bind(io::Error),
}

impl fmt::Display for ListenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ListenError::Socket(error) => write!(f, "taking the socket systemd passed: {error}"),
            ListenError::Bind(error) => write!(f, "binding the loopback port: {error}"),
        }
    }
}

impl std::error::Error for ListenError {}

/// Where the server listens, for the app's `listening` line: the socket's path, or a debug
/// build's address. Only [`Socket::serve`] makes one, from the socket itself, so the line can
/// quote nothing a request sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenAt(String);

impl ListenAt {
    /// The socket at `path`, for an app's own test of its `listening` line.
    #[cfg(feature = "test-support")]
    pub fn socket(path: &str) -> ListenAt {
        ListenAt(path.to_owned())
    }
}

impl fmt::Display for ListenAt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_no_socket_passed_only_a_fallback_serves() {
        let refused = Socket::from_passed(ListenFd::empty(), Fallback::none()).unwrap_err();
        assert_eq!(refused, Refusal::NoSocket);
        assert_eq!(
            refused.to_string(),
            "LISTEN_FDS: names no socket for this process; a release build serves only on the \
             socket its socket unit passes"
        );
        #[cfg(debug_assertions)]
        {
            let port = LoopbackPort::new(NonZeroU16::new(3900).unwrap());
            let socket = Socket::from_passed(ListenFd::empty(), Fallback::loopback(port)).unwrap();
            assert!(matches!(socket.0, Taken::Loopback(p) if p == port));
        }
    }

    #[test]
    fn a_loopback_port_is_exactly_127_0_0_1_and_a_port_in_digits() {
        let port = LoopbackPort::parse("127.0.0.1:3940").unwrap();
        assert_eq!(port.port().get(), 3940);
        assert_eq!(port.addr().to_string(), "127.0.0.1:3940");
        for (raw, refused) in [
            ("localhost:3940", NotLoopbackPort::NotLoopback),
            ("0.0.0.0:3940", NotLoopbackPort::NotLoopback),
            ("[::1]:3940", NotLoopbackPort::NotLoopback),
            ("127.0.0.2:3940", NotLoopbackPort::NotLoopback),
            ("127.0.0.1:+3940", NotLoopbackPort::Port),
            ("127.0.0.1: 3940", NotLoopbackPort::Port),
            ("127.0.0.1:", NotLoopbackPort::Port),
            ("127.0.0.1:0", NotLoopbackPort::Port),
            ("127.0.0.1:65536", NotLoopbackPort::Port),
            ("127.0.0.1:3940/", NotLoopbackPort::Port),
        ] {
            assert_eq!(LoopbackPort::parse(raw), Err(refused), "{raw:?}");
        }
    }
}
