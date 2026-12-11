//! A test's database on the shared server, as a test uses it.

mod support;

use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::Duration;

use pg::StoreError;
use pgtest::{TestDb, ident, nothing_answers};
use sqlx::{ConnectOptions, Connection, PgConnection};
use support::migrator;

/// A `pg_hba.conf` line as `pg_hba_file_rules` reads it: its type, databases, users, method and
/// options.
type Rule = (String, Vec<String>, Vec<String>, String, Vec<String>);

/// `current_user`, `current_database()` and `application_name` on `connection`.
async fn who(connection: &mut PgConnection) -> (String, String, String) {
    sqlx::query_as(
        "SELECT current_user::text, current_database()::text, current_setting('application_name')",
    )
    .fetch_one(connection)
    .await
    .unwrap()
}

#[tokio::test]
async fn the_server_takes_peer_logins_over_its_socket_and_nothing_else() {
    let db = TestDb::empty().await;
    let rules: Vec<Rule> = sqlx::query_as(
        "SELECT type, database, user_name, auth_method, options FROM pg_hba_file_rules",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        rules,
        [(
            "local".to_owned(),
            vec!["all".to_owned()],
            vec!["all".to_owned()],
            "peer".to_owned(),
            vec!["map=tests".to_owned()],
        )]
    );
    let (listen, version): (String, String) = sqlx::query_as(
        "SELECT current_setting('listen_addresses'), current_setting('server_version')",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(listen, "");
    assert_eq!(version, "17.7", "PG_VERSION is {}", pgtest::PG_VERSION);
    let mode = std::fs::metadata(db.socket_dir())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700, "{}", db.socket_dir().display());
}

#[tokio::test]
async fn each_test_gets_a_fresh_database_its_role_owns_and_alone_may_connect_to() {
    let (mine, other) = (TestDb::empty().await, TestDb::empty().await);
    assert_ne!(mine.name, other.name);
    let mut owner = mine.options().connect().await.unwrap();
    assert_eq!(
        who(&mut owner).await,
        (mine.name.clone(), mine.name.clone(), "pgtest".to_owned())
    );
    owner.close().await.unwrap();
    let (dba, public_connects): (String, bool) = sqlx::query_as(
        "SELECT pg_get_userbyid(datdba)::text, has_database_privilege('public', datname, 'CONNECT') \
         FROM pg_database WHERE datname = $1",
    )
    .bind(&mine.name)
    .fetch_one(&mine.pool)
    .await
    .unwrap();
    assert_eq!((dba, public_connects), (mine.name.clone(), false));
    let stranger = other
        .options()
        .database(&mine.name)
        .connect()
        .await
        .unwrap_err();
    assert_eq!(StoreError::from(stranger), StoreError::Privilege);
}

#[tokio::test]
async fn a_name_carries_a_hyphen_so_sql_must_quote_it() {
    let db = TestDb::empty().await;
    assert!(db.name.starts_with("pgtest-"), "{}", db.name);
    let unquoted = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE TABLE {} ()", db.name)))
        .execute(&db.pool)
        .await
        .unwrap_err();
    let code = unquoted.as_database_error().and_then(|e| e.code());
    assert_eq!(code.as_deref(), Some("42601"), "{unquoted}");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE {} ()",
        ident(&db.name)
    )))
    .execute(&db.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn the_harness_connects_as_the_superuser_or_the_owner_and_reports_pgtest() {
    let db = TestDb::empty().await;
    let mut pooled = db.pool.acquire().await.unwrap();
    assert_eq!(
        who(&mut pooled).await,
        ("postgres".to_owned(), db.name.clone(), "pgtest".to_owned())
    );
    let mut admin = db.admin().connect().await.unwrap();
    assert_eq!(
        who(&mut admin).await,
        (
            "postgres".to_owned(),
            "postgres".to_owned(),
            "pgtest".to_owned()
        )
    );
    assert_eq!(db.pool.options().get_max_connections(), 2);
}

#[tokio::test]
async fn the_url_is_the_owner_in_the_socket_form_both_parsers_read() {
    let db = TestDb::empty().await;
    let url = db.url();
    assert!(url.starts_with("postgres://pgtest-"), "{url}");
    assert!(url.ends_with(&format!(":5432/{}", db.name)), "{url}");
    let mut through_socket_url = pg::socket_url(&url, "herald")
        .unwrap()
        .connect()
        .await
        .unwrap();
    assert_eq!(
        who(&mut through_socket_url).await,
        (db.name.clone(), db.name.clone(), "herald".to_owned())
    );
    let mut through_database_url = pg::database_url(&url)
        .unwrap()
        .into_options()
        .connect()
        .await
        .unwrap();
    assert_eq!(who(&mut through_database_url).await.0, db.name);
}

/// A1: under a `PGPORT` that names another port, both parsers still reach the server.
/// `database_url` takes the port the URL names, and `socket_url` always sets [`pg::PORT`]. The
/// variable goes to a child of this binary, since the garden forbids the `unsafe` an in-process
/// `set_var` needs.
#[test]
fn the_url_reaches_the_server_under_another_pgport() {
    let run = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "the_url_is_the_owner_in_the_socket_form_both_parsers_read",
        ])
        .env("PGPORT", "5433")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        run.status.success() && stdout.contains(" 1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&run.stderr)
    );
}

#[tokio::test]
async fn migrated_applies_the_migrations_as_the_owner() {
    let db = TestDb::migrated(&migrator(&[
        (1, "CREATE TABLE settings (id int)"),
        (2, "CREATE TABLE shares (id int)"),
    ]))
    .await;
    assert_eq!(db.applied().await, [1, 2]);
    let owners: Vec<(String, String)> = sqlx::query_as(
        "SELECT tablename::text, tableowner::text FROM pg_tables \
         WHERE schemaname = 'public' ORDER BY tablename",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let owned = |table: &str| (table.to_owned(), db.name.clone());
    assert_eq!(
        owners,
        [
            owned("_sqlx_migrations"),
            owned("settings"),
            owned("shares")
        ]
    );
}

#[tokio::test]
async fn the_refused_urls_fail_for_their_three_reasons() {
    let db = TestDb::migrated(&migrator(&[(1, "CREATE TABLE settings (id int)")])).await;
    let refused = db.visitor().await;
    let role = pg::socket_url(&refused.role, "x").unwrap().connect().await;
    assert_eq!(StoreError::from(role.unwrap_err()), StoreError::Credentials);
    let database = pg::socket_url(&refused.database, "x")
        .unwrap()
        .connect()
        .await;
    assert_eq!(
        StoreError::from(database.unwrap_err()),
        StoreError::NoDatabase
    );
    let mut visitor = pg::socket_url(&refused.privilege, "x")
        .unwrap()
        .connect()
        .await
        .unwrap();
    assert_eq!(who(&mut visitor).await.0, refused.visitor);
    let create = sqlx::raw_sql("CREATE TABLE planted (id int)")
        .execute(&mut visitor)
        .await
        .unwrap_err();
    assert_eq!(StoreError::from(create), StoreError::Privilege);
}

#[tokio::test]
async fn a_later_migration_and_an_edited_first_one_change_only_their_rows() {
    let db = TestDb::migrated(&migrator(&[
        (3, "CREATE TABLE settings (id int)"),
        (5, "CREATE TABLE shares (id int)"),
    ]))
    .await;
    db.record_later_migration().await;
    assert_eq!(db.applied().await, [3, 5, 9999]);
    let before: Vec<u8> =
        sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = 5")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    db.edit_first_migration().await;
    let after: Vec<(i64, Vec<u8>)> =
        sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        after,
        [(3, vec![0]), (5, before), (9999, vec![0])],
        "the lowest version's checksum changed, and no other"
    );
}

#[tokio::test]
#[should_panic(expected = "no migration applied to edit")]
async fn editing_with_no_migration_applied_panics_naming_why() {
    let db = TestDb::migrated(&migrator(&[])).await;
    db.edit_first_migration().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn until_waiting_counts_the_owners_statements_behind_a_held_lock_and_no_others() {
    let db = TestDb::migrated(&migrator(&[(1, "CREATE TABLE shares (id int)")])).await;
    let held = db
        .holding("LOCK TABLE shares IN ACCESS EXCLUSIVE MODE")
        .await;
    let mut superuser = db.options().username("postgres").connect().await.unwrap();
    let superusers = tokio::spawn(async move {
        sqlx::query("SELECT count(*) FROM shares")
            .execute(&mut superuser)
            .await
            .map(|_| ())
    });
    let not_yet = tokio::time::timeout(Duration::from_millis(500), db.until_waiting(1)).await;
    assert!(
        not_yet.is_err(),
        "a superuser's wait counted as the owner's"
    );
    let mut owner = db.options().connect().await.unwrap();
    let owners = tokio::spawn(async move {
        sqlx::query("SELECT count(*) FROM shares")
            .execute(&mut owner)
            .await
            .map(|_| ())
    });
    db.until_waiting(1).await;
    assert!(
        !owners.is_finished(),
        "the owner's statement passed a held lock"
    );
    held.rollback().await.unwrap();
    owners.await.unwrap().unwrap();
    superusers.await.unwrap().unwrap();
}

#[tokio::test]
#[should_panic(expected = "0 of the role's statements wait for a lock, not 1")]
async fn until_waiting_fails_after_ten_seconds_naming_the_count() {
    let db = TestDb::empty().await;
    db.until_waiting(1).await;
}

#[tokio::test]
async fn the_servers_own_pg_dump_reaches_it_over_the_socket_dir() {
    let db = TestDb::migrated(&migrator(&[(1, "CREATE TABLE settings (id int)")])).await;
    let dumped = Command::new(db.binary_dir().join("pg_dump"))
        .arg(format!("--host={}", db.socket_dir().display()))
        .arg(format!("--port={}", pg::PORT))
        .args(["--username", &db.name, "--schema-only", &db.name])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&dumped.stderr);
    assert!(dumped.status.success(), "{stderr}");
    let schema = String::from_utf8(dumped.stdout).unwrap();
    assert!(schema.contains("CREATE TABLE public.settings"), "{schema}");
}

#[tokio::test]
async fn nothing_answers_at_an_empty_private_folder() {
    let url = nothing_answers();
    assert_eq!(nothing_answers(), url, "one folder per process");
    let options = pg::socket_url(&url, "x").unwrap();
    let folder = options.get_socket().unwrap().clone();
    let meta = std::fs::metadata(&folder).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    let refused = options.connect().await.unwrap_err();
    assert_eq!(StoreError::from(refused), StoreError::Unreachable);
}
