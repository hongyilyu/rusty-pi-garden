//! `pg::open` against a real PostgreSQL, through pgtest.

use std::time::Duration;

use pg::{Bounds, Class, OpenError, StoreError};
use pgtest::TestDb;
use sqlx::migrate::{Migration, MigrationType, Migrator};
use sqlx::postgres::PgPool;
use sqlx::{Acquire, SqlStr};

/// Bounds far from every test's own, so a test fails on its own bound and no other.
const ROOMY: Bounds = Bounds {
    pool_size: 2,
    acquire: Duration::from_secs(10),
    statement: Some(Duration::from_secs(30)),
    idle_in_transaction: Some(Duration::from_secs(30)),
};

/// A migrator of `migrations`, each a version and its statements.
fn migrator(migrations: &[(i64, &'static str)]) -> Migrator {
    Migrator::with_migrations(
        migrations
            .iter()
            .map(|&(version, sql)| {
                Migration::new(
                    version,
                    format!("migration {version}").into(),
                    MigrationType::Simple,
                    SqlStr::from_static(sql),
                    false,
                )
            })
            .collect(),
    )
}

/// Whether `relation` exists in the database, as the superuser sees it.
async fn exists(db: &TestDb, relation: &str) -> bool {
    sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(relation)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

/// `SHOW <setting>` on a connection of `pool`.
async fn show(pool: &PgPool, setting: &str) -> String {
    sqlx::query_scalar("SELECT current_setting($1)")
        .bind(setting)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The `_sqlx_migrations` rows as the superuser reads them: version, checksum, when.
async fn records(db: &TestDb) -> Vec<(i64, Vec<u8>, String)> {
    sqlx::query_as(
        "SELECT version, checksum, installed_on::text FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap()
}

/// Returns once the database's owner has no session and no advisory lock is held on the
/// database, or fails the test after 10 seconds. The database and its owner share the name, and
/// the other tests' locks, on their own databases, do not count.
async fn until_released(db: &TestDb) {
    for _ in 0..1000 {
        let (sessions, advisory): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM pg_stat_activity WHERE usename = $1), \
             (SELECT count(*) FROM pg_locks l JOIN pg_database d ON d.oid = l.database \
              WHERE l.locktype = 'advisory' AND d.datname = $1)",
        )
        .bind(&db.name)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        if sessions == 0 && advisory == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the owner's sessions or an advisory lock on its database outlived a refused open");
}

#[tokio::test]
async fn open_applies_the_migrations_the_database_lacks_as_the_owner() {
    let db = TestDb::empty().await;
    let pool = pg::open(
        db.options(),
        ROOMY,
        &migrator(&[
            (1, "CREATE TABLE first (id int)"),
            (2, "CREATE TABLE second (id int)"),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(db.applied().await, [1, 2]);
    let owner: String =
        sqlx::query_scalar("SELECT tableowner::text FROM pg_tables WHERE tablename = 'second'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(owner, db.name);
    assert_eq!(pool.options().get_max_connections(), ROOMY.pool_size);
}

#[tokio::test]
async fn a_failing_second_migration_applies_none_and_changes_nothing() {
    let db = TestDb::empty().await;
    sqlx::raw_sql("CREATE TABLE planted (note text); INSERT INTO planted VALUES ('before')")
        .execute(&db.pool)
        .await
        .unwrap();
    let failed = pg::open(
        db.options(),
        ROOMY,
        &migrator(&[
            (
                1,
                "CREATE TABLE first (id int); INSERT INTO first VALUES (1)",
            ),
            (
                2,
                "CREATE TABLE second (id int CHECK (id > 0)); INSERT INTO second VALUES (0)",
            ),
        ]),
    )
    .await
    .unwrap_err();
    assert_eq!(failed, OpenError::Store(StoreError::Refused));
    assert_eq!(failed.class(), Class::Retry);
    for relation in ["_sqlx_migrations", "first", "second"] {
        assert!(
            !exists(&db, relation).await,
            "{relation} outlived the rollback"
        );
    }
    let planted: Vec<String> = sqlx::query_scalar("SELECT note FROM planted")
        .fetch_all(&db.pool)
        .await
        .unwrap();
    assert_eq!(planted, ["before"]);
}

#[tokio::test]
async fn a_second_open_applies_nothing_and_keeps_the_rows_between() {
    let db = TestDb::empty().await;
    let migrations = migrator(&[
        (1, "CREATE TABLE first (note text)"),
        (2, "CREATE TABLE second (id int)"),
    ]);
    pg::open(db.options(), ROOMY, &migrations).await.unwrap();
    let applied = records(&db).await;
    sqlx::query("INSERT INTO first VALUES ($1)")
        .bind("planted")
        .execute(&db.pool)
        .await
        .unwrap();
    pg::open(db.options(), ROOMY, &migrations).await.unwrap();
    assert_eq!(records(&db).await, applied);
    let planted: Vec<String> = sqlx::query_scalar("SELECT note FROM first")
        .fetch_all(&db.pool)
        .await
        .unwrap();
    assert_eq!(planted, ["planted"]);
}

#[tokio::test]
async fn the_migrations_run_with_no_statement_bound_and_a_minute_per_lock() {
    let db = TestDb::empty().await;
    let bounds = Bounds {
        statement: Some(Duration::from_secs(1)),
        ..ROOMY
    };
    let seen = migrator(&[(
        1,
        "CREATE TABLE seen AS SELECT current_setting('statement_timeout') AS statement, \
         current_setting('lock_timeout') AS lock",
    )]);
    pg::open(db.options(), bounds, &seen).await.unwrap();
    let recorded: (String, String) = sqlx::query_as("SELECT statement, lock FROM seen")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(recorded, ("0".to_owned(), "1min".to_owned()));
    assert_eq!(pg::MIGRATION_LOCK_TIMEOUT, Duration::from_secs(60));
}

#[tokio::test]
async fn the_pools_connections_carry_the_bounds_and_none_leaves_the_servers() {
    let db = TestDb::empty().await;
    let bounded = Bounds {
        pool_size: 1,
        acquire: Duration::from_secs(10),
        statement: Some(Duration::from_micros(1_500_500)),
        idle_in_transaction: Some(Duration::from_secs(2)),
    };
    let none = migrator(&[]);
    // One connection, so the one that ran the migrations' SET LOCAL is the one asked.
    let pool = pg::open(db.options(), bounded, &none).await.unwrap();
    assert_eq!(show(&pool, "statement_timeout").await, "1501ms");
    assert_eq!(
        show(&pool, "idle_in_transaction_session_timeout").await,
        "2s"
    );
    assert_eq!(show(&pool, "lock_timeout").await, "0");
    pool.close().await;
    let unbounded = Bounds {
        statement: None,
        idle_in_transaction: None,
        ..bounded
    };
    let pool = pg::open(db.options(), unbounded, &none).await.unwrap();
    assert_eq!(show(&pool, "statement_timeout").await, "0");
    assert_eq!(
        show(&pool, "idle_in_transaction_session_timeout").await,
        "0"
    );
}

#[tokio::test]
async fn a_statement_past_its_bound_is_timed_out() {
    let db = TestDb::empty().await;
    let bounds = Bounds {
        statement: Some(Duration::from_millis(200)),
        ..ROOMY
    };
    let pool = pg::open(db.options(), bounds, &migrator(&[]))
        .await
        .unwrap();
    let slept = sqlx::query("SELECT pg_sleep(30)")
        .execute(&pool)
        .await
        .unwrap_err();
    let error = StoreError::from(slept);
    assert_eq!(error, StoreError::TimedOut);
    assert_eq!(error.class(), Class::Retry);
}

#[tokio::test]
async fn a_session_idle_in_a_transaction_past_its_bound_is_unreachable() {
    let db = TestDb::empty().await;
    let bounds = Bounds {
        idle_in_transaction: Some(Duration::from_millis(200)),
        ..ROOMY
    };
    let pool = pg::open(db.options(), bounds, &migrator(&[]))
        .await
        .unwrap();
    let mut connection = pool.acquire().await.unwrap();
    let mut tx = connection.begin().await.unwrap();
    sqlx::query("SELECT 1").execute(&mut *tx).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let ended = sqlx::query("SELECT 1").execute(&mut *tx).await.unwrap_err();
    assert_eq!(StoreError::from(ended), StoreError::Unreachable);
}

#[tokio::test]
async fn a_migration_waits_behind_a_lock_past_the_statement_bound_and_succeeds() {
    let first = migrator(&[(1, "CREATE TABLE first (id int)")]);
    let db = TestDb::migrated(&first).await;
    let statement = Duration::from_millis(300);
    let bounds = Bounds {
        statement: Some(statement),
        ..ROOMY
    };
    let held = db
        .holding("LOCK TABLE _sqlx_migrations IN ACCESS EXCLUSIVE MODE")
        .await;
    let release = async {
        db.until_waiting(1).await;
        tokio::time::sleep(statement * 3).await;
        held.rollback().await.unwrap();
    };
    let (opened, ()) = tokio::join!(pg::open(db.options(), bounds, &first), release);
    let pool = opened.unwrap();
    assert_eq!(show(&pool, "statement_timeout").await, "300ms");
}

#[tokio::test]
async fn a_half_applied_migration_is_migrations_and_data_and_stays() {
    let first = migrator(&[(1, "CREATE TABLE first (id int)")]);
    let db = TestDb::migrated(&first).await;
    sqlx::query("UPDATE _sqlx_migrations SET success = $1 WHERE version = $2")
        .bind(false)
        .bind(1_i64)
        .execute(&db.pool)
        .await
        .unwrap();
    let refused = pg::open(db.options(), ROOMY, &first).await.unwrap_err();
    assert_eq!(refused, OpenError::Migrations);
    assert_eq!(refused.class(), Class::Data);
    let dirty: bool = sqlx::query_scalar("SELECT NOT success FROM _sqlx_migrations")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(dirty);
}

#[tokio::test]
async fn a_later_releases_migration_is_unknown_migration_9999() {
    let first = migrator(&[(1, "CREATE TABLE first (id int)")]);
    let db = TestDb::migrated(&first).await;
    db.record_later_migration().await;
    let refused = pg::open(db.options(), ROOMY, &first).await.unwrap_err();
    assert_eq!(refused, OpenError::UnknownMigration(9999));
    assert_eq!(refused.class(), Class::Data);
    assert_eq!(
        refused.to_string(),
        "the database has migration 9999, which this release lacks; a later release applied it, \
         and only a release that has it can start"
    );
    assert_eq!(db.applied().await, [1, 9999]);
}

#[tokio::test]
async fn an_edited_migration_is_edited_migration_of_the_lowest_version() {
    let migrations = migrator(&[
        (4, "CREATE TABLE first (id int)"),
        (7, "CREATE TABLE second (id int)"),
    ]);
    let db = TestDb::migrated(&migrations).await;
    db.edit_first_migration().await;
    let refused = pg::open(db.options(), ROOMY, &migrations)
        .await
        .unwrap_err();
    assert_eq!(refused, OpenError::EditedMigration(4));
    assert_eq!(refused.class(), Class::Data);
    assert_eq!(
        refused.to_string(),
        "migration 4 differs from the one the database applied; only a release with the text it \
         applied can start"
    );
}

#[tokio::test]
async fn a_refused_start_leaves_the_database_unchanged_and_holds_no_lock() {
    let first = migrator(&[(1, "CREATE TABLE first (note text)")]);
    let db = TestDb::migrated(&first).await;
    sqlx::query("INSERT INTO first VALUES ($1)")
        .bind("planted")
        .execute(&db.pool)
        .await
        .unwrap();
    db.record_later_migration().await;
    let applied = records(&db).await;
    let later = migrator(&[
        (1, "CREATE TABLE first (note text)"),
        (2, "CREATE TABLE second (id int)"),
    ]);
    let refused = pg::open(db.options(), ROOMY, &later).await.unwrap_err();
    assert_eq!(refused, OpenError::UnknownMigration(9999));
    until_released(&db).await;
    assert_eq!(records(&db).await, applied);
    assert!(!exists(&db, "second").await);
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::raw_sql("LOCK TABLE _sqlx_migrations, first IN ACCESS EXCLUSIVE MODE NOWAIT")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn a_failed_commit_applies_none() {
    let db = TestDb::empty().await;
    // A deferred foreign key is checked at COMMIT, after every migration ran.
    let deferred = migrator(&[
        (1, "CREATE TABLE parent (id int PRIMARY KEY)"),
        (
            2,
            "CREATE TABLE child (parent int REFERENCES parent DEFERRABLE INITIALLY DEFERRED); \
             INSERT INTO child VALUES (1)",
        ),
    ]);
    let refused = pg::open(db.options(), ROOMY, &deferred).await.unwrap_err();
    assert_eq!(refused, OpenError::Store(StoreError::Refused));
    for relation in ["_sqlx_migrations", "parent", "child"] {
        assert!(
            !exists(&db, relation).await,
            "{relation} outlived the failed commit"
        );
    }
    until_released(&db).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_open_applies_none() {
    let first = migrator(&[(1, "CREATE TABLE held (id int)")]);
    let db = TestDb::migrated(&first).await;
    let held = db.holding("LOCK TABLE held IN ACCESS EXCLUSIVE MODE").await;
    let blocked = migrator(&[
        (1, "CREATE TABLE held (id int)"),
        (2, "CREATE TABLE made (id int); INSERT INTO held VALUES (1)"),
    ]);
    tokio::select! {
        opened = pg::open(db.options(), ROOMY, &blocked) => {
            panic!("open passed a held lock: {opened:?}")
        }
        () = db.until_waiting(1) => {}
    }
    held.rollback().await.unwrap();
    until_released(&db).await;
    assert_eq!(db.applied().await, [1]);
    assert!(!exists(&db, "made").await, "a dropped open committed");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM held")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}
