//! The shared server's life, in a test binary of its own, so no other test holds the server while
//! this one watches it stop.

mod support;

use pgtest::TestDb;
use support::{lives, postmaster_of, works_in};

#[tokio::test]
async fn two_databases_share_one_server_which_stops_after_the_last_drops() {
    let first = TestDb::empty().await;
    let second = TestDb::empty().await;
    assert_ne!(first.name, second.name);
    assert_eq!(first.socket_dir(), second.socket_dir());
    let (data, pm) = postmaster_of(&first).await;
    assert_eq!(postmaster_of(&second).await, (data.clone(), pm));
    let socket = first.socket_dir().to_owned();
    let lock = data.with_extension("lock");
    assert!(works_in(pm, &data) && socket.exists() && lock.exists());

    drop(first);
    assert!(
        works_in(pm, &data),
        "the server stopped while a database was on it"
    );
    let answer: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(&second.pool)
        .await
        .unwrap();
    assert_eq!(answer, 1);

    drop(second);
    assert!(
        !lives(pm),
        "the server runs after its last database dropped"
    );
    for path in [&data, &socket, &lock] {
        assert!(!path.exists(), "{} outlived its server", path.display());
    }

    let third = TestDb::empty().await;
    assert_ne!(
        postmaster_of(&third).await.0,
        data,
        "a fresh server, in fresh folders"
    );
}
