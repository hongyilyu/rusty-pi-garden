use std::fmt;
use std::future::{Future, IntoFuture, poll_fn};
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::serve::Listener;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::oneshot;

/// SIGTERM, which systemd sends to stop the service, and SIGINT, a terminal's Ctrl-C.
pub struct Signals {
    terminate: Signal,
    interrupt: Signal,
}

impl Signals {
    /// Watches for both, from now on. Inside a tokio runtime. An error is the OS's, which a
    /// restart may pass, so an app exits [`crate::Exit::Failure`] for it.
    ///
    /// tokio keeps a handler for each signal from now until the process ends, even once the
    /// `Signals` is dropped. So a second SIGTERM or SIGINT during the stop is ignored, and an app
    /// that wants it to cut the drain awaits [`Signals::recv`] again itself.
    pub fn install() -> io::Result<Signals> {
        Ok(Signals {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    /// Waits for the next SIGTERM or SIGINT.
    pub async fn recv(&mut self) {
        poll_fn(|cx| {
            if self.terminate.poll_recv(cx).is_ready() || self.interrupt.poll_recv(cx).is_ready() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

/// Tells systemd the service is ready (`READY=1`). Without `NOTIFY_SOCKET`, as in a local run,
/// it does nothing. An error is the OS's, so an app exits [`crate::Exit::Failure`] for it.
///
/// It takes the [`Signals`] so a service cannot report ready before it watches for the stop.
pub fn ready(_: &Signals) -> io::Result<()> {
    sd_notify::notify(&[sd_notify::NotifyState::Ready])
}

/// How long the requests in progress get to finish once the server stops taking new ones.
///
/// The drain bounds connections only. Dropping the app's runtime afterwards still waits, without
/// limit, for its `spawn_blocking` work; the runtime is the app's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drain {
    /// Until every one finishes. A request stalled part way holds the stop until it ends, or
    /// until systemd's `TimeoutStopSec` kills the process (90 s in reeve's unit).
    UntilDone,
    /// At most this long. hyper has no timer under `axum::serve`, so this is what cuts a client
    /// that never finishes its request. A request still open then is dropped with the runtime.
    AtMost(Duration),
}

type Served = Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;

/// A server serving, from its first poll until [`Serving::stop`] ends it. [`crate::Socket::serve`]
/// makes one.
///
/// An app selects on it beside its signals and its workers. Awaited, it resolves only if the
/// server stops on its own: with the error that stopped it, or, when it ended without one, an
/// error that says it stopped on its own. axum 0.8 documents that its server never does: it ends
/// only after the stop. So an app's arm for it is there for the shape of the select, and maps the
/// error to [`crate::Exit::Failure`]. A server that stopped while the service still runs is never
/// a clean exit, which `Restart=on-failure` would leave down.
///
/// It resolves at most once. Polled again after that, it stays pending, and [`Serving::stop`] on
/// it returns `Ok(())` at once, since no server is left to stop.
pub struct Serving {
    stop: oneshot::Sender<()>,
    /// `None` once it has resolved.
    served: Option<Served>,
}

impl Serving {
    /// `app` served on `listener`, from the first poll until the stop.
    pub(crate) fn new<L>(listener: L, app: Router) -> Serving
    where
        L: Listener,
        L::Addr: fmt::Debug,
    {
        // The wait ends on a send, or on the sender dropped unsent, so dropping a `Serving`
        // without `stop` stops the server too.
        let (stop, stopping) = oneshot::channel();
        let stopped = async move {
            let _ = stopping.await;
        };
        let served = axum::serve(listener, app)
            .with_graceful_shutdown(stopped)
            .into_future();
        Serving {
            stop,
            served: Some(Box::pin(served)),
        }
    }

    /// Stops taking new connections, lets the requests in progress finish within `drain`, and
    /// returns serve's own result when they finish in time, or `Ok` when the drain runs out. On a
    /// `Serving` that has already resolved, no server is left, so it returns `Ok(())` at once.
    pub async fn stop(self, drain: Drain) -> io::Result<()> {
        let _ = self.stop.send(());
        let Some(served) = self.served else {
            return Ok(());
        };
        match drain {
            Drain::UntilDone => served.await,
            Drain::AtMost(limit) => tokio::time::timeout(limit, served).await.unwrap_or(Ok(())),
        }
    }
}

impl Future for Serving {
    type Output = io::Error;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Error> {
        let Some(served) = self.served.as_mut() else {
            return Poll::Pending;
        };
        let served = std::task::ready!(served.as_mut().poll(cx));
        self.served = None;
        Poll::Ready(
            served
                .err()
                .unwrap_or_else(|| io::Error::other("the server stopped on its own")),
        )
    }
}
