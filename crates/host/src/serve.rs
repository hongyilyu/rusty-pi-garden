use std::future::{Future, IntoFuture, poll_fn};
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::oneshot;

use crate::socket::{Bound, Listener};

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

impl Listener {
    /// Serves `app` on the socket from now until [`Serving::stop`], or until the server fails.
    ///
    /// The order an app keeps, which reeve's `Type=notify` unit relies on (reeve D66, D93):
    ///
    /// 1. [`Signals::install`], before the socket listens, so neither SIGTERM nor SIGINT can
    ///    arrive unwatched once systemd sees the service ready.
    /// 2. [`crate::Socket::listen`], then [`ready`], once everything the service needs to answer
    ///    has started, so a start fails for a release that cannot get that far.
    /// 3. [`Listener::serve`], and a wait on [`Signals::recv`] beside whatever else stops the
    ///    app, such as a worker's end, which the app supervises itself.
    /// 4. [`Serving::stop`], with the app's [`Drain`].
    pub fn serve(self, app: Router) -> Serving {
        // The wait ends on a send, or on the sender dropped unsent, so dropping a `Serving`
        // without `stop` stops the server too.
        let (stop, stopping) = oneshot::channel();
        let stopped = async move {
            let _ = stopping.await;
        };
        let served: Served = match self.0 {
            Bound::Unix(listener) => Box::pin(
                axum::serve(listener, app)
                    .with_graceful_shutdown(stopped)
                    .into_future(),
            ),
            #[cfg(debug_assertions)]
            Bound::Tcp(listener) => Box::pin(
                axum::serve(listener, app)
                    .with_graceful_shutdown(stopped)
                    .into_future(),
            ),
        };
        Serving {
            stop,
            served: Some(served),
        }
    }
}

type Served = Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;

/// A server serving, until [`Serving::stop`] ends it.
///
/// An app selects on it beside its signals and its workers. Awaited, it resolves only if the
/// server stops on its own, with the error that stopped it. axum 0.8 documents that its server
/// never does: it ends only after the stop, and never with an error. So an app's arm for it is
/// there for the shape of the select, and for a server that fails all the same, not for anything
/// the app should expect to see.
pub struct Serving {
    stop: oneshot::Sender<()>,
    /// `None` once it has resolved.
    served: Option<Served>,
}

impl Serving {
    /// Stops taking new connections, lets the requests in progress finish within `drain`, and
    /// returns serve's own result when they finish in time, or `Ok` when the drain runs out.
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
    type Output = io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Some(served) = self.served.as_mut() else {
            return Poll::Pending;
        };
        let result = std::task::ready!(served.as_mut().poll(cx));
        self.served = None;
        Poll::Ready(result)
    }
}
