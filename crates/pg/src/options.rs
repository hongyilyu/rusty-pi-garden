//! Where an app connects: the host's socket by convention, or a debug build's `DATABASE_URL`.
//!
//! Every `PgConnectOptions` this module returns has `ssl_mode(Disable)`. The ones it builds
//! itself, all but [`database_url`]'s, also start from `new_without_pgpass()` and set the socket,
//! [`PORT`], the role, the database and the application name, so no `PGHOST`, `PGPORT`, `PGUSER`,
//! `PGDATABASE`, `PGAPPNAME`, `PGSSLMODE` or `~/.pgpass` changes them.

use std::fmt;
use std::path::Path;
use std::str::FromStr;

use sqlx::postgres::{PgConnectOptions, PgSslMode};

/// The port. On a Unix socket it names only the socket file, `.s.PGSQL.5432`. These connections
/// use no TCP. pgtest names its servers' sockets by it.
pub const PORT: u16 = 5432;

/// The host's socket folder, where Debian's PostgreSQL listens on the Pi.
const HOST_SOCKETS: &str = "/run/postgresql";

/// The host's database by convention (reeve D67): the socket in `/run/postgresql`, the role,
/// the database and the application name all `name`, peer login with no password, and no TLS.
pub fn peer_options(name: &str) -> PgConnectOptions {
    socket_options(Path::new(HOST_SOCKETS), name, name, name)
}

/// `role` on `database` over the socket in the folder `socket`, reporting `application_name`.
/// Every other constructor here builds through it.
///
/// sqlx still reads `PGPASSWORD` and `PGOPTIONS` from the environment. sqlx 0.9 has no call that
/// clears them.
pub fn socket_options(
    socket: &Path,
    role: &str,
    database: &str,
    application_name: &str,
) -> PgConnectOptions {
    PgConnectOptions::new_without_pgpass()
        .socket(socket)
        .port(PORT)
        .username(role)
        .database(database)
        .application_name(application_name)
        .ssl_mode(PgSslMode::Disable)
}

/// A debug build's `DATABASE_URL` in the socket form, read by hand:
///
/// ```text
/// postgres://<role>@<folder>[:5432]/<database>        (or postgresql://)
/// ```
///
/// - `<folder>` is the socket's folder with every byte outside `[A-Za-z0-9._~-]`
///   percent-encoded, `/` as `%2F` included. A raw byte outside that set is refused. The folder
///   must decode to an absolute UTF-8 path with no NUL.
/// - The port is [`PORT`], written as exactly `:5432`, or absent. [`socket_url_of`] always
///   writes it, so libpq and sqlx, which take an absent port from `PGPORT`, read the port this
///   parser reads.
/// - `<role>` and `<database>` are non-empty and only `[A-Za-z0-9_-]`.
/// - No password, other port, query or fragment.
///
/// The options are [`socket_options`]'s, with `application_name`, so herald still reports
/// `herald` under a test's role. sqlx's own parse reads the same URL as the same socket, role and
/// database, so one harness URL feeds both this and [`database_url`].
///
/// # Errors
///
/// [`UrlError::NotSocketForm`] for anything else. The error quotes nothing of `raw`.
pub fn socket_url(raw: &str, application_name: &str) -> Result<PgConnectOptions, UrlError> {
    let (role, folder, database) = socket_form(raw).ok_or(UrlError::NotSocketForm)?;
    Ok(socket_options(
        Path::new(&folder),
        role,
        database,
        application_name,
    ))
}

/// The role, the decoded folder and the database of a socket-form URL.
fn socket_form(raw: &str) -> Option<(&str, String, &str)> {
    let rest = raw
        .strip_prefix("postgres://")
        .or_else(|| raw.strip_prefix("postgresql://"))?;
    let (role, rest) = rest.split_once('@')?;
    let (folder, database) = rest.split_once('/')?;
    // One rule refuses a password (':'), a query ('?'), a fragment ('#') and a second '/'.
    if !is_name(role) || !is_name(database) {
        return None;
    }
    // The reader matches the port's text. libpq reads `:05432` as 5432 and a bare `:` as `PGPORT`,
    // so both are refused here. `decode` refuses any ':' left over, since an encoded folder writes
    // it as %3A.
    let port = format!(":{PORT}");
    let folder = decode(folder.strip_suffix(port.as_str()).unwrap_or(folder))?;
    (folder.starts_with('/') && !folder.contains('\0')).then_some((role, folder, database))
}

/// Whether `part` may be a socket-form role or database: non-empty, `[A-Za-z0-9_-]` only.
fn is_name(part: &str) -> bool {
    !part.is_empty()
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Whether `byte` stands for itself in the socket form's folder.
fn is_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'~' | b'-')
}

/// `encoded` with each `%XX` decoded, when every other byte is unreserved and the result is
/// UTF-8.
fn decode(encoded: &str) -> Option<String> {
    let mut bytes = encoded.bytes();
    let mut decoded = Vec::with_capacity(encoded.len());
    while let Some(byte) = bytes.next() {
        match byte {
            b'%' => {
                let high = char::from(bytes.next()?).to_digit(16)?;
                let low = char::from(bytes.next()?).to_digit(16)?;
                decoded.push(u8::try_from(high * 16 + low).ok()?);
            }
            _ if is_unreserved(byte) => decoded.push(byte),
            _ => return None,
        }
    }
    String::from_utf8(decoded).ok()
}

/// The socket-form URL [`socket_url`] reads, for `role` on `database` over the socket in
/// `folder`: the writer beside its reader, so the two encodings cannot drift. pgtest makes all
/// its URLs here.
///
/// # Panics
///
/// When `role` or `database` is empty or holds a byte outside `[A-Za-z0-9_-]`, or `folder` is not
/// an absolute UTF-8 path. A URL [`socket_url`] would refuse is a bug in the caller.
pub fn socket_url_of(folder: &Path, role: &str, database: &str) -> String {
    assert!(
        is_name(role) && is_name(database),
        "a socket-form role and database are [A-Za-z0-9_-] only: {role:?}, {database:?}"
    );
    let folder = folder
        .to_str()
        .filter(|folder| folder.starts_with('/') && !folder.contains('\0'))
        .unwrap_or_else(|| panic!("a socket-form folder is an absolute UTF-8 path: {folder:?}"));
    let mut url = format!("postgres://{role}@");
    for byte in folder.bytes() {
        if is_unreserved(byte) {
            url.push(char::from(byte));
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url.push_str(&format!(":{PORT}/{database}"));
    url
}

/// Any URL sqlx parses, as its connect options with `ssl_mode(Disable)` whatever the URL says,
/// for an app whose debug build takes one (cameo, spotter, notion-rss).
///
/// A URL that names no port takes `PGPORT`, then 5432, as libpq does. One that names no
/// application name takes `PGAPPNAME`, and a password the URL lacks comes from `PGPASSWORD`, then
/// `~/.pgpass`. sqlx's error is dropped unread, since it can quote the URL.
///
/// # Errors
///
/// [`UrlError::NotAUrl`] when sqlx refuses `raw`.
pub fn database_url(raw: &str) -> Result<DatabaseUrl, UrlError> {
    PgConnectOptions::from_str(raw)
        .map(|options| DatabaseUrl(options.ssl_mode(PgSslMode::Disable)))
        .map_err(|_| UrlError::NotAUrl)
}

/// [`database_url`]'s options. They can hold a password, so this has no `Display`, its `Debug`
/// prints `DatabaseUrl(..)`, and the options come out once, by value. A clone redacts the same,
/// so an app's config can keep one and hand out another.
#[derive(Clone)]
pub struct DatabaseUrl(PgConnectOptions);

impl DatabaseUrl {
    /// The options, with `ssl_mode(Disable)`.
    pub fn into_options(self) -> PgConnectOptions {
        self.0
    }
}

impl fmt::Debug for DatabaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DatabaseUrl(..)")
    }
}

/// Why a `DATABASE_URL` was refused. Its texts are fixed and quote nothing of the URL, so an app
/// can show one as `DATABASE_URL: {reason}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UrlError {
    /// [`socket_url`] refused it.
    NotSocketForm,
    /// [`database_url`] refused it: sqlx could not parse it.
    NotAUrl,
}

impl UrlError {
    /// The text `Display` writes, for an app whose config errors hold a `&'static str`, such as
    /// herald's `ConfigError::Invalid { reason }`.
    pub const fn reason(self) -> &'static str {
        match self {
            UrlError::NotSocketForm => {
                "must be postgres://<role>@<socket folder, percent-encoded>[:5432]/<database>, a \
                 peer login over a Unix socket, with no password, query or other port"
            }
            UrlError::NotAUrl => {
                "must be a URL sqlx can parse, such as postgres://<role>@<socket folder, \
                 percent-encoded>:5432/<database>"
            }
        }
    }
}

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for UrlError {}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn socket(options: &PgConnectOptions) -> Option<&Path> {
        options.get_socket().map(PathBuf::as_path)
    }

    #[test]
    fn peer_options_are_the_hosts_socket_as_the_app() {
        let options = peer_options("spotter");
        assert_eq!(socket(&options), Some(Path::new("/run/postgresql")));
        assert_eq!(options.get_port(), 5432);
        assert_eq!(options.get_username(), "spotter");
        assert_eq!(options.get_database(), Some("spotter"));
        assert_eq!(options.get_application_name(), Some("spotter"));
    }

    #[test]
    fn every_constructor_and_parser_turns_tls_off() {
        let url = "postgres://pgtest-1@%2Ft/pgtest-1";
        let built = [
            peer_options("herald"),
            socket_options(Path::new("/t"), "r", "d", "a"),
            socket_url(url, "a").unwrap(),
            database_url(url).unwrap().into_options(),
            database_url("postgres://u:p@localhost:5433/d?sslmode=require")
                .unwrap()
                .into_options(),
            database_url("postgres:///d?host=/t&sslmode=verify-full")
                .unwrap()
                .clone()
                .into_options(),
        ];
        for options in built {
            assert!(
                matches!(options.get_ssl_mode(), PgSslMode::Disable),
                "{:?}",
                options.get_ssl_mode()
            );
        }
    }

    #[test]
    fn the_socket_form_reads_its_parts() {
        for scheme in ["postgres", "postgresql"] {
            let url = format!("{scheme}://pgtest-3@%2Ft%2Fa%2Bb%26c/pgtest_3");
            let options = socket_url(&url, "herald").unwrap();
            assert_eq!(socket(&options), Some(Path::new("/t/a+b&c")));
            assert_eq!(options.get_port(), PORT);
            assert_eq!(options.get_username(), "pgtest-3");
            assert_eq!(options.get_database(), Some("pgtest_3"));
            assert_eq!(options.get_application_name(), Some("herald"));
        }
        let lowercase = socket_url("postgres://r@%2ft%2fx/d", "a").unwrap();
        assert_eq!(socket(&lowercase), Some(Path::new("/t/x")));
        let with_port = socket_url("postgres://r@%2Ft:5432/d", "a").unwrap();
        assert_eq!(socket(&with_port), Some(Path::new("/t")));
        assert_eq!(with_port.get_port(), PORT);
        assert_eq!(with_port.get_database(), Some("d"));
    }

    #[test]
    fn the_writer_names_the_port() {
        assert_eq!(
            socket_url_of(Path::new("/t"), "r", "d"),
            "postgres://r@%2Ft:5432/d"
        );
    }

    #[test]
    fn a_folder_with_a_space_a_plus_an_ampersand_a_percent_and_a_quote_survives_the_url() {
        let folder = Path::new("/t/a b+c&d%e'f\"g,h/é");
        let url = socket_url_of(folder, "pgtest-7", "pgtest-7");
        assert!(url.is_ascii(), "{url}");
        let options = socket_url(&url, "pgtest").unwrap();
        assert_eq!(socket(&options), Some(folder));
        assert_eq!(options.get_username(), "pgtest-7");
        assert_eq!(options.get_database(), Some("pgtest-7"));
        // sqlx's own parse reads the same URL as the same socket.
        let parsed = database_url(&url).unwrap().into_options();
        assert_eq!(socket(&parsed), Some(folder));
        assert_eq!(parsed.get_username(), "pgtest-7");
        assert_eq!(parsed.get_database(), Some("pgtest-7"));
    }

    #[test]
    fn the_socket_form_refuses_everything_else() {
        for raw in [
            "",
            "postgres://",
            "mysql://r@%2Ft/d",
            "postgres://r:password@%2Ft/d",
            "postgres://r@%2Ft:5433/d",
            "postgres://r@%2Ft:05432/d",
            "postgres://r@%2Ft:/d",
            "postgres://r@%2Ft:5432:5432/d",
            "postgres://r@:5432/d",
            "postgres://r@%2Ft/d?sslmode=disable",
            "postgres://r@%2Ft/d#fragment",
            "postgres://r@/d?host=%2Ft",
            "postgres://r@/t/d",
            "postgres://r@%2Ft/d/e",
            "postgres://r@t/d",
            "postgres://r@%2Ft%20x/",
            "postgres://@%2Ft/d",
            "postgres://r.x@%2Ft/d",
            "postgres://r@%2Ft/d.x",
            "postgres://r@%2Ft x/d",
            "postgres://r@%2Ft+x/d",
            "postgres://r@%2F%FF/d",
            "postgres://r@%2Ft%00/d",
            "postgres://r@%2Ft%2/d",
            "postgres://r@%2Ft%zz/d",
            "postgres://r@%2Ft/%64",
            "postgres://r%40x@%2Ft/d",
            "postgres://r@%2Ft@x/d",
            "postgres://r@%2Fé/d",
            "postgres://r@%2Ft/d ",
        ] {
            assert_eq!(
                socket_url(raw, "a").err(),
                Some(UrlError::NotSocketForm),
                "{raw}"
            );
        }
    }

    #[test]
    #[should_panic(expected = "[A-Za-z0-9_-] only")]
    fn the_writer_refuses_a_role_the_reader_would() {
        socket_url_of(Path::new("/t"), "a.b", "d");
    }

    #[test]
    #[should_panic(expected = "an absolute UTF-8 path")]
    fn the_writer_refuses_a_relative_folder() {
        socket_url_of(Path::new("t"), "r", "d");
    }

    #[test]
    fn a_database_url_and_its_clone_hide_the_password() {
        let url = database_url("postgres://u:s3cret@localhost/d").unwrap();
        let clone = url.clone();
        assert_eq!(format!("{url:?}"), "DatabaseUrl(..)");
        assert_eq!(format!("{clone:?}"), "DatabaseUrl(..)");
        assert_eq!(
            format!("{:?}", database_url("postgres://u:s3cret@localhost/d")),
            "Ok(DatabaseUrl(..))"
        );
        let (url, clone) = (url.into_options(), clone.into_options());
        assert_eq!(url.get_username(), "u");
        assert_eq!(clone.get_username(), "u");
        assert_eq!(clone.get_database(), Some("d"));
        assert_eq!(clone.get_host(), "localhost");
    }

    #[test]
    fn a_url_sqlx_refuses_is_not_a_url_and_quotes_nothing() {
        let refused = database_url("not a url, s3cret").unwrap_err();
        assert_eq!(refused, UrlError::NotAUrl);
        assert!(!refused.to_string().contains("s3cret"));
    }

    #[test]
    fn each_url_error_displays_its_reason() {
        for error in [UrlError::NotSocketForm, UrlError::NotAUrl] {
            assert_eq!(error.to_string(), error.reason());
            assert!(error.reason().starts_with("must be "), "{error}");
        }
    }
}
