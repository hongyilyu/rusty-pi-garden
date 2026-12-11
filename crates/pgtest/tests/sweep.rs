//! A test binary killed with SIGKILL leaves its server running, paused or not, and the next
//! process to start a server in the same `target/` stops it and removes its files, while a live
//! process's server and files stay. One test, in a binary of its own, so no server starts in this
//! process before the one under test.

mod support;

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Stdio};

use pgtest::TestDb;
use sqlx::migrate::Migrator;
use support::{lives, postmaster_of, works_in};

/// Set for a child run of this binary, to how it holds its server: `running` on the shared
/// server, or `paused` on a server of its own.
const CHILD: &str = "PGTEST_SWEEP_CHILD";

/// The start of the line a child prints its server's files on.
const MARK: &str = "pgtest-sweep-child:";

/// The child: a server, its postmaster's pid and its folders on stdout, then a wait for stdin to
/// close, after which its server stops as any test's does. The parent kills it before then, or
/// lets it finish.
#[tokio::test]
#[ignore = "a child of the_next_start_ends_killed_runs_servers_and_spares_a_live_runs"]
async fn holds_a_server_until_stdin_closes() {
    let Some(how) = std::env::var_os(CHILD) else {
        return;
    };
    let (db, mut own) = if how == "paused" {
        let (db, own) = TestDb::alone(&Migrator::with_migrations(Vec::new())).await;
        (db, Some(own))
    } else {
        (TestDb::empty().await, None)
    };
    let (data, pm) = postmaster_of(&db).await;
    if let Some(own) = own.as_mut() {
        std::mem::forget(own.pause());
    }
    println!(
        "{MARK}{pm}\t{}\t{}",
        data.display(),
        db.socket_dir().display()
    );
    std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
    drop(own);
    drop(db);
}

/// A child run of this binary and the server it printed.
struct Run {
    child: Child,
    /// Kept open, so the child's last lines have somewhere to go.
    _stdout: BufReader<ChildStdout>,
    pm: u32,
    data: PathBuf,
    socket: PathBuf,
}

impl Run {
    /// Starts a child that holds a server `how`, and returns once it has printed the server.
    fn start(how: &str) -> Run {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "holds_a_server_until_stdin_closes",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD, how)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        let printed = loop {
            line.clear();
            if stdout.read_line(&mut line).unwrap() == 0 {
                let mut stderr = String::new();
                child
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut stderr)
                    .unwrap();
                panic!("the {how} child printed no server: {stderr}");
            }
            if let Some(printed) = line.trim_end().strip_prefix(MARK) {
                break printed.to_owned();
            }
        };
        let mut fields = printed.split('\t');
        Run {
            pm: fields.next().unwrap().parse().unwrap(),
            data: PathBuf::from(fields.next().unwrap()),
            socket: PathBuf::from(fields.next().unwrap()),
            child,
            _stdout: stdout,
        }
    }

    /// SIGKILL, as a test binary killed mid-run gets.
    fn kill(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    /// The server's data folder, socket folder and lock file.
    fn files(&self) -> [PathBuf; 3] {
        [
            self.data.clone(),
            self.socket.clone(),
            self.data.with_extension("lock"),
        ]
    }
}

impl Drop for Run {
    /// Closes the child's stdin, so a child still running stops its server and exits, and waits
    /// for it. A killed child's postmaster that still runs in its data folder, or in what is left
    /// of it, as when the sweep failed, gets SIGCONT and SIGQUIT, so this test leaves no server
    /// behind.
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
        let cwd = std::fs::read_link(format!("/proc/{}/cwd", self.pm));
        let data = self.data.to_string_lossy();
        if lives(self.pm) && cwd.is_ok_and(|cwd| cwd.to_string_lossy().starts_with(&*data)) {
            for signal in ["-CONT", "-QUIT"] {
                let _ = Command::new("kill")
                    .args([signal, "--", &self.pm.to_string()])
                    .status();
            }
        }
    }
}

#[tokio::test]
async fn the_next_start_ends_killed_runs_servers_and_spares_a_live_runs() {
    // The live run starts first, so its own sweep runs before the others have died.
    let live = Run::start("running");
    let mut killed = Run::start("running");
    let mut paused = Run::start("paused");
    killed.kill();
    paused.kill();
    assert!(
        works_in(killed.pm, &killed.data),
        "the killed run's server outlives it"
    );
    assert!(
        works_in(paused.pm, &paused.data),
        "the paused run's server outlives it"
    );

    let db = TestDb::empty().await;
    let spared = works_in(live.pm, &live.data) && live.files().iter().all(|path| path.exists());
    for (run, what) in [(&killed, "killed"), (&paused, "paused")] {
        assert!(
            !lives(run.pm),
            "the {what} run's postmaster {} still lives after the sweep",
            run.pm
        );
        for path in run.files() {
            assert!(
                !path.exists(),
                "the {what} run's {} outlived the sweep",
                path.display()
            );
        }
    }
    let (pm, data) = (live.pm, live.data.clone());
    drop(live);
    drop(db);
    assert!(
        spared,
        "the sweep ended a live run's server or removed its files: pid {pm}, {}",
        data.display()
    );
}
