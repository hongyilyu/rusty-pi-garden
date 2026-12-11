//! One test's database and what a test does with it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::{AssertSqlSafe, ConnectOptions, Connection, PgConnection, Postgres, Transaction};

use crate::server::{OwnServer, Server};

/// The bounds `migrated` and `alone` open the database under, to apply the migrations once as
/// its owner: one connection, a generous wait, and the server's own statement settings.
const AS_OWNER: pg::Bounds = pg::Bounds {
    pool_size: 1,
    acquire: Duration::from_secs(30),
    statement: None,
    idle_in_transaction: None,
};

/// How long [`TestDb::until_waiting`] waits for its count before it fails the test.
const WAITING_WITHIN: Duration = Duration::from_secs(10);

/// The superuser initdb makes, whom the peer map lets the tests' OS user log in as.
const SUPERUSER: &str = postgresql_embedded::BOOTSTRAP_SUPERUSER;

/// The `<n>` of each name this process makes.
static NAMES: AtomicUsize = AtomicUsize::new(0);

/// A name no other role or database of this process has, such as `pgtest-3`. The hyphen makes
/// every statement that names it quote it, so a missing [`ident`] fails at its first run.
pub fn fresh_name() -> String {
    format!("pgtest-{}", NAMES.fetch_add(1, Ordering::Relaxed))
}

/// `name` in double quotes, with each `"` doubled. Three formats read it as `name`: a SQL
/// identifier, a `pg_ident.conf` token, and one element of a list setting such as
/// `unix_socket_directories`, where a space, a `#` or a comma stays part of `name`. Every
/// identifier pgtest writes goes through it, and so should the app's own, such as herald's
/// `ALTER ROLE {} NOLOGIN`. A value goes as a bind parameter, never through this.
pub fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A fresh database for one test, owned by the role of the same name, with CONNECT revoked from
/// PUBLIC, as reeve leaves an app's database on the Pi.
pub struct TestDb {
    /// The database's name, and its owner role's: a [`fresh_name`].
    pub name: String,
    /// The superuser on this database, at most 2 connections, for the rows a test plants and the
    /// assertions that look past the app. It reports the application name `pgtest`.
    pub pool: PgPool,
    server: Arc<Server>,
}

/// The `DATABASE_URL`s the server refuses for one database, one per reason, each in the socket
/// form both of pg's parsers read.
#[derive(Debug, Clone)]
pub struct Refused {
    /// A role the server lacks, on the database: SQLSTATE 28000.
    pub role: String,
    /// The database's owner, on a database the server lacks: 3D000.
    pub database: String,
    /// [`Refused::visitor`] on the database. It may connect and owns nothing, so it cannot create
    /// the migrations' table in `public`: 42501.
    pub privilege: String,
    /// The visitor role's name.
    pub visitor: String,
}

impl TestDb {
    /// A fresh database with no migration applied, as an operator makes it before an app's first
    /// start, on the binary's shared server, which this starts if none runs.
    ///
    /// # Panics
    ///
    /// When PostgreSQL cannot be installed, started or reached, or no socket folder fits, with the
    /// fix.
    pub async fn empty() -> TestDb {
        TestDb::on(Server::shared().await).await
    }

    /// [`TestDb::empty`] with `migrator`'s migrations applied as the owner role through
    /// [`pg::open`], so the tables are the owner's, as an app's first start leaves them.
    ///
    /// # Panics
    ///
    /// As [`TestDb::empty`], and with the [`pg::OpenError`] when the migrations fail.
    pub async fn migrated(migrator: &Migrator) -> TestDb {
        let db = TestDb::empty().await;
        db.migrate(migrator).await;
        db
    }

    /// [`TestDb::migrated`] on a server of its own, with the [`OwnServer`] that alone may stop or
    /// pause it. No other test's database is on that server. A test that cannot name its app's
    /// migrator passes `&Migrator::with_migrations(Vec::new())`, which leaves only an empty
    /// `_sqlx_migrations` table owned by the test's role, unlike [`TestDb::empty`].
    ///
    /// # Panics
    ///
    /// As [`TestDb::migrated`].
    pub async fn alone(migrator: &Migrator) -> (TestDb, OwnServer) {
        let server = Arc::new(Server::start().await);
        let db = TestDb::on(Arc::clone(&server)).await;
        db.migrate(migrator).await;
        (db, OwnServer { server })
    }

    /// Makes a fresh name's role and database on `server`, over one superuser connection, one
    /// statement each, since `CREATE DATABASE` refuses a transaction. A connection, not a pool:
    /// a pool belongs to the runtime that made it, and each test has its own.
    async fn on(server: Arc<Server>) -> TestDb {
        let name = fresh_name();
        let mut admin = server
            .options(SUPERUSER, SUPERUSER)
            .connect()
            .await
            .unwrap_or_else(|e| panic!("connect to the tests' PostgreSQL as {SUPERUSER}: {e}"));
        let quoted = ident(&name);
        for statement in [
            format!("CREATE ROLE {quoted} LOGIN"),
            format!("CREATE DATABASE {quoted} OWNER {quoted}"),
            format!("REVOKE CONNECT ON DATABASE {quoted} FROM PUBLIC"),
        ] {
            exec(&mut admin, statement).await;
        }
        let _ = admin.close().await;
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(server.options(SUPERUSER, &name))
            .await
            .unwrap_or_else(|e| panic!("a superuser pool on the test's database: {e}"));
        TestDb { name, pool, server }
    }

    /// `pg::open` as the owner, then the pool closed.
    async fn migrate(&self, migrator: &Migrator) {
        let pool = pg::open(self.options(), AS_OWNER, migrator)
            .await
            .unwrap_or_else(|e| panic!("apply the migrations as the database's owner: {e}"));
        pool.close().await;
    }

    /// The database as its owner reaches it, in the socket form a debug build takes in
    /// `DATABASE_URL`: [`pg::socket_url_of`]. Both of pg's parsers read it, and so does libpq. It
    /// names port 5432, so `PGPORT` does not move it.
    pub fn url(&self) -> String {
        pg::socket_url_of(self.server.socket_dir(), &self.name, &self.name)
    }

    /// The owner on the database, as an app connects to its own, reporting the application name
    /// `pgtest`.
    pub fn options(&self) -> PgConnectOptions {
        self.server.options(&self.name, &self.name)
    }

    /// The superuser on the `postgres` database, reporting the application name `pgtest`.
    pub fn admin(&self) -> PgConnectOptions {
        self.server.options(SUPERUSER, SUPERUSER)
    }

    /// The folder the server's socket is in, mode 0700, for a client of the server's own, such as
    /// `pg_dump --host=<this> --port=5432`, or options of the app's own.
    pub fn socket_dir(&self) -> &Path {
        self.server.socket_dir()
    }

    /// The folder of the server's programs, `pg_dump` and `pg_restore` among them.
    pub fn binary_dir(&self) -> PathBuf {
        self.server.binary_dir()
    }

    /// Makes a fresh role that may connect to this database and owns nothing in it, and gives the
    /// URLs the server refuses for this database, that role's among them. The unknown role and the
    /// missing database are fresh names that are never made.
    pub async fn visitor(&self) -> Refused {
        let visitor = fresh_name();
        let mut connection = self.superuser().await;
        exec(
            &mut connection,
            format!("CREATE ROLE {} LOGIN", ident(&visitor)),
        )
        .await;
        exec(
            &mut connection,
            format!(
                "GRANT CONNECT ON DATABASE {} TO {}",
                ident(&self.name),
                ident(&visitor)
            ),
        )
        .await;
        let url = |role: &str, database: &str| {
            pg::socket_url_of(self.server.socket_dir(), role, database)
        };
        Refused {
            role: url(&fresh_name(), &self.name),
            database: url(&self.name, &fresh_name()),
            privilege: url(&visitor, &self.name),
            visitor,
        }
    }

    /// The versions `_sqlx_migrations` records as applied, in order.
    ///
    /// # Panics
    ///
    /// When the table is missing, as on an [`TestDb::empty`] database.
    pub async fn applied(&self) -> Vec<i64> {
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&self.pool)
            .await
            .unwrap_or_else(|e| panic!("read the applied migrations: {e}"))
    }

    /// Records migration 9999, which no release has, as applied: the database a later release
    /// migrated. An app's start then fails with `OpenError::UnknownMigration(9999)`.
    ///
    /// # Panics
    ///
    /// When the table is missing, as on an [`TestDb::empty`] database.
    pub async fn record_later_migration(&self) {
        sqlx::query(
            "INSERT INTO _sqlx_migrations \
             (version, description, success, checksum, execution_time) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(9999_i64)
        .bind("from a later release")
        .bind(true)
        .bind([0_u8].as_slice())
        .bind(0_i64)
        .execute(&self.pool)
        .await
        .unwrap_or_else(|e| panic!("record a later release's migration: {e}"));
    }

    /// Changes the checksum recorded for the lowest applied version: the database applied another
    /// text of it. An app's start then fails with `OpenError::EditedMigration(<that version>)`.
    ///
    /// # Panics
    ///
    /// Unless exactly one row changed, as when no migration was applied.
    pub async fn edit_first_migration(&self) {
        let edited = sqlx::query(
            "UPDATE _sqlx_migrations SET checksum = $1 \
             WHERE version = (SELECT min(version) FROM _sqlx_migrations)",
        )
        .bind([0_u8].as_slice())
        .execute(&self.pool)
        .await
        .unwrap_or_else(|e| panic!("edit the first applied migration: {e}"))
        .rows_affected();
        assert_eq!(edited, 1, "no migration applied to edit");
    }

    /// A transaction as the superuser that has run `lock`, such as `LOCK TABLE shares IN ACCESS
    /// EXCLUSIVE MODE`, and so holds what it locked until it ends. `'static`: the lock is the
    /// test's own fixed text.
    pub async fn holding(&self, lock: &'static str) -> Transaction<'static, Postgres> {
        let mut held = self
            .pool
            .begin()
            .await
            .unwrap_or_else(|e| panic!("begin as the superuser: {e}"));
        sqlx::raw_sql(lock)
            .execute(&mut *held)
            .await
            .unwrap_or_else(|e| panic!("{lock}: {e}"));
        held
    }

    /// Returns once `count` of the owner role's statements on this database wait for a lock, as
    /// `pg_stat_activity` shows them. The superuser's, such as [`TestDb::holding`]'s, do not
    /// count.
    ///
    /// # Panics
    ///
    /// After 10 seconds, naming how many wait.
    pub async fn until_waiting(&self, count: i64) {
        let started = Instant::now();
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND usename = $1 \
                 AND wait_event_type = 'Lock'",
            )
            .bind(&self.name)
            .fetch_one(&self.pool)
            .await
            .unwrap_or_else(|e| panic!("read pg_stat_activity: {e}"));
            if waiting >= count {
                return;
            }
            assert!(
                started.elapsed() < WAITING_WITHIN,
                "{waiting} of the role's statements wait for a lock, not {count}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// One superuser connection on this database, for a setup that must not take a connection of
    /// [`TestDb::pool`] a test may hold.
    async fn superuser(&self) -> PgConnection {
        self.server
            .options(SUPERUSER, &self.name)
            .connect()
            .await
            .unwrap_or_else(|e| panic!("connect as the superuser: {e}"))
    }
}

/// Runs `statement`, whose identifiers went through [`ident`], on `connection`.
async fn exec(connection: &mut PgConnection, statement: String) {
    sqlx::raw_sql(AssertSqlSafe(statement.as_str()))
        .execute(&mut *connection)
        .await
        .unwrap_or_else(|e| panic!("{statement}: {e}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_identifier_is_double_quoted_with_its_quotes_doubled() {
        assert_eq!(ident("pgtest-3"), "\"pgtest-3\"");
        assert_eq!(ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(ident(""), "\"\"");
    }

    #[test]
    fn fresh_names_differ_and_carry_a_hyphen() {
        let (first, second) = (fresh_name(), fresh_name());
        assert_ne!(first, second);
        for name in [first, second] {
            let n = name
                .strip_prefix("pgtest-")
                .unwrap_or_else(|| panic!("{name}"));
            assert!(n.bytes().all(|b| b.is_ascii_digit()), "{name}");
        }
    }
}
