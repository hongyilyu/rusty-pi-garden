//! The axum and Leptos glue around an app's gate, for an app that sits behind an identity-aware
//! proxy and checks the proxy's word again through `access`.
//!
//! - [`mount`] and [`Front`]: the gate runs before the public router picks a route, and every
//!   answer it gives carries [`HEADERS`] and a [`Csp`] with a fresh nonce.
//! - [`Site`]: a Leptos site behind a front, its pages and server functions run with the
//!   front's nonce, its bundle `no-store`, and every miss the one 404.
//! - [`setup`]: the first-run setup page's router, which hands every request to the serving
//!   router once a save builds it, and the pieces a save reads the form with.
//!
//! The crate is server-only, and writes no log line. A gate's refusal reaches the app through
//! the callback its [`Front`] holds. A missing bundle and a refused setup save are typed values
//! the app logs and answers as it chooses.

mod front;
pub mod setup;
mod site;

pub use front::{Covered, Csp, Front, Gate, Grant, HEADERS, Refused, mount};
pub use site::{MissingBundle, Site};
