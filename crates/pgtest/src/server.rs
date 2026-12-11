//! The servers: the one a test binary shares, and a test's own. The [crate doc](crate) says how
//! their start and stop block the calling test's runtime thread.

use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Once, Weak};
use std::time::Duration;

use postgresql_embedded::{BOOTSTRAP_SUPERUSER, PostgreSQL, Settings, Status, VersionReq};
use sqlx::postgres::PgConnectOptions;
use tokio::sync::Mutex;

use crate::folders::{self, Claim, StemFiles};
use crate::{PG_VERSION, ident, postmaster};

/// Where postgresql_embedded downloads the archive from on a cache miss: its default,
/// `postgresql_archive::configuration::theseus::URL`, which it does not re-export.
const RELEASES: &str = "https://github.com/theseus-rs/postgresql-binaries";

/// The superuser's password, which initdb insists on. Nothing logs in with it: the server's one
/// `pg_hba.conf` line is peer auth over the socket.
const INITDB_PASSWORD: &str = "unused: peer auth only";

/// The application name of every connection the harness makes, so a test can tell them from the
/// app's own. An app that reads `url()` through `pg::socket_url` reports the name it passes, and
/// one that reads it through `pg::database_url` reports `PGAPPNAME`, or no name when that is unset.
const APPLICATION_NAME: &str = "pgtest";

/// The server this binary's tests share while any of them holds a database on it. A `Weak`, so
/// the last `TestDb` on it to drop stops it.
static SHARED: Mutex<Weak<Server>> = Mutex::const_new(Weak::new());

/// The sweep of killed runs' servers, once per process, before its first server starts.
static SWEPT: Once = Once::new();

/// One running PostgreSQL and its files. It holds no pool and no connection, since each test's
/// runtime makes its own, so it outlives any one test's runtime.
pub(crate) struct Server {
    /// `None` while the server starts, so a start that panics still drops into Drop and removes
    /// the folders and the lock. `Some` from then until Drop takes it, to stop the server at the
    /// step its order needs.
    postgres: Option<PostgreSQL>,
    files: StemFiles,
    /// The one of `files.sockets` the server listens in.
    socket: PathBuf,
    /// The stem's lock, held until the files are gone.
    claim: Claim,
}

impl Server {
    /// The shared server, started if none runs. The lock is held across the start, so two tests
    /// that find none start one, and a start that panics leaves the next test free to start one.
    pub(crate) async fn shared() -> Arc<Server> {
        let mut shared = SHARED.lock().await;
        if let Some(server) = shared.upgrade() {
            return server;
        }
        let server = Arc::new(Server::start().await);
        *shared = Arc::downgrade(&server);
        server
    }

    /// A started server of the caller's own, its data folder in `target/tmp/pg`.
    pub(crate) async fn start() -> Server {
        let root = folders::root();
        SWEPT.call_once(|| folders::sweep(&root));
        Server::start_in(&root).await
    }

    /// A started server whose data folder is in `root`.
    async fn start_in(root: &Path) -> Server {
        let claim = Claim::take(root);
        let files = StemFiles::of(root, &claim.stem);
        folders::data_fits(&files.data).unwrap_or_else(|e| panic!("{e}"));
        let socket = folders::choose(&files.sockets).unwrap_or_else(|e| panic!("{e}"));
        let mut server = Server {
            postgres: None,
            files,
            socket,
            claim,
        };
        folders::make_private(&server.socket);
        let mut postgres = PostgreSQL::new(server.settings());
        set_up(&mut postgres).await;
        std::fs::remove_file(&server.files.password)
            .unwrap_or_else(|e| panic!("remove the password file initdb read: {e}"));
        server.configure();
        if let Err(e) = postgres.start().await {
            let log =
                std::fs::read_to_string(server.files.data.join("start.log")).unwrap_or_default();
            panic!("start the tests' PostgreSQL: {e}\nits log:\n{log}");
        }
        server.postgres = Some(postgres);
        server
    }

    /// The settings of this server, every field written: `Settings::new()` makes two temp
    /// folders it never removes. No socket folder and no configuration, since both reach `sh`
    /// unquoted on pg_ctl's line; [`Server::configure`] writes them to `postgresql.conf` instead.
    fn settings(&self) -> Settings {
        let home = std::env::home_dir().expect("a home folder, for ~/.theseus");
        Settings {
            releases_url: RELEASES.to_owned(),
            version: VersionReq::parse(PG_VERSION).expect("PG_VERSION is a version requirement"),
            installation_dir: home.join(".theseus").join("postgresql"),
            password_file: self.files.password.clone(),
            data_dir: self.files.data.clone(),
            host: "localhost".to_owned(),
            port: pg::PORT,
            username: BOOTSTRAP_SUPERUSER.to_owned(),
            password: INITDB_PASSWORD.to_owned(),
            temporary: false,
            // Read only by postgresql_embedded's tokio path. `pg_ctl -w` bounds a start and a
            // stop with its own 60 seconds.
            timeout: None,
            configuration: HashMap::new(),
            trust_installation_dir: false,
            socket_dir: None,
        }
    }

    /// Writes the peer-only `pg_hba.conf` and its map, and appends the server's settings to
    /// `postgresql.conf`.
    fn configure(&self) {
        write(
            &self.files.data.join("pg_hba.conf"),
            "local all all peer map=tests\n",
        );
        write(
            &self.files.data.join("pg_ident.conf"),
            &format!("tests {} all\n", ident(&os_user())),
        );
        let socket = self
            .socket
            .to_str()
            .expect("the socket folder is UTF-8, as folders::choose checks");
        let settings = [
            ("listen_addresses", conf_string("")),
            ("unix_socket_directories", conf_string(&ident(socket))),
            ("unix_socket_permissions", "0700".to_owned()),
            ("fsync", "off".to_owned()),
            ("synchronous_commit", "off".to_owned()),
            ("full_page_writes", "off".to_owned()),
            ("shared_buffers", conf_string("32MB")),
            ("max_connections", "200".to_owned()),
        ];
        let lines: String = settings
            .iter()
            .map(|(name, value)| format!("{name} = {value}\n"))
            .collect();
        let conf = self.files.data.join("postgresql.conf");
        OpenOptions::new()
            .append(true)
            .open(&conf)
            .and_then(|mut file| file.write_all(format!("\n# pgtest\n{lines}").as_bytes()))
            .unwrap_or_else(|e| panic!("append the settings to {}: {e}", conf.display()));
    }

    /// `role` on `database` over this server's socket, as the harness connects.
    pub(crate) fn options(&self, role: &str, database: &str) -> PgConnectOptions {
        pg::socket_options(&self.socket, role, database, APPLICATION_NAME)
    }

    pub(crate) fn socket_dir(&self) -> &Path {
        &self.socket
    }

    pub(crate) fn binary_dir(&self) -> PathBuf {
        self.postgres().settings().binary_dir()
    }

    /// Removes the `postmaster.pid` a dead postmaster left, as on SIGKILL or the OOM killer.
    /// pg_ctl sends its stop to whatever pid that file names, unchecked, so a reused pid would get
    /// it. Call it only where `/proc` can be read and [`postmaster::postmaster`] found no
    /// postmaster, since only then is the postmaster known to be dead.
    fn forget_a_dead_postmaster(&self) {
        let _ = std::fs::remove_file(self.files.data.join("postmaster.pid"));
    }

    fn postgres(&self) -> &PostgreSQL {
        self.postgres
            .as_ref()
            .expect("a Server holds its PostgreSQL until it drops")
    }
}

impl Drop for Server {
    /// Stops the server and removes its files. A paused server is resumed first, every time, so a
    /// forgotten `Paused` cannot leave pg_ctl waiting on stopped processes. A postmaster that stays
    /// past pg_ctl and SIGQUIT keeps its files and its lock file for the next run's sweep. Never
    /// panics, since a panic here would fail whichever test dropped last.
    fn drop(&mut self) {
        let data = &self.files.data;
        let pm = postmaster::postmaster(data);
        if let Some(pm) = pm {
            postmaster::thaw(pm);
        } else if postmaster::proc_readable() {
            self.forget_a_dead_postmaster();
        }
        // postgresql_embedded's own drop: `pg_ctl stop -m fast -w` while postmaster.pid exists.
        drop(self.postgres.take());
        let gone = match pm {
            Some(pm) => postmaster::end(pm, data),
            None => !data.join("postmaster.pid").exists(),
        };
        if gone && self.files.remove_with(&self.socket) {
            folders::remove(&self.claim.path);
        }
    }
}

/// The handle on a server of a test's own, from `TestDb::alone`: the one thing that can stop or
/// pause it. Its `TestDb` keeps the server too, so a stopped server's files stay until both are
/// gone.
pub struct OwnServer {
    pub(crate) server: Arc<Server>,
}

impl OwnServer {
    /// Stops the server, `pg_ctl stop -m fast`, then SIGQUIT if the postmaster stays, so the
    /// database is down for whatever the test does next. A paused server is resumed first. A
    /// server whose postmaster already died is left as it is, its stale `postmaster.pid` removed
    /// unsignalled.
    ///
    /// # Panics
    ///
    /// When the postmaster is still running 10 seconds after SIGQUIT, or, where its pid cannot be
    /// verified, when pg_ctl fails.
    pub async fn stop(self) {
        let server = &self.server;
        let data = &server.files.data;
        let Some(pm) = postmaster::postmaster(data) else {
            if postmaster::proc_readable() {
                server.forget_a_dead_postmaster();
            } else {
                server
                    .postgres()
                    .stop()
                    .await
                    .unwrap_or_else(|e| panic!("stop the test's own PostgreSQL: {e}"));
            }
            return;
        };
        postmaster::thaw(pm);
        // pg_ctl's own failure does not matter: SIGQUIT follows, and the postmaster's going is
        // what the test needs.
        let _ = server.postgres().stop().await;
        assert!(
            postmaster::end(pm, data),
            "the test's own PostgreSQL, pid {pm}, still runs after pg_ctl stop and SIGQUIT"
        );
    }

    /// Freezes the server: SIGSTOP to the postmaster, a wait until it has stopped, then SIGSTOP to
    /// each of its children, every backend among them. A statement sent from now on, on a
    /// connection already open or a new one, gets no answer and no error, as from a PostgreSQL
    /// that hangs, until the [`Paused`] is resumed or dropped. It borrows this handle, so the
    /// server cannot be stopped or paused again meanwhile.
    ///
    /// # Panics
    ///
    /// When the postmaster's pid cannot be verified, as where `/proc` does not show it, when
    /// `kill` fails, or when the postmaster has not stopped 5 seconds after SIGSTOP.
    pub fn pause(&mut self) -> Paused<'_> {
        let data = &self.server.files.data;
        let pm = postmaster::postmaster(data).unwrap_or_else(|| {
            panic!(
                "pause: no running postmaster has {} as its working folder",
                data.display()
            )
        });
        assert!(
            postmaster::freeze(pm),
            "kill -STOP -- {pm} failed, or the postmaster did not stop within 5 seconds"
        );
        Paused { owner: self }
    }
}

/// A server [`OwnServer::pause`] froze. It resumes when this is resumed or dropped, a panic's
/// unwind included.
#[must_use = "dropping it resumes the server at once"]
pub struct Paused<'a> {
    owner: &'a mut OwnServer,
}

impl Paused<'_> {
    /// Lets the server run again, SIGCONT to the postmaster's children and then to it, and its
    /// connections' statements get their answers. The same as dropping it, by name.
    pub fn resume(self) {}
}

impl Drop for Paused<'_> {
    fn drop(&mut self) {
        if let Some(pm) = postmaster::postmaster(&self.owner.server.files.data) {
            let resumed = postmaster::thaw(pm);
            assert!(
                resumed || std::thread::panicking(),
                "kill -CONT -- {pm} failed"
            );
        }
    }
}

/// Installs PostgreSQL on a cache miss and runs initdb. A miss takes a file lock beside the cache
/// first, so the tests of every process on the machine download the archive once: the archive's
/// own lock file excludes nothing. A hit takes no lock.
async fn set_up(postgres: &mut PostgreSQL) {
    let _installing = if postgres.status() == Status::NotInstalled {
        let home = std::env::home_dir().expect("a home folder, for ~/.theseus");
        Some(locked(&home.join(".theseus").join("pgtest-install.lock")).await)
    } else {
        None
    };
    postgres
        .setup()
        .await
        .unwrap_or_else(|e| panic!("install PostgreSQL {PG_VERSION} and run initdb: {e}"));
}

/// How often [`locked`] tries a lock another holder has.
const LOCK_POLL: Duration = Duration::from_millis(100);

/// The file `path`, made with its folder if missing, and locked. The wait for another holder
/// yields to the runtime between tries, so the holder can be a task this thread polls: two
/// constructors joined in one task, or two tests on one current-thread runtime, on a cache miss.
async fn locked(path: &Path) -> File {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)
            .unwrap_or_else(|e| panic!("make {}: {e}", folder.display()));
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    loop {
        match file.try_lock() {
            Ok(()) => return file,
            Err(TryLockError::WouldBlock) => tokio::time::sleep(LOCK_POLL).await,
            Err(TryLockError::Error(e)) => panic!("lock {}: {e}", path.display()),
        }
    }
}

fn write(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
}

/// The OS user the tests run as, from `id -un`: the one user the peer map lets in. Not `$USER`,
/// which can be unset or stale.
fn os_user() -> String {
    let id = Command::new("id")
        .arg("-un")
        .output()
        .unwrap_or_else(|e| panic!("run id -un: {e}"));
    let user = String::from_utf8(id.stdout).expect("id -un prints UTF-8");
    let user = user.trim_end_matches('\n');
    assert!(
        id.status.success() && !user.is_empty(),
        "id -un names no user"
    );
    user.to_owned()
}

/// `value` as a `postgresql.conf` string: in single quotes, with each `'` and `\` doubled.
fn conf_string(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use sqlx::{ConnectOptions, Connection};

    use super::*;

    #[test]
    fn a_folder_is_one_quoted_element_of_a_quoted_conf_string() {
        assert_eq!(conf_string(""), "''");
        assert_eq!(conf_string("it's a\\b"), "'it''s a\\\\b'");
        assert_eq!(
            conf_string(&ident("/t/a b,c'd\"e\\f")),
            "'\"/t/a b,c''d\"\"e\\\\f\"'"
        );
    }

    /// pg_ctl hands sh `-D "<data folder>"`, and the socket folder is a list element of a conf
    /// string, so a folder holding a space, a comma and a single quote must reach PostgreSQL as
    /// itself on both paths. The root is in the temp folder, so the socket's path fits under it
    /// whatever the checkout's length.
    #[tokio::test]
    async fn a_server_starts_under_a_root_holding_a_space_a_comma_and_a_quote() {
        let root = std::env::temp_dir().join(format!("pgtest {} a,b'c", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let server = Server::start_in(&root).await;
        assert!(
            server.socket_dir().starts_with(&root),
            "{:?}",
            server.socket
        );
        let url = pg::socket_url_of(server.socket_dir(), "postgres", "postgres");
        for options in [
            pg::socket_url(&url, APPLICATION_NAME).unwrap(),
            pg::database_url(&url).unwrap().into_options(),
        ] {
            let mut connection = options.connect().await.unwrap();
            let (data, sockets): (String, String) = sqlx::query_as(
                "SELECT current_setting('data_directory'), \
                 current_setting('unix_socket_directories')",
            )
            .fetch_one(&mut connection)
            .await
            .unwrap();
            assert_eq!(Path::new(&data), server.files.data);
            assert_eq!(sockets, ident(server.socket_dir().to_str().unwrap()));
            connection.close().await.unwrap();
        }
        let (data, socket) = (server.files.data.clone(), server.socket.clone());
        drop(server);
        assert!(!data.exists() && !socket.exists(), "{data:?} {socket:?}");
        std::fs::remove_dir(&root).expect("the server left nothing in its root");
    }

    /// Q7: a data path sh would not take as itself inside pg_ctl's double quotes is refused,
    /// naming CARGO_TARGET_DIR, before initdb writes anything under the root.
    #[tokio::test]
    async fn a_root_holding_a_dollar_is_refused_before_initdb() {
        let root = std::env::temp_dir().join(format!("pgtest {} a$b", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let start = tokio::spawn({
            let root = root.clone();
            async move { Server::start_in(&root).await }
        });
        let Err(refused) = start.await else {
            panic!("start_in started a server under {root:?}");
        };
        let refused = refused.into_panic();
        let refused = refused
            .downcast_ref::<String>()
            .expect("a formatted panic message");
        assert!(refused.contains("CARGO_TARGET_DIR"), "{refused}");
        assert!(refused.contains("'$'"), "{refused}");
        let left: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(
            left.iter()
                .all(|name| name.to_string_lossy().ends_with(".lock")),
            "initdb ran: {left:?}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A wait for a lock another holder has yields to the runtime, so a holder that the same
    /// thread polls, as a second constructor joined in one task is on a cache miss, can finish
    /// and let it go. A wait that blocked would park the one thread both need.
    #[test]
    fn a_wait_for_a_held_lock_lets_its_holder_on_the_same_thread_let_go() {
        let path = std::env::temp_dir().join(format!("pgtest-{}-lock-wait", std::process::id()));
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn({
            let path = path.clone();
            move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .unwrap();
                runtime.block_on(async {
                    let held = locked(&path).await;
                    let let_go = async {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        drop(held);
                    };
                    tokio::join!(let_go, locked(&path));
                });
                done.send(()).unwrap();
            }
        });
        let waited = finished.recv_timeout(Duration::from_secs(10));
        std::fs::remove_file(&path).unwrap();
        assert!(
            waited.is_ok(),
            "the wait for the lock parked the thread its holder needs"
        );
    }
}
