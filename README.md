# rusty-pi-garden

The crates our Rust apps on the Pi share. A pattern two apps repeat grows here as a crate of its own, so each app depends on it rather than keeping a copy.

## Crates

| Crate | What it does | Used by |
|---|---|---|
| [`access`](crates/access) | Checks Cloudflare Access's JWT again in the app behind it, and gates the app's pages on it. | No app yet. cameo, notion-rss, herald and spotter pin access-gate, its earlier home. |
| [`access-fake`](crates/access-fake) | A fake Cloudflare Access team on 127.0.0.1 for tests and dev runs: a keys endpoint and a signer. | The `access` and `admin` crates' tests |
| [`admin`](crates/admin) | The axum and Leptos glue around the gate: the front that runs it before routing, the Leptos site behind it, and the first-run setup page's router. | No app yet. cameo, herald and spotter each keep a copy. |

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
