//! The app's side of reeve's hosting contract (reeve `docs/design.md`, section 1): what makes a
//! binary a service reeve can run.
//!
//! - [`Args`]: the arguments of a binary with no subcommands. No arguments serves, exactly
//!   `--version` prints the [`Version`] line, and anything else is the [`Usage`] line and exit 64.
//! - [`Exit`]: the exit table, 0, 64, 65, 78 and 1, which reeve's unit reads.
//! - [`Version`]: `<name> <version>[ (<sha>)]`, as reeve's deploy reads `--version`.
//! - [`Journal`]: the line writer, with its `<N>` priority prefix, and [`quiet_panics`], which
//!   keeps a panic's message out of the journal.
//! - `Socket` and `Fallback`: the one listening Unix stream socket systemd passes, refused with a
//!   `Refusal` otherwise, and in a debug build a port on 127.0.0.1 in its place.
//! - `Signals`, `ready`, `Socket::serve`, and `Serving::stop` with a `Drain`: from READY=1 to
//!   the stop, in the order `Socket::serve`'s docs give.
//! - `Clock`: the wall clock an app injects.
//!
//! An app keeps what is its own: each line's text, its errors and where each sits in [`Exit`],
//! its config and the names of its variables, its routers, its start order, and its workers.
//!
//! The crate writes no line of its own. [`Journal::line`] writes the app's words, and the hook
//! [`quiet_panics`] installs calls the app's function. The version and usage lines are values
//! the app prints.
//!
//! # Features
//!
//! | Feature | Default | Adds |
//! | --- | --- | --- |
//! | `serve` | yes | `Socket`, `Signals`, `ready`, and serving on axum. Linux only, like the apps |
//! | `clock` | yes | `Clock`, on jiff |
//! | `test-support` | no | `journal::capture`, and `ListenAt::socket`, for an app's own tests from its `[dev-dependencies]` |
//!
//! A crate that serves nothing, such as an app's core crate that only places its errors in
//! [`Exit`], takes `default-features = false`, and `features = ["clock"]` if it uses `Clock`, as
//! herald-core does. An app that serves but has no clock, such as inkback or testsvc, takes
//! `default-features = false` and `features = ["serve"]`, so it does not build jiff.

mod args;
mod exit;
pub mod journal;
#[cfg(feature = "serve")]
mod serve;
#[cfg(feature = "serve")]
mod socket;
mod version;

pub use args::Args;
pub use exit::Exit;
pub use journal::{Journal, Priority, quiet_panics};
#[cfg(feature = "serve")]
pub use serve::{Drain, Serving, Signals, ready};
#[cfg(feature = "serve")]
pub use socket::{
    Fallback, LISTEN_FDS, ListenAt, ListenError, LoopbackPort, NotLoopbackPort, Refusal, Socket,
};
pub use version::{Usage, Version};

/// The wall clock, as every part of an app but its entry point reads it: the binary passes
/// `Arc::new(jiff::Timestamp::now)`, and tests pass a clock they set.
#[cfg(feature = "clock")]
pub type Clock = std::sync::Arc<dyn Fn() -> jiff::Timestamp + Send + Sync>;
