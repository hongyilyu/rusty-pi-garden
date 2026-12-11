//! A test that panics stops the servers it held and removes their files as it unwinds, paused or
//! not. Each test runs its body on a thread of its own, so this binary sees the unwind end. The
//! binary is its own, so no other test holds the shared server while one watches it stop.

mod support;

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use pgtest::TestDb;
use sqlx::migrate::Migrator;
use support::{lives, postmaster_of};

/// What a panicking test's server left: its data folder, postmaster and socket folder.
struct Held {
    data: PathBuf,
    pm: u32,
    socket: PathBuf,
}

/// Runs `test` on a thread of its own, on a current-thread runtime as `#[tokio::test]` gives,
/// with a sender for the server it holds. Returns that server and when the panic began, once the
/// thread has unwound.
fn panics<F>(
    test: impl FnOnce(mpsc::Sender<(Held, Instant)>) -> F + Send + 'static,
) -> (Held, Instant)
where
    F: Future<Output = ()>,
{
    let (sent, held) = mpsc::channel();
    let joined = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(test(sent));
    })
    .join();
    assert!(joined.is_err(), "the test did not panic");
    held.recv()
        .expect("the test sent its server before it panicked")
}

/// Asserts that the server `held` is gone, its postmaster and its files.
fn assert_gone(held: &Held) {
    assert!(!lives(held.pm), "the postmaster outlived the unwind");
    for path in [&held.data, &held.socket, &held.data.with_extension("lock")] {
        assert!(!path.exists(), "{} outlived the unwind", path.display());
    }
}

#[test]
fn a_panicking_test_stops_the_shared_server_and_removes_its_files() {
    let (held, _) = panics(|sent| async move {
        let db = TestDb::empty().await;
        let (data, pm) = postmaster_of(&db).await;
        let socket = db.socket_dir().to_owned();
        sent.send((Held { data, pm, socket }, Instant::now()))
            .unwrap();
        panic!("the test fails");
    });
    assert_gone(&held);
}

#[test]
fn a_panic_while_paused_resumes_and_stops_the_server() {
    let (held, panicked) = panics(|sent| async move {
        let (db, mut server) = TestDb::alone(&Migrator::with_migrations(Vec::new())).await;
        let (data, pm) = postmaster_of(&db).await;
        let socket = db.socket_dir().to_owned();
        let _paused = server.pause();
        sent.send((Held { data, pm, socket }, Instant::now()))
            .unwrap();
        panic!("the test fails while paused");
    });
    let took = panicked.elapsed();
    assert!(
        took < Duration::from_secs(10),
        "the unwind took {took:?}, as if pg_ctl waited on a paused server"
    );
    assert_gone(&held);
}
