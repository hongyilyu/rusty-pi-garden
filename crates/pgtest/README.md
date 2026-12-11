# pgtest

A real PostgreSQL 17 for an app's tests, reached as a release reaches the Pi's. The server listens on a Unix socket only, every login is peer auth, and each test's database is owned by a role of its own. An app takes pgtest as a dev-dependency only, so postgresql_embedded never reaches a release build.

pgtest writes no log line. Every failure to stage a test panics with what to fix.

## Use it in a test

```rust
static MIGRATOR: Migrator = sqlx::migrate!();

#[tokio::test]
async fn a_database_a_later_release_migrated_exits_65() {
    let db = pgtest::TestDb::migrated(&MIGRATOR).await;   // or TestDb::empty()
    db.record_later_migration().await;
    let (code, stderr) = run_app().env("DATABASE_URL", db.url()).output();
    assert_eq!(code, Some(65));
    assert_eq!(db.applied().await, [1, 9999]);
}
```

- `TestDb::empty()` and `TestDb::migrated(&MIGRATOR)` give a fresh database on the server the test binary shares. The server starts with the first and stops when the last `TestDb` on it drops, a panic's unwind included.
- `db.pool` is the superuser on the test's database, for the rows a test plants. `db.url()` is the owner's URL in the socket form both of pg's parsers and libpq read. It names port 5432, so `PGPORT` does not move it. `db.options()` is the owner's connect options.
- `db.name` is the database's name and its owner's, such as `pgtest-3`. Put it into SQL text through `pgtest::ident(&db.name)`, and bind it as a value. The hyphen makes an unquoted name fail at once.
- `db.visitor()` gives the URLs the server refuses: an unknown role, a missing database, and a role that may connect and owns nothing. `db.record_later_migration()` and `db.edit_first_migration()` make the two databases a release must refuse. `pgtest::nothing_answers()` is a URL no server answers.
- `db.holding("LOCK TABLE ...")` holds a lock as the superuser, and `db.until_waiting(n)` returns once `n` of the owner's statements wait for one.
- `db.socket_dir()` and `db.binary_dir()` serve the server's own programs, such as `pg_dump --host=<socket_dir> --port=5432`.

A test that stops or pauses its server takes one of its own:

```rust
let (db, mut server) = pgtest::TestDb::alone(&MIGRATOR).await;
let paused = server.pause();   // no statement gets an answer
paused.resume();               // or drop it
server.stop().await;           // the database is down for the rest of the test
```

A shared server has no `OwnServer`, so a test cannot stop or pause a server other tests use. initdb, `pg_ctl start` and `pg_ctl stop` block the test's runtime thread while they run, so a test that spawns tasks across a start uses `#[tokio::test(flavor = "multi_thread")]`.

## Depend on it

```toml
[dev-dependencies]
pgtest = { git = "https://github.com/hongyilyu/rusty-pi-garden", rev = "<commit>" }
```

Pin the same `rev` as the app's `pg`. A test crate of the app's own, such as herald's `testkit`, takes pgtest as a normal dependency and is itself a dev-dependency.

The data folder is in `target/tmp/pg`. The socket's path must fit a Unix socket's 107 bytes, so with a long checkout path the socket's folder falls back to `$XDG_RUNTIME_DIR`, then to the temp folder. A machine's first run downloads PostgreSQL 17.7.0, about 37 MB, into `~/.theseus/postgresql`. CI caches that folder under the key `theseus-postgresql-${{ runner.os }}-${{ hashFiles('Cargo.lock') }}` with the restore key `theseus-postgresql-${{ runner.os }}-`.

## Decisions

The owner's judge ruled on each of these. A ruling's id is in brackets.

- The one transport is a Unix socket with peer auth, `listen_addresses = ''` and the single `pg_hba.conf` line `local all all peer map=tests` [T1, E2]. reeve allows no password and no `trust` line in tests, CI or on the Pi, and a TCP port brings a port-pick race and its retry loop.
- The peer map's OS user comes from `id -un` [X3]. `$USER` can be unset or stale.
- Each test's role is named as its database and owns it, with CONNECT revoked from PUBLIC [T1]. That is the Pi's shape, and it lets herald's tests cut one role off on a shared server.
- Names are `pgtest-<n>`, with a hyphen, as plain `String`s [T1, Q2]. A missing `ident()` fails at its first run, which is the check a brand type would buy at the cost of a public type and an `.as_str()` at every bind.
- Every identifier goes through `ident()`, and every value is a bind parameter [T1]. `record_later_migration` binds its version, description and checksum too.
- One server per test binary, shared through a `Weak`, with a fresh database per test [T2]. The server stops when its last database drops, and there is no initdb semaphore and no start-retry loop, since no port can be raced.
- Stop and pause live on `OwnServer`, which only `TestDb::alone` returns [Q1]. `stop(self)` and `pause(&mut self)` make a double pause, a stop while paused and a pause of a shared server fail to compile, so the server keeps no state for them.
- A pause sends SIGSTOP to the postmaster, waits until `/proc` shows it stopped, then sends SIGSTOP to each of its children by pid [C1]. The by-pid freeze supersedes the group signal of T5 and Q13. Every PostgreSQL 17 child calls `setsid()`, so a signal to the postmaster's group reaches no backend, and a signal to each child's group would miss a child that has not called it yet. `kill` returns once the signal is queued, and a `fork()` already in flight still completes, so pause waits for the stop before it lists the children. A pause panics if the postmaster has not stopped within 5 seconds.
- A postmaster killed with SIGKILL while its server is paused leaves its frozen children behind, and nothing resumes them [C1]. The ruling leaves that gap open.
- Every pid pgtest signals is verified [Q13, E5]. The postmaster is the first line of `postmaster.pid`, and only while `/proc/<pid>/cwd` is the data folder. pgtest reads its children from `/proc` as it signals them. Where `/proc` cannot be read, pgtest signals nothing, `pause` panics, and a stop falls back to pg_ctl alone.
- Every stop resumes the server first, with no paused marker [Q13]. A forgotten `Paused` would otherwise leave pg_ctl waiting on stopped processes.
- pgtest stops servers and removes their files itself, with `temporary: false` [Q8]. postgresql_embedded's own drop ignores a failed stop and then removes the folders under a live server. A server that outlives pg_ctl and SIGQUIT keeps its files for the next sweep, and the drop never panics, since a panic there would fail whichever test dropped last.
- `OwnServer::stop` panics if the postmaster still runs [Q8]. A test that stopped its database must not go on against a live one.
- Each server's files are named for a stem `<pid>-<n>` whose lock file the process creates with `create_new` and holds locked for the files' life [Q3]. The kernel releases the lock on SIGKILL, and std opens files close-on-exec, so no postmaster inherits it.
- Once per process, before its first server, a sweep stops the server of every stem whose lock nobody holds and removes its files [Q3]. A lock is the one sign that holds wherever `/proc` misleads, and it keeps two sweepers off one stem. Outside `target/` it touches only the two fallback socket folders named for a dead stem, never `~/.theseus`.
- The data folder is always `target/tmp/pg/<pid>-<n>`, and the socket's folder is the first of `<stem>.s` beside it, `$XDG_RUNTIME_DIR/pgtest-<stem>` and the temp folder's `pgtest-<stem>` whose socket path fits 107 bytes [X2]. The scratch root follows herald's rule, so a non-test binary such as herald-dev finds the same folder.
- Every server setting, the socket folder included, goes into `postgresql.conf` in quotes, and pg_ctl gets only `-F -p 5432` [Q7]. postgresql_embedded hands `-k` and each `-c` to `sh` unquoted, and pgtest's own test starts a server under a folder holding a space, a comma and a single quote.
- A data folder holding `"`, `$`, a backtick or `\` panics before initdb, naming `CARGO_TARGET_DIR` [Q7]. pg_ctl puts the folder in double quotes on its `sh` line, where those characters are not themselves.
- `nothing_answers()` makes one 0700 folder per process, cached, under a stem lock like a server's [Q4]. Each app has one such test, and the next sweep removes the folder with no special case.
- PostgreSQL is 17.7.0, pinned by `PG_VERSION`, with no parameter [T3]. Every app runs the Pi's major, and a bump is one change to every app's `Cargo.lock`, which their CI cache keys hash.
- postgresql_embedded 0.22.0 without its `tokio` feature [T3, Q5]. 0.22 extracts the archive's hard links, and the `tokio` feature would put tokio's `full` into every app's test build. initdb and pg_ctl block the calling test's own runtime, and a blocking call leaves no half-started pg_ctl behind a dropped future.
- The download's TLS is `tls-rustls-aws-lc-rs`, and pgtest installs no process default provider [T4]. With ring, postgresql_archive sets ring as the process default only on a download, so the provider an app's own reqwest uses would depend on whether the archive was already cached.
- A cache miss takes `~/.theseus/pgtest-install.lock` before `setup()`, and a hit takes no lock [Q6]. postgresql_archive's own lock file excludes nothing, and the file lock also keeps two servers of one process from both downloading. The wait for the lock yields to the runtime, so two constructors joined in one task do not deadlock on a miss.
- initdb gets a fixed password text, and `Settings` is a full struct literal [E2]. No one logs in with the password, and `Settings::new()` makes two temp folders it never removes.
- `db.url()` names port 5432 [A1]. libpq and sqlx take an absent port from `PGPORT`, and with `PGPORT=5433` a portless URL failed 81 of cameo's 127 tests as `Unreachable`, where its old harness's URLs named their port.
- A test that cannot name its app's migrator, as herald's testkit cannot, passes `alone` the empty `&Migrator::with_migrations(Vec::new())`, and pgtest adds no fourth constructor [A2]. Its database holds an empty `_sqlx_migrations` table owned by the test's role, unlike `TestDb::empty()`'s.
- The harness's connections report the application name `pgtest` [Q9], so a test can tell them from the app's own. An app that reads `db.url()` through `pg::socket_url` reports the name it passes. One that reads it through `pg::database_url` reports `PGAPPNAME`, or no name when that is unset, since the socket form carries no `application_name`. Q9's reason said the app's connections carry its name. cameo's carry none, measured before and after it moved to pgtest.
- `edit_first_migration` edits the lowest applied version and panics unless one row changed [Q10]. It assumes no numbering, and a database with nothing applied is a broken test.
- The pieces of the apps' conformance tests are here, and the tests stay in each app [T6, T7]. herald's dump, load and cut-off helpers stay in herald, over `binary_dir()`, `socket_dir()` and `ident()`.
- Process cleanup reads `/proc`, so it works on Linux only [E5]. The Pi and CI run Linux.
