//! An app's PostgreSQL, opened the way every app on the Pi opens it.
//!
//! [`open`] connects a bounded pool and applies the app's migrations in one transaction: all of
//! them or, when one fails, none. Every failure leaves as a class, never as sqlx's text or the
//! server's. [`OpenError`] is a failed start. [`StoreError`] is any later query's error, which an
//! app returns through `?` (`impl From<sqlx::Error> for StoreError`). Both name one [`Class`],
//! and each app turns a `Class` into its exit code with one `match` and no `_` arm: `Data` 65,
//! `Config` 78, `Retry` 1.
//!
//! The host's database is [`peer_options`]: `/run/postgresql`, peer auth, and the app's own role
//! and database. A debug build may take a `DATABASE_URL` instead, through one of two parsers. The
//! socket form is [`socket_url`], and [`socket_url_of`] writes it. Any URL sqlx reads is
//! [`database_url`]. Both parsers compile in every profile and read no variable: the app reads
//! `DATABASE_URL` and decides whether a release ignores or refuses it.
//!
//! Every connection [`open`] makes has `ssl_mode(Disable)`, so a test build, where pgtest turns
//! on a sqlx TLS feature, never negotiates TLS either. [`peer_options`], [`socket_options`] and
//! [`socket_url`] also fix the port at [`PORT`] and read no `~/.pgpass`. sqlx still reads
//! `PGPASSWORD` and `PGOPTIONS` from the environment.
//!
//! The crate writes no log line.

mod error;
mod open;
mod options;
mod shipped;

pub use error::{Class, OpenError, StoreError};
pub use open::{Bounds, MIGRATION_LOCK_TIMEOUT, open};
pub use options::{
    DatabaseUrl, PORT, UrlError, database_url, peer_options, socket_options, socket_url,
    socket_url_of,
};
pub use shipped::assert_shipped;
