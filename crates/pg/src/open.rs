//! The one way an app opens its database: a bounded pool, then its migrations in one
//! transaction.

use std::time::Duration;

use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPool, PgPoolOptions, PgSslMode};

use crate::error::{self, OpenError, StoreError};

/// How long a statement of the migrations' transaction waits for each lock it needs. It is far
/// past any app's statement bound, since a migration may wait behind an operator's `psql` lock,
/// and inside the `TimeoutStartSec=90s` reeve writes into every unit. It bounds each wait, not
/// the start.
pub const MIGRATION_LOCK_TIMEOUT: Duration = Duration::from_secs(60);

/// The most milliseconds PostgreSQL takes for `statement_timeout` and
/// `idle_in_transaction_session_timeout`.
const MAX_MILLIS: u128 = i32::MAX as u128;

/// The longest acquire wait, about 100 years: far below where sqlx's
/// `Instant::now() + acquire_timeout` would overflow and panic.
const MAX_ACQUIRE: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

/// An app's bounds on its pool and its statements. It has no `Default`: each app writes all four
/// fields, so a garden bump never changes a running app's timeouts without a diff in the app.
///
/// [`open`] sends a `Some` bound to the server in whole milliseconds, rounded up, from 1 to
/// 2147483647, so `Some` never becomes PostgreSQL's `0`, which means no bound. `None` leaves the
/// server's setting. No `Bounds` makes [`open`] panic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    /// The pool's most connections. With `0` no acquire can succeed, so [`open`] builds no pool
    /// and fails at once as [`StoreError::Unreachable`](crate::StoreError::Unreachable), the error
    /// of an acquire that timed out.
    pub pool_size: u32,
    /// How long a caller waits for a connection before it fails as
    /// [`StoreError::Unreachable`](crate::StoreError::Unreachable). Until then sqlx retries only a
    /// refused connection (a socket file with no server behind it, as a killed PostgreSQL leaves,
    /// or a TCP port with nothing listening) and a server still starting (57P03) or full (53300).
    /// With no socket file, as when PostgreSQL stopped cleanly or has not made its socket yet, and
    /// on every other connect error, [`open`] fails at once. A wait past about 100 years is cut
    /// to that, so `Duration::MAX` waits without a limit.
    pub acquire: Duration,
    /// Each connection's `statement_timeout`. Past it PostgreSQL cancels a statement, its wait for
    /// a lock included, as [`StoreError::TimedOut`](crate::StoreError::TimedOut).
    pub statement: Option<Duration>,
    /// Each connection's `idle_in_transaction_session_timeout`. Past it PostgreSQL ends a session
    /// that idles inside a transaction, and its locks with it, as
    /// [`StoreError::Unreachable`](crate::StoreError::Unreachable).
    pub idle_in_transaction: Option<Duration>,
}

/// Connects with `options` under `bounds` and applies the migrations of `migrator` that the
/// database lacks, in one transaction: all of them or, when one fails, none. Returns the pool,
/// which the app wraps in its own store.
///
/// `options` get `ssl_mode(Disable)`, whichever constructor made them. The pool connects eagerly,
/// so a refused login fails here, not at the first query. The transaction first runs
/// `SET LOCAL statement_timeout = 0; SET LOCAL lock_timeout = 60000`
/// ([`MIGRATION_LOCK_TIMEOUT`]), whatever `bounds.statement` is, so a migration may rewrite a
/// table or wait behind a lock. What runs after the commit has `bounds` again.
///
/// sqlx releases its advisory lock before the commit, so this relies on one instance of the app
/// at a time, as the host's one unit runs it. `&Migrator`, not `&'static`, so a migrator built at
/// run time works too.
///
/// # Errors
///
/// [`OpenError`], whose [`class`](OpenError::class) is the app's exit decision. Before it
/// returns one, `open` rolls the transaction back and closes the pool, so a refused start holds
/// no lock and no connection.
pub async fn open(
    options: PgConnectOptions,
    bounds: Bounds,
    migrator: &Migrator,
) -> Result<PgPool, OpenError> {
    if bounds.pool_size == 0 {
        // sqlx asserts a pool holds at least one connection.
        return Err(OpenError::Store(StoreError::Unreachable));
    }
    let options = options
        .ssl_mode(PgSslMode::Disable)
        .options(server_bounds(bounds));
    let pool = PgPoolOptions::new()
        .max_connections(bounds.pool_size)
        .acquire_timeout(bounds.acquire.min(MAX_ACQUIRE))
        .connect_with(options)
        .await
        .map_err(error::store)?;
    match migrate(&pool, migrator).await {
        Ok(()) => Ok(pool),
        Err(error) => {
            pool.close().await;
            Err(error)
        }
    }
}

/// The migrations of `migrator` in one transaction on a connection of `pool`, committed only
/// when all of them applied.
async fn migrate(pool: &PgPool, migrator: &Migrator) -> Result<(), OpenError> {
    let mut tx = pool.begin().await.map_err(error::store)?;
    match apply(&mut tx, migrator).await {
        Ok(()) => tx.commit().await.map_err(error::store),
        Err(error) => {
            // The first error is the one to report. A failed rollback leaves nothing behind
            // either, since the pool closes next and the server rolls back a closed session.
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

/// The migrations' bounds, then the migrations, on `connection` inside the open transaction.
async fn apply(connection: &mut PgConnection, migrator: &Migrator) -> Result<(), OpenError> {
    let bounds = format!(
        "SET LOCAL statement_timeout = 0; SET LOCAL lock_timeout = {}",
        MIGRATION_LOCK_TIMEOUT.as_millis()
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(bounds))
        .execute(&mut *connection)
        .await
        .map_err(error::store)?;
    migrator.run(connection).await.map_err(error::migrate)
}

/// The `-c` options of the server-side bounds that are `Some`.
fn server_bounds(bounds: Bounds) -> Vec<(&'static str, u128)> {
    [
        ("statement_timeout", bounds.statement),
        (
            "idle_in_transaction_session_timeout",
            bounds.idle_in_transaction,
        ),
    ]
    .into_iter()
    .filter_map(|(name, bound)| bound.map(|bound| (name, millis(bound))))
    .collect()
}

/// `bound` in whole milliseconds, rounded up, from 1 to [`MAX_MILLIS`].
fn millis(bound: Duration) -> u128 {
    bound.as_nanos().div_ceil(1_000_000).clamp(1, MAX_MILLIS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(statement: Option<Duration>, idle_in_transaction: Option<Duration>) -> Bounds {
        Bounds {
            pool_size: 4,
            acquire: Duration::from_secs(1),
            statement,
            idle_in_transaction,
        }
    }

    #[test]
    fn a_bound_reaches_the_server_in_milliseconds_rounded_up() {
        for (bound, sent) in [
            (Duration::ZERO, 1),
            (Duration::from_nanos(1), 1),
            (Duration::from_micros(500), 1),
            (Duration::from_millis(1), 1),
            (Duration::from_micros(1_200), 2),
            (Duration::from_millis(1_500), 1_500),
            (Duration::from_secs(60), 60_000),
        ] {
            assert_eq!(
                server_bounds(bounds(Some(bound), Some(bound))),
                [
                    ("statement_timeout", sent),
                    ("idle_in_transaction_session_timeout", sent)
                ],
                "{bound:?}"
            );
        }
    }

    #[test]
    fn a_bound_past_postgresqls_most_is_its_most() {
        for bound in [
            Duration::from_millis(2_147_483_647),
            Duration::from_micros(2_147_483_647_001),
            Duration::from_millis(2_147_483_648),
            Duration::MAX,
        ] {
            assert_eq!(
                server_bounds(bounds(Some(bound), None)),
                [("statement_timeout", 2_147_483_647)],
                "{bound:?}"
            );
        }
    }

    #[test]
    fn a_none_bound_sends_nothing() {
        assert_eq!(server_bounds(bounds(None, None)), []);
        assert_eq!(
            server_bounds(bounds(None, Some(Duration::from_secs(2)))),
            [("idle_in_transaction_session_timeout", 2_000)]
        );
    }
}
