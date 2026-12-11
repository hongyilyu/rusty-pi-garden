//! A paused server, and the process facts the pause rests on: the postmaster's working folder is
//! its data folder, and every backend is its child.

mod support;

use std::time::{Duration, Instant};

use pgtest::TestDb;
use sqlx::ConnectOptions;
use sqlx::migrate::Migrator;
use sqlx::postgres::PgPool;
use support::{lives, postmaster_of};
use tokio::task::JoinHandle;

/// The parent's pid of `pid`, from `/proc/<pid>/stat`.
fn parent_of(pid: u32) -> u32 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields: Vec<&str> = stat[stat.rfind(')').unwrap() + 2..].split(' ').collect();
    fields[1].parse().unwrap()
}

/// `SELECT 1` on `pool`, on a task of its own.
fn select_one(pool: &PgPool) -> JoinHandle<i32> {
    let pool = pool.clone();
    tokio::spawn(async move {
        sqlx::query_scalar("SELECT 1")
            .fetch_one(&pool)
            .await
            .unwrap()
    })
}

#[tokio::test]
async fn the_postmaster_works_in_its_data_folder_and_every_backend_is_its_child() {
    let db = TestDb::empty().await;
    let (data, pm) = postmaster_of(&db).await;
    assert_eq!(
        std::fs::read_link(format!("/proc/{pm}/cwd")).unwrap(),
        std::fs::canonicalize(&data).unwrap()
    );
    let backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        parent_of(backend.unsigned_abs()),
        pm,
        "a backend is the postmaster's child"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_server_answers_nothing_until_it_resumes() {
    let (db, mut server) = TestDb::alone(&Migrator::with_migrations(Vec::new())).await;
    assert!(db.applied().await.is_empty());

    let paused = server.pause();
    let answer = select_one(&db.pool);
    let options = db.options();
    let connected = tokio::spawn(async move { options.connect().await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!answer.is_finished(), "a paused server answered");
    assert!(
        !connected.is_finished(),
        "a paused server took a connection"
    );
    paused.resume();
    let answered = tokio::time::timeout(Duration::from_secs(30), answer).await;
    assert_eq!(answered.unwrap().unwrap(), 1);
    let connected = tokio::time::timeout(Duration::from_secs(30), connected).await;
    assert!(
        connected.unwrap().unwrap().is_ok(),
        "the connection opened while paused"
    );

    let dropped = server.pause();
    let answer = select_one(&db.pool);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!answer.is_finished(), "a paused server answered");
    drop(dropped);
    let answered = tokio::time::timeout(Duration::from_secs(30), answer).await;
    assert_eq!(answered.unwrap().unwrap(), 1, "dropping a Paused resumes");
}

#[tokio::test]
async fn a_forgotten_paused_still_lets_the_server_stop_and_its_files_go() {
    let (db, mut server) = TestDb::alone(&Migrator::with_migrations(Vec::new())).await;
    let (data, pm) = postmaster_of(&db).await;
    let socket = db.socket_dir().to_owned();
    std::mem::forget(server.pause());

    let dropped = Instant::now();
    drop(server);
    drop(db);
    assert!(!lives(pm), "the postmaster outlived its handles");
    assert!(
        dropped.elapsed() < Duration::from_secs(45),
        "the stop took {:?}, as if pg_ctl waited on a stopped postmaster",
        dropped.elapsed()
    );
    for path in [&data, &socket, &data.with_extension("lock")] {
        assert!(!path.exists(), "{} outlived its server", path.display());
    }
}

/// Q13: stop() resumes a paused server before it stops it, so pg_ctl does not wait out its 60
/// seconds on a postmaster that cannot act.
#[tokio::test]
async fn stop_resumes_a_forgotten_paused_server_first() {
    let (db, mut server) = TestDb::alone(&Migrator::with_migrations(Vec::new())).await;
    let (data, pm) = postmaster_of(&db).await;
    std::mem::forget(server.pause());

    let asked = Instant::now();
    server.stop().await;
    let took = asked.elapsed();
    assert!(
        took < Duration::from_secs(30),
        "stop took {took:?}, as if pg_ctl waited on a stopped postmaster"
    );
    assert!(!lives(pm), "the postmaster outlived stop()");
    assert!(
        data.exists(),
        "stop() removed the files before the TestDb dropped"
    );
    drop(db);
}
