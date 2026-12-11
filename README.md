# rusty-pi-garden

The crates our Rust apps on the Pi share. A pattern two apps repeat grows here as a crate of its own, so each app depends on it rather than keeping a copy.

## Crates

| Crate | What it does | Used by |
|---|---|---|
| [`access`](crates/access) | Checks Cloudflare Access's JWT again in the app behind it, and gates the app's pages on it. | cameo, notion-rss |
| [`pg`](crates/pg) | Opens the app's PostgreSQL pool, applies its migrations in one bounded transaction, and names each failure by the class its exit code follows. | none yet |
| [`pgtest`](crates/pgtest) | Gives each test a real PostgreSQL 17 database over a Unix socket with peer auth, for an app's dev-dependencies only. | none yet |

## Depend on a crate

Name the crate and pin the garden's commit:

```toml
access = { git = "https://github.com/hongyilyu/rusty-pi-garden", rev = "<commit>" }
```

Cargo finds a crate by its name anywhere in the garden. Every crate an app takes from the garden pins the same commit, since one `rev` is one state of the whole garden.

## Add a crate

Put it in `crates/<name>`, named for what it does. It takes the garden's edition, Rust version, license, repository and lints from the workspace:

```toml
[package]
name = "<name>"
version = "0.1.0"
edition.workspace = true
rust-version.workspace = true
license.workspace = true
repository.workspace = true
publish.workspace = true

[lints]
workspace = true
```

Then give it a row in the table above.
