//! The URLs a debug build takes and the logins the server refuses, through `pg::open` against a
//! real PostgreSQL.

use std::time::{Duration, Instant};

use pg::{Bounds, Class, OpenError, StoreError};
use pgtest::{TestDb, nothing_answers};
use sqlx::SqlStr;
use sqlx::migrate::{Migration, MigrationType, Migrator};
use sqlx::postgres::PgSslMode;

const BOUNDS: Bounds = Bounds {
    pool_size: 2,
    acquire: Duration::from_secs(2),
    statement: Some(Duration::from_secs(30)),
    idle_in_transaction: None,
};

fn migrator() -> Migrator {
    Migrator::with_migrations(vec![Migration::new(
        1,
        "settings".into(),
        MigrationType::Simple,
        SqlStr::from_static("CREATE TABLE settings (id int)"),
        false,
    )])
}

#[tokio::test]
async fn each_refused_url_is_its_class_and_config() {
    let db = TestDb::empty().await;
    let refused = db.visitor().await;
    for (url, error) in [
        (&refused.role, StoreError::Credentials),
        (&refused.database, StoreError::NoDatabase),
        (&refused.privilege, StoreError::Privilege),
    ] {
        let options = pg::socket_url(url, "herald").unwrap();
        let refused = pg::open(options, BOUNDS, &migrator()).await.unwrap_err();
        assert_eq!(refused, OpenError::Store(error), "{url}");
        assert_eq!(refused.class(), Class::Config, "{url}");
    }
}

#[tokio::test]
async fn nothing_answering_is_unreachable_at_once() {
    let options = pg::socket_url(&nothing_answers(), "herald").unwrap();
    let asked = Instant::now();
    let refused = pg::open(options, BOUNDS, &migrator()).await.unwrap_err();
    assert_eq!(refused, OpenError::Store(StoreError::Unreachable));
    assert_eq!(refused.class(), Class::Retry);
    assert_eq!(
        refused.to_string(),
        "opening the database: no connection to the database"
    );
    // No socket file is ENOENT, which sqlx does not retry, so open fails before the acquire bound.
    assert!(asked.elapsed() < BOUNDS.acquire, "{:?}", asked.elapsed());
}

/// A socket file with nothing behind it, as a killed PostgreSQL leaves, refuses the connection,
/// and sqlx retries that until the acquire bound.
#[tokio::test]
async fn a_socket_nothing_listens_on_is_unreachable_after_the_acquire_bound() {
    let folder = std::env::temp_dir().join(format!("pg-stale-socket-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    drop(std::os::unix::net::UnixListener::bind(folder.join(".s.PGSQL.5432")).unwrap());
    let bounds = Bounds {
        acquire: Duration::from_millis(500),
        ..BOUNDS
    };
    let asked = Instant::now();
    let refused = pg::open(
        pg::socket_options(&folder, "pg", "pg", "pg"),
        bounds,
        &migrator(),
    )
    .await;
    let took = asked.elapsed();
    std::fs::remove_dir_all(&folder).unwrap();
    assert_eq!(
        refused.unwrap_err(),
        OpenError::Store(StoreError::Unreachable)
    );
    assert!(took >= bounds.acquire, "{took:?}");
}

/// C2: a pool of no connections cannot acquire one. sqlx would panic building it, so open fails
/// as an acquire that timed out does, and at once, since nothing could ever answer. The server
/// answers, so only open's own check can give the error.
#[tokio::test]
async fn a_pool_size_of_zero_is_unreachable_at_once_and_does_not_panic() {
    let db = TestDb::empty().await;
    let options = pg::socket_url(&db.url(), "herald").unwrap();
    let bounds = Bounds {
        pool_size: 0,
        ..BOUNDS
    };
    let asked = Instant::now();
    let refused = pg::open(options, bounds, &migrator()).await.unwrap_err();
    assert_eq!(refused, OpenError::Store(StoreError::Unreachable));
    assert!(asked.elapsed() < BOUNDS.acquire, "{:?}", asked.elapsed());
}

/// C2: an acquire bound past what sqlx can add to the clock is cut, not a panic. With no
/// socket file open still fails at once.
#[tokio::test]
async fn an_acquire_bound_of_duration_max_does_not_panic() {
    let options = pg::socket_url(&nothing_answers(), "herald").unwrap();
    let bounds = Bounds {
        acquire: Duration::MAX,
        ..BOUNDS
    };
    let refused = pg::open(options, bounds, &migrator()).await.unwrap_err();
    assert_eq!(refused, OpenError::Store(StoreError::Unreachable));
}

/// C2: with `Duration::MAX` a pool opens on a server that answers, and a query acquires through
/// it, where sqlx adds the acquire bound to the clock again.
#[tokio::test]
async fn a_pool_with_an_acquire_bound_of_duration_max_opens_and_answers() {
    let db = TestDb::empty().await;
    let bounds = Bounds {
        acquire: Duration::MAX,
        ..BOUNDS
    };
    let pool = pg::open(db.options(), bounds, &migrator()).await.unwrap();
    let answer: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(answer, 1);
}

#[tokio::test]
async fn one_harness_url_opens_through_both_parsers_and_reports_the_callers_name() {
    let db = TestDb::empty().await;
    let pool = pg::open(
        pg::socket_url(&db.url(), "herald").unwrap(),
        BOUNDS,
        &migrator(),
    )
    .await
    .unwrap();
    let (role, name): (String, String) =
        sqlx::query_as("SELECT current_user::text, current_setting('application_name')")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((role, name), (db.name.clone(), "herald".to_owned()));
    let options = pg::database_url(&db.url()).unwrap().into_options();
    pg::open(options, BOUNDS, &migrator()).await.unwrap();
    assert_eq!(db.applied().await, [1]);
}

/// The test build compiles sqlx with TLS, through pgtest, so an option asking for TLS would be
/// honoured, and the socket's server has none.
#[tokio::test]
async fn options_that_require_tls_still_connect_without_it() {
    let db = TestDb::empty().await;
    let options = db.options().ssl_mode(PgSslMode::Require);
    let pool = pg::open(options, BOUNDS, &migrator()).await.unwrap();
    let encrypted: bool =
        sqlx::query_scalar("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!encrypted);
}
