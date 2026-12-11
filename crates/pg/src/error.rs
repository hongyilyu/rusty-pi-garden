//! The classes a failure leaves this crate as.
//!
//! No variant holds a `String`, a `sqlx::Error` or a boxed error, so no `Display` or `Debug` of
//! these types can quote a URL, a value or the server's message. Both errors are `Copy`, which a
//! field holding any of those would forbid.

use sqlx::migrate::MigrateError;

/// What an app does about a failure: the one decision its exit code encodes.
///
/// Exhaustive, so an app's `match` over it needs no `_` arm, and a class added here fails that
/// match at compile time instead of exiting 1 by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Class {
    /// The database is not one this release can run on, and a restart cannot change that. The
    /// apps exit 65 (`EX_DATAERR`), which reeve's units keep stopped.
    Data,
    /// The host's setup is wrong: a login, a database or a privilege the server refuses. The
    /// apps exit 78 (`EX_CONFIG`), which reeve's units keep stopped.
    Config,
    /// A later start may pass, as when PostgreSQL is not up yet. The apps exit 1, and systemd
    /// starts them again.
    Retry,
}

/// Why the database failed a statement or a connection, by class only. An app's queries return
/// it through `?`. Its `Display` is the reason a log line gives, the same at startup and for a
/// later query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum StoreError {
    /// No connection within the pool's wait, or one that broke: PostgreSQL is down, starting,
    /// stopping or not at the socket, or it ended the session (SQLSTATE classes 08 and 57P, and
    /// 25P03, a session it ended for idling in a transaction). sqlx's I/O, protocol and pool
    /// failures land here too.
    #[error("no connection to the database")]
    Unreachable,
    /// The server refused the login: the role, its password, or its peer, an OS user it does not
    /// take for the role (class 28, 28000 and 28P01 among them).
    #[error("the database refused the login, for its role, its password, or its OS user")]
    Credentials,
    /// The database to connect to is not on the server (3D000).
    #[error("the database to connect to does not exist")]
    NoDatabase,
    /// The role lacks a privilege a statement needs, such as owning the database (42501).
    #[error("the database role lacks a privilege it needs, such as owning the database")]
    Privilege,
    /// A bound ran out. PostgreSQL cancelled a statement past `statement_timeout` (57014), or a
    /// migration's wait for one lock past [`MIGRATION_LOCK_TIMEOUT`](crate::MIGRATION_LOCK_TIMEOUT)
    /// (55P03). An app's own bound on a call returns it too.
    #[error("the database did not finish in time")]
    TimedOut,
    /// The server refused a statement for any other reason. PostgreSQL's own log says which.
    #[error("the database refused a query; PostgreSQL's log says why")]
    Refused,
    /// The server answered with a row this release cannot read: a missing row, column or type,
    /// or a value that does not decode.
    #[error("the database answered with a row this release cannot read")]
    Unreadable,
}

impl StoreError {
    /// The class an app exits by: `Config` for a login, a database or a privilege, which only the
    /// host's setup can fix, and `Retry` for the rest.
    pub fn class(self) -> Class {
        match self {
            StoreError::Credentials | StoreError::NoDatabase | StoreError::Privilege => {
                Class::Config
            }
            StoreError::Unreachable
            | StoreError::TimedOut
            | StoreError::Refused
            | StoreError::Unreadable => Class::Retry,
        }
    }
}

impl From<sqlx::Error> for StoreError {
    /// The class of `error`. The error is dropped unread, since its text can quote the URL, a
    /// bound value or the server's message.
    fn from(error: sqlx::Error) -> StoreError {
        match error {
            sqlx::Error::Database(error) => error
                .code()
                .as_deref()
                .map_or(StoreError::Refused, sqlstate),
            sqlx::Error::Io(_)
            | sqlx::Error::Tls(_)
            | sqlx::Error::Protocol(_)
            | sqlx::Error::PoolTimedOut
            | sqlx::Error::PoolClosed
            | sqlx::Error::WorkerCrashed => StoreError::Unreachable,
            sqlx::Error::RowNotFound
            | sqlx::Error::TypeNotFound { .. }
            | sqlx::Error::ColumnIndexOutOfBounds { .. }
            | sqlx::Error::ColumnNotFound(_)
            | sqlx::Error::ColumnDecode { .. }
            | sqlx::Error::Decode(_) => StoreError::Unreadable,
            // sqlx::Error is non-exhaustive. Refused is a Retry, as Unreachable is, so a variant
            // a later sqlx adds can change a line's text but never an app's exit code.
            _ => StoreError::Refused,
        }
    }
}

/// The class of a SQLSTATE.
fn sqlstate(code: &str) -> StoreError {
    match code {
        "3D000" => StoreError::NoDatabase,
        "42501" => StoreError::Privilege,
        // statement_timeout, and the migrations' lock_timeout.
        "57014" | "55P03" => StoreError::TimedOut,
        // FATAL: the server ended the session for idling in a transaction, with or without
        // Bounds::idle_in_transaction.
        "25P03" => StoreError::Unreachable,
        _ if code.starts_with("28") => StoreError::Credentials,
        // A connection exception, or the server shutting down or starting up.
        _ if code.starts_with("08") || code.starts_with("57P") => StoreError::Unreachable,
        _ => StoreError::Refused,
    }
}

/// Why [`open`](crate::open) could not open the database. Its `Display` is the startup line's
/// reason, and quotes nothing but a migration's version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum OpenError {
    /// The connection, the transaction, its bounds, a migration's statement or the commit failed.
    #[error("opening the database: {0}")]
    Store(StoreError),
    /// The database records migration `.0` as applied and this release lacks it: a later release
    /// applied it. sqlx raises it before any migration runs.
    #[error(
        "the database has migration {0}, which this release lacks; a later release applied it, \
         and only a release that has it can start"
    )]
    UnknownMigration(i64),
    /// The database applied migration `.0` with another text than this release's.
    #[error(
        "migration {0} differs from the one the database applied; only a release with the text \
         it applied can start"
    )]
    EditedMigration(i64),
    /// sqlx refused to run the migrations for any other reason, such as one the database records
    /// as half applied (`MigrateError::Dirty`). The transaction rolled back.
    #[error(
        "sqlx refused to run the migrations, such as for one the database records as half \
         applied; the database is as it was"
    )]
    Migrations,
}

impl OpenError {
    /// The class an app exits by: `Data` for every migration refusal, since each survives a
    /// restart, and the store's own class otherwise.
    pub fn class(&self) -> Class {
        match self {
            OpenError::UnknownMigration(_)
            | OpenError::EditedMigration(_)
            | OpenError::Migrations => Class::Data,
            OpenError::Store(error) => error.class(),
        }
    }
}

/// The open error of a failed connection, `BEGIN`, `SET LOCAL` or `COMMIT`.
pub(crate) fn store(error: sqlx::Error) -> OpenError {
    OpenError::Store(error.into())
}

/// The open error of a refused `Migrator::run`.
pub(crate) fn migrate(error: MigrateError) -> OpenError {
    match error {
        MigrateError::VersionMissing(version) => OpenError::UnknownMigration(version),
        MigrateError::VersionMismatch(version) => OpenError::EditedMigration(version),
        MigrateError::Execute(error) | MigrateError::ExecuteMigration(error, _) => store(error),
        // Dirty, Source, and the variants a later sqlx adds: MigrateError is non-exhaustive.
        _ => OpenError::Migrations,
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::io;

    use super::*;

    /// Only what [`StoreError`]'s conversion reads of a database error: its SQLSTATE.
    #[derive(Debug)]
    struct Fake(Option<&'static str>);

    impl std::fmt::Display for Fake {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a planted server message, s3cret")
        }
    }

    impl std::error::Error for Fake {}

    impl sqlx::error::DatabaseError for Fake {
        fn message(&self) -> &str {
            "a planted server message, s3cret"
        }

        fn code(&self) -> Option<Cow<'_, str>> {
            self.0.map(Cow::Borrowed)
        }

        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }

        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    /// A database error with SQLSTATE `code`, as the server sends one.
    fn from_server(code: &'static str) -> sqlx::Error {
        sqlx::Error::Database(Box::new(Fake(Some(code))))
    }

    #[test]
    fn each_sqlstate_has_its_class() {
        for (code, class) in [
            ("28000", StoreError::Credentials),
            ("28P01", StoreError::Credentials),
            ("28P02", StoreError::Credentials),
            ("3D000", StoreError::NoDatabase),
            ("42501", StoreError::Privilege),
            ("57014", StoreError::TimedOut),
            ("55P03", StoreError::TimedOut),
            ("08006", StoreError::Unreachable),
            ("08001", StoreError::Unreachable),
            ("57P01", StoreError::Unreachable),
            ("57P03", StoreError::Unreachable),
            ("25P03", StoreError::Unreachable),
            ("23505", StoreError::Refused),
            ("23503", StoreError::Refused),
            ("42P01", StoreError::Refused),
            ("40001", StoreError::Refused),
            ("25P02", StoreError::Refused),
            ("57000", StoreError::Refused),
        ] {
            assert_eq!(StoreError::from(from_server(code)), class, "{code}");
        }
    }

    /// No test of an app reaches 28P01, since no test login has a password.
    #[test]
    fn a_password_the_server_refused_is_credentials_and_config() {
        let error = StoreError::from(from_server("28P01"));
        assert_eq!(error, StoreError::Credentials);
        assert_eq!(error.class(), Class::Config);
        assert!(error.to_string().contains("its password"), "{error}");
    }

    #[test]
    fn a_database_error_with_no_sqlstate_is_refused() {
        let error = sqlx::Error::Database(Box::new(Fake(None)));
        assert_eq!(StoreError::from(error), StoreError::Refused);
    }

    #[test]
    fn neither_error_quotes_the_servers_message() {
        let store = StoreError::from(from_server("23505"));
        let open = migrate(MigrateError::ExecuteMigration(from_server("23505"), 2));
        for text in [
            store.to_string(),
            format!("{store:?}"),
            open.to_string(),
            format!("{open:?}"),
        ] {
            assert!(!text.contains("s3cret"), "{text}");
        }
        assert!(std::error::Error::source(&open).is_none());
    }

    #[test]
    fn each_sqlx_error_outside_the_server_has_its_class() {
        let boxed = || -> sqlx::error::BoxDynError { "planted".into() };
        for (error, class) in [
            (
                sqlx::Error::Io(io::Error::from(io::ErrorKind::NotFound)),
                StoreError::Unreachable,
            ),
            (sqlx::Error::Tls(boxed()), StoreError::Unreachable),
            (sqlx::Error::Protocol("x".into()), StoreError::Unreachable),
            (sqlx::Error::PoolTimedOut, StoreError::Unreachable),
            (sqlx::Error::PoolClosed, StoreError::Unreachable),
            (sqlx::Error::WorkerCrashed, StoreError::Unreachable),
            (sqlx::Error::RowNotFound, StoreError::Unreadable),
            (
                sqlx::Error::TypeNotFound {
                    type_name: "x".into(),
                },
                StoreError::Unreadable,
            ),
            (
                sqlx::Error::ColumnIndexOutOfBounds { index: 2, len: 1 },
                StoreError::Unreadable,
            ),
            (
                sqlx::Error::ColumnNotFound("x".into()),
                StoreError::Unreadable,
            ),
            (
                sqlx::Error::ColumnDecode {
                    index: "0".into(),
                    source: boxed(),
                },
                StoreError::Unreadable,
            ),
            (sqlx::Error::Decode(boxed()), StoreError::Unreadable),
            (sqlx::Error::Configuration(boxed()), StoreError::Refused),
            (sqlx::Error::Encode(boxed()), StoreError::Refused),
        ] {
            let shown = format!("{error:?}");
            assert_eq!(StoreError::from(error), class, "{shown}");
        }
    }

    #[test]
    fn each_store_error_reads_its_text_and_has_its_class() {
        for (error, text, class) in [
            (
                StoreError::Unreachable,
                "no connection to the database",
                Class::Retry,
            ),
            (
                StoreError::Credentials,
                "the database refused the login, for its role, its password, or its OS user",
                Class::Config,
            ),
            (
                StoreError::NoDatabase,
                "the database to connect to does not exist",
                Class::Config,
            ),
            (
                StoreError::Privilege,
                "the database role lacks a privilege it needs, such as owning the database",
                Class::Config,
            ),
            (
                StoreError::TimedOut,
                "the database did not finish in time",
                Class::Retry,
            ),
            (
                StoreError::Refused,
                "the database refused a query; PostgreSQL's log says why",
                Class::Retry,
            ),
            (
                StoreError::Unreadable,
                "the database answered with a row this release cannot read",
                Class::Retry,
            ),
        ] {
            assert_eq!(error.to_string(), text);
            assert_eq!(error.class(), class, "{error:?}");
        }
    }

    #[test]
    fn each_open_error_reads_its_text_and_has_its_class() {
        for (error, text, class) in [
            (
                OpenError::Store(StoreError::Unreachable),
                "opening the database: no connection to the database",
                Class::Retry,
            ),
            (
                OpenError::Store(StoreError::Privilege),
                "opening the database: the database role lacks a privilege it needs, such as \
                 owning the database",
                Class::Config,
            ),
            (
                OpenError::UnknownMigration(9999),
                "the database has migration 9999, which this release lacks; a later release \
                 applied it, and only a release that has it can start",
                Class::Data,
            ),
            (
                OpenError::EditedMigration(3),
                "migration 3 differs from the one the database applied; only a release with the \
                 text it applied can start",
                Class::Data,
            ),
            (
                OpenError::Migrations,
                "sqlx refused to run the migrations, such as for one the database records as \
                 half applied; the database is as it was",
                Class::Data,
            ),
        ] {
            assert_eq!(error.to_string(), text);
            assert_eq!(error.class(), class, "{error:?}");
        }
    }

    #[test]
    fn each_migrate_error_has_its_open_error() {
        for (error, open) in [
            (
                MigrateError::VersionMissing(7),
                OpenError::UnknownMigration(7),
            ),
            (
                MigrateError::VersionMismatch(3),
                OpenError::EditedMigration(3),
            ),
            (
                MigrateError::Execute(from_server("57014")),
                OpenError::Store(StoreError::TimedOut),
            ),
            (
                MigrateError::ExecuteMigration(from_server("23505"), 2),
                OpenError::Store(StoreError::Refused),
            ),
            (MigrateError::Dirty(2), OpenError::Migrations),
            (
                MigrateError::Source("planted".into()),
                OpenError::Migrations,
            ),
            (MigrateError::VersionNotPresent(4), OpenError::Migrations),
            (MigrateError::VersionTooOld(1, 2), OpenError::Migrations),
            (MigrateError::VersionTooNew(3, 2), OpenError::Migrations),
        ] {
            let shown = format!("{error:?}");
            assert_eq!(migrate(error), open, "{shown}");
        }
    }
}
