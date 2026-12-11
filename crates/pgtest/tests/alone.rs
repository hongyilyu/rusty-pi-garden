//! A server of a test's own, and its stop.

mod support;

use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use pg::StoreError;
use pgtest::{OwnServer, TestDb};
use sqlx::ConnectOptions;
use support::{lives, migrator, postmaster_of, works_in};

#[tokio::test]
async fn a_stopped_own_server_answers_nothing_and_keeps_its_files_until_the_database_drops() {
    let (db, server) = TestDb::alone(&migrator(&[(1, "CREATE TABLE settings (id int)")])).await;
    assert_eq!(db.applied().await, [1]);
    let shared = TestDb::empty().await;
    assert_ne!(
        shared.socket_dir(),
        db.socket_dir(),
        "alone shares no server"
    );
    let (data, pm) = postmaster_of(&db).await;
    let socket = db.socket_dir().to_owned();

    server.stop().await;
    assert!(!works_in(pm, &data), "the postmaster runs after stop");
    let refused = db.options().connect().await.unwrap_err();
    assert_eq!(StoreError::from(refused), StoreError::Unreachable);
    assert!(
        data.exists() && socket.exists(),
        "the files went before the database dropped"
    );
    let answer: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(&shared.pool)
        .await
        .unwrap();
    assert_eq!(answer, 1, "the shared server stopped with the test's own");

    drop(db);
    for path in [&data, &socket, &data.with_extension("lock")] {
        assert!(!path.exists(), "{} outlived its server", path.display());
    }
}

/// A server of its own whose postmaster is gone and whose `postmaster.pid` is back, naming
/// `sleeper`: a live process of this test's that is no postmaster, as a reused pid would be after
/// a postmaster died unclean. pgtest must not signal it. The postmaster stops cleanly first, so
/// it leaves no shared memory behind, and its file is written again by hand.
async fn after_a_dead_postmaster() -> (TestDb, OwnServer, PathBuf, Child) {
    let (db, server) = TestDb::alone(&migrator(&[(1, "CREATE TABLE settings (id int)")])).await;
    let (data, pm) = postmaster_of(&db).await;
    let pid_file = data.join("postmaster.pid");
    let held = std::fs::read_to_string(&pid_file).unwrap();
    assert!(
        Command::new("kill")
            .args(["-INT", "--", &pm.to_string()])
            .status()
            .unwrap()
            .success()
    );
    let asked = Instant::now();
    while lives(pm) || pid_file.exists() {
        assert!(
            asked.elapsed() < Duration::from_secs(30),
            "the postmaster {pm} did not stop"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let sleeper = Command::new("sleep").arg("600").spawn().unwrap();
    let rest = held.split_once('\n').unwrap().1;
    std::fs::write(&pid_file, format!("{}\n{rest}", sleeper.id())).unwrap();
    (db, server, data, sleeper)
}

/// Asserts that `sleeper` got no signal and is still running, then ends it.
fn assert_unsignalled(mut sleeper: Child) {
    let exited = sleeper.try_wait().unwrap();
    sleeper.kill().unwrap();
    sleeper.wait().unwrap();
    assert_eq!(
        exited, None,
        "pgtest signalled the pid a dead postmaster's file names"
    );
}

#[tokio::test]
async fn a_dead_postmasters_pid_file_gets_its_pid_no_signal_from_the_drop() {
    let (db, server, data, sleeper) = after_a_dead_postmaster().await;
    let socket = db.socket_dir().to_owned();
    drop(server);
    drop(db);
    assert_unsignalled(sleeper);
    for path in [&data, &socket, &data.with_extension("lock")] {
        assert!(!path.exists(), "{} outlived its server", path.display());
    }
}

#[tokio::test]
async fn a_dead_postmasters_pid_file_gets_its_pid_no_signal_from_stop() {
    let (db, server, data, sleeper) = after_a_dead_postmaster().await;
    server.stop().await;
    assert!(
        data.exists(),
        "stop() removed the files before the TestDb dropped"
    );
    drop(db);
    assert_unsignalled(sleeper);
    assert!(!data.exists(), "{} outlived its server", data.display());
}
