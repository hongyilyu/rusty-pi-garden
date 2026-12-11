# pg

An app's PostgreSQL, opened the way every app on the Pi opens it. `pg::open` connects a bounded pool and applies the app's migrations in one transaction, so a start applies all of them or none. Every failure leaves the crate as a class with a fixed text, and each app turns the class into its exit code.

The crate writes no log line. No error it returns quotes sqlx's text, the server's message, a URL or a value.

## Open the database

The app keeps its own migrations, since `sqlx::migrate!()` reads the calling crate's `migrations/` folder. It writes all four bounds itself.

```rust
static MIGRATOR: Migrator = sqlx::migrate!();

const BOUNDS: pg::Bounds = pg::Bounds {
    pool_size: 4,
    acquire: Duration::from_secs(1),
    statement: Some(Duration::from_secs(1)),
    idle_in_transaction: Some(Duration::from_secs(2)),
};

// A release connects to the host's database. A debug build may read DATABASE_URL instead.
let options = match debug_url {
    Some(raw) => pg::database_url(raw)?.into_options(), // or pg::socket_url(raw, "herald")?
    None => pg::peer_options("spotter"),
};
let pool = pg::open(options, BOUNDS, &MIGRATOR).await?;

// Every later query returns pg::StoreError through `?`.
async fn settings(pool: &PgPool) -> Result<Option<Row>, pg::StoreError> {
    Ok(sqlx::query_as("SELECT ...").fetch_optional(pool).await?)
}

// One match, with no `_` arm, gives the exit code.
match error.class() {
    pg::Class::Data => 65,
    pg::Class::Config => 78,
    pg::Class::Retry => 1,
}
```

`pg::peer_options(name)` is the host's convention. It connects over the socket in `/run/postgresql` as the role and database `name`, reports `name` as its application name, logs in by peer auth and turns TLS off. A debug build's `DATABASE_URL` goes through one of two parsers. `pg::socket_url` reads only the socket form, `postgres://<role>@<socket folder, percent-encoded>[:5432]/<database>`, and `pg::socket_url_of` writes it, always with `:5432`. `pg::database_url` reads any URL sqlx parses and hides it behind `DatabaseUrl`, whose `Debug` prints `DatabaseUrl(..)`. Both parsers turn TLS off. `pg::UrlError::reason` gives the refusal's text as a `&'static str` for a config error.

A unit test pins each shipped migration's text:

```rust
#[test]
fn a_shipped_migration_keeps_its_text() {
    pg::assert_shipped(&MIGRATOR, &SHIPPED);
}
```

## Depend on it

`pg` reaches release builds, so an app with a server-side feature takes it under that feature:

```toml
[dependencies]
pg = { git = "https://github.com/hongyilyu/rusty-pi-garden", rev = "<commit>", optional = true }

[features]
ssr = ["dep:pg"]
```

An app without such a feature drops `optional` and the feature line. Its tests take [`pgtest`](../pgtest) from the same `rev`.

## Decisions

The owner's judge ruled on each of these. A ruling's id is in brackets.

- `Bounds` has no `Default`, and each app writes all four fields [R1]. A default would let a garden bump change a running app's timeouts with no diff in the app.
- `MIGRATION_LOCK_TIMEOUT` is a constant 60 seconds, and the migrations' transaction always runs `SET LOCAL statement_timeout = 0; SET LOCAL lock_timeout = 60000` [R1]. The bound follows the host, where reeve writes `TimeoutStartSec=90s` into every unit, and every app that set one used 60 seconds.
- `idle_in_transaction` stays an `Option` [R1]. herald and spotter set it, and taking it from them is the owner's call, not this crate's.
- A `Some` bound reaches the server in whole milliseconds, rounded up, from 1 to 2147483647, and `pool_size` is a plain `u32` [Q11]. So `Some` never becomes PostgreSQL's `0`, which means no bound.
- `open` checks two values, so no `Bounds` makes it panic [Q11, C2]. sqlx 0.9.0 panics on a pool of 0, in `ArrayQueue::new(0)`, and on an `acquire` past `Instant`'s range, in `Instant::now() + acquire_timeout`. A `pool_size` of 0 fails at once as `Unreachable` with no pool built, and `open` cuts an `acquire` longer than about 100 years to 100 years. Q11's "no check in `open`" gave way to its "never panics", since on sqlx 0.9.0 the two cannot both hold. A `NonZeroU32` would cost every app an import and an `unwrap`.
- `OpenError` has `UnknownMigration(version)`, `EditedMigration(version)`, `Migrations` and `Store`, and every migration refusal is `Class::Data` [R2]. A half-applied migration (`Dirty`) survives every restart, and exit 1 would make reeve's unit restart it every 5 seconds forever.
- The two migration variants carry the version [R2]. An app can merge them with one `|`, but it cannot split what the crate merged.
- `Class` is exhaustive [R2]. A class added later fails each app's exit `match` at compile time instead of exiting 1.
- Each class has one fixed text that names no app, and the login's text keeps "its password" [R3]. Class 28 covers a password refusal (28P01) as well as a peer one, and the any-URL parser can carry a password.
- 25P03, a session the server ended for idling in a transaction, is always `Unreachable` [R3]. It is FATAL, and the session is gone whether or not the app set `idle_in_transaction`.
- The texts are the errors' `Display` [R3]. cameo's PR #47 made it log a library's own `Display`, and the journal already tags each line with its unit.
- The crate reads no environment variable and encodes no release policy [R4]. Whether a release ignores or refuses `DATABASE_URL` stays in each app, beside its other debug-only variables.
- The socket form puts the percent-encoded socket folder in the host [R5]. sqlx refuses herald's old `?host=` form and reads this one, so one test URL feeds both parsers, and libpq reads it too.
- The socket form's writer names port 5432, and its reader takes exactly `:5432` or no port [A1]. libpq and sqlx take an absent port from `PGPORT`, so a portless URL followed it. The reader matches the port's text, so it refuses `:05432` and a bare `:`, which libpq reads as 5432 and as `PGPORT`.
- `DatabaseUrl` wraps the options with a redacting `Debug` and no `Display` [R5]. `PgConnectOptions` derives `Debug` with its password field.
- `DatabaseUrl` is `Clone` [design]. spotter's `Config::database(&self)` hands out options while it keeps its config.
- Both parsers compile in every profile [R5]. herald picks its rule by a runtime `Build` value so its tests cover the release rule in a debug build.
- `pg::socket_url` takes the caller's application name [R8]. herald still reports `herald` when a test connects it as another role.
- `peer_options`, `socket_options` and `socket_url` start from `new_without_pgpass()` and set the port [R8]. No `PGPORT`, `PGSSLMODE` or `~/.pgpass` changes the connection. sqlx 0.9 still reads `PGPASSWORD` and `PGOPTIONS`, and has no call that clears them.
- `database_url` keeps sqlx's URL parse [design, A1]. A URL that names no port takes `PGPORT`, then 5432, as libpq does, one with no application name takes `PGAPPNAME`, and a missing password comes from `PGPASSWORD`, then `~/.pgpass`. The docs promise no more.
- `open` sets `ssl_mode(Disable)` on whatever options it gets [E3, T4]. A test build compiles sqlx with TLS through pgtest, and the pin holds whichever constructor made the options.
- On a failure, `open` rolls the transaction back and closes the pool before it returns [E4]. sqlx's advisory lock is a session lock, so only the closed session releases it.
- `open` takes `&Migrator`, not `&'static`, and returns the pool [X1]. reeve's testsvc builds its migrator at run time, and each app wraps the pool in its own store.
- sqlx has no TLS feature and no `macros` [X5]. A TLS feature here would reach every app's release build, and `migrate!()` must resolve against the app's folder.
- `assert_shipped` is here, not in pgtest [X6, E1]. It is a unit test's assertion over the app's own migrator, with no server.
- No `bounded`, no `Lent` and no health ping [R6, R7]. The copies' signatures differ, so a shared one would have one caller, and the ping belongs to whichever crate takes the HTTP code.
- The real-server tests are under `tests/` and reach PostgreSQL through pgtest [design]. pgtest depends on pg, so a unit test in `src/` would link a second copy of pg.
