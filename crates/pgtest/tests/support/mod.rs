//! What the tests share: a migrator of SQL texts, and what they read of a server's processes,
//! through `/proc`.
#![allow(dead_code, reason = "each test binary uses only some of these")]

use std::path::{Path, PathBuf};

use pgtest::TestDb;
use sqlx::SqlStr;
use sqlx::migrate::{Migration, MigrationType, Migrator};

/// A migrator of `migrations`, each a version and its statements.
pub fn migrator(migrations: &[(i64, &'static str)]) -> Migrator {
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

/// The data folder and the postmaster's pid of `db`'s server, as its superuser sees them.
pub async fn postmaster_of(db: &TestDb) -> (PathBuf, u32) {
    let data: String = sqlx::query_scalar("SELECT current_setting('data_directory')")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let pid_file = std::fs::read_to_string(Path::new(&data).join("postmaster.pid")).unwrap();
    let pm = pid_file.lines().next().unwrap().parse().unwrap();
    (PathBuf::from(data), pm)
}

/// Whether the process `pid` runs in the folder `data`, as a live postmaster of it does.
pub fn works_in(pid: u32, data: &Path) -> bool {
    std::fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| cwd == data)
}

/// Whether the process `pid` still runs: its `/proc` entry exists and it is not a zombie. A
/// stopped process runs. Unlike [`works_in`], it stays true for a process whose folder is gone.
pub fn lives(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| stat[stat.rfind(')')? + 2..].chars().next())
        .is_some_and(|state| !matches!(state, 'Z' | 'X'))
}
