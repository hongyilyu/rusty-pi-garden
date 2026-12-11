//! A real PostgreSQL 17 for an app's tests, reached as a release reaches the Pi's: over a Unix
//! socket, by peer login, as a role that owns its database. Take it as a dev-dependency only, so
//! postgresql_embedded never reaches a release build.
//!
//! - [`TestDb::empty`] and [`TestDb::migrated`] give a fresh database on the server the test
//!   binary shares. The server starts with the first and stops when the last [`TestDb`] on it
//!   drops, a panic's unwind included.
//! - [`TestDb::alone`] gives the database on a server of its own, with the [`OwnServer`] that
//!   alone can [`stop`](OwnServer::stop) or [`pause`](OwnServer::pause) it. A shared server has
//!   no `OwnServer`, so stopping or pausing one does not compile.
//! - Each database is owned by a role of the same name, [`fresh_name`]'s `pgtest-<n>`, with
//!   CONNECT revoked from PUBLIC. An identifier goes into SQL through [`ident`], a value as a bind
//!   parameter.
//! - [`nothing_answers`] is a socket URL no server answers. [`TestDb::visitor`] gives the URLs
//!   the server refuses, and [`TestDb::record_later_migration`] and
//!   [`TestDb::edit_first_migration`] make the two databases a release must refuse.
//!
//! The server listens on no TCP address. Its one `pg_hba.conf` line is
//! `local all all peer map=tests`, and the map lets the OS user running the tests (`id -un`), and
//! no other, log in as any role. No login has a password.
//!
//! The data folder is `target/tmp/pg/<pid>-<n>`, beside the binary that runs. The socket's folder
//! is the first of `target/tmp/pg/<pid>-<n>.s`, `$XDG_RUNTIME_DIR/pgtest-<pid>-<n>` and
//! `<temp folder>/pgtest-<pid>-<n>` whose socket path fits a Unix socket's 107 bytes, mode 0700.
//! A server's files go when it stops. A test binary killed with SIGKILL leaves its server running,
//! and the next process to start a server in the same `target/` stops it and removes its files,
//! once, before that process's first server. This cleanup reads `/proc`, so it works only on
//! Linux.
//!
//! initdb, `pg_ctl start` and `pg_ctl stop` block the calling test's runtime thread while they
//! run. A task a current-thread test spawned before a start stalls until the start ends, so a test
//! that spawns tasks across a start uses `#[tokio::test(flavor = "multi_thread")]`.
//!
//! The server is [`PG_VERSION`], cached in `~/.theseus/postgresql`. A machine's first run
//! downloads it, about 37 MB. pgtest writes no log line.

mod db;
mod folders;
mod postmaster;
mod server;

pub use db::{Refused, TestDb, fresh_name, ident};
pub use folders::nothing_answers;
pub use server::{OwnServer, Paused};

/// The one PostgreSQL release every app's tests run: the Pi's major, at an exact release. Not a
/// parameter: a bump here is one change to every app's `Cargo.lock`, which their CI cache keys
/// hash.
pub const PG_VERSION: &str = "=17.7.0";
