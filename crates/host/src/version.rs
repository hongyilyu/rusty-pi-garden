use std::fmt;

/// `<name> <version>`, or `<name> <version> (<sha>)` when the build set a commit.
///
/// reeve reads a release's `--version` as `<service> <version>`, optionally followed by ` (`,
/// the build's git commit as 7 to 40 lowercase hex digits, and `)` (reeve D91,
/// `crates/core/src/systemd/parse.rs`, `names_version`). A `Version` prints exactly that.
///
/// Make it in the app, as a `const`, since `env!` in this crate would read this crate's own
/// version:
///
/// ```
/// const VERSION: host::Version =
///     host::Version::new("herald", env!("CARGO_PKG_VERSION"), option_env!("GIT_SHA"));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    name: &'static str,
    version: &'static str,
    sha: Option<&'static str>,
}

impl Version {
    /// The line for `name` at `version`, built from `sha` when it is set and not empty.
    ///
    /// # Panics
    ///
    /// When `sha` is set, not empty, and not 7 to 40 lowercase hex digits. In a `const` item,
    /// the panic is a build error. Called at run time, it panics when the binary reaches it,
    /// such as on `--version`, rather than failing the build.
    pub const fn new(
        name: &'static str,
        version: &'static str,
        sha: Option<&'static str>,
    ) -> Version {
        let sha = match sha {
            Some(sha) if sha.is_empty() => None,
            sha => sha,
        };
        if let Some(sha) = sha {
            assert!(
                is_commit(sha),
                "GIT_SHA must be 7 to 40 lowercase hex digits, or unset"
            );
        }
        Version { name, version, sha }
    }

    /// The binary's name, the line's first word.
    pub const fn name(self) -> &'static str {
        self.name
    }

    /// The release's version, without the name or the commit.
    pub const fn version(self) -> &'static str {
        self.version
    }

    /// The build's commit, when it set one that is not empty.
    pub const fn sha(self) -> Option<&'static str> {
        self.sha
    }

    /// The usage line for an argument the binary does not take, naming the same binary.
    pub const fn usage(self) -> Usage {
        Usage(self.name)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.name, self.version)?;
        match self.sha {
            Some(sha) => write!(f, " ({sha})"),
            None => Ok(()),
        }
    }
}

/// `usage: <name> [--version]`, the line for [`crate::Args::Usage`]. It answers a person, so it
/// has no journal priority, and the app writes it to stderr itself. Made by [`Version::usage`],
/// so it names the binary the version line does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage(&'static str);

impl fmt::Display for Usage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "usage: {} [--version]", self.0)
    }
}

/// Whether `sha` is 7 to 40 lowercase hex digits, as reeve's parser takes a commit.
const fn is_commit(sha: &str) -> bool {
    let bytes = sha.as_bytes();
    if bytes.len() < 7 || bytes.len() > 40 {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        if !matches!(bytes[i], b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
        i += 1;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// reeve's parser, verbatim from `reeve/crates/core/src/systemd/parse.rs` at 1f4b3d2: the
    /// one a deploy runs on the line.
    fn names_version(printed: &[u8], service: &str, version: &str) -> bool {
        let Ok(printed) = std::str::from_utf8(printed) else {
            return false;
        };
        let line = printed.strip_suffix('\n').unwrap_or(printed);
        let Some(rest) = line
            .strip_prefix(service)
            .and_then(|rest| rest.strip_prefix(' '))
            .and_then(|rest| rest.strip_prefix(version))
        else {
            return false;
        };
        if rest.is_empty() {
            return true;
        }
        rest.strip_prefix(" (")
            .and_then(|rest| rest.strip_suffix(')'))
            .is_some_and(|commit| {
                (7..=40).contains(&commit.len())
                    && commit
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
    }

    // Built at compile time, as an app builds its own.
    const PLAIN: Version = Version::new("herald", "0.1.0", None);
    const BLANK: Version = Version::new("herald", "0.1.0", Some(""));
    const SHORT: Version = Version::new("herald", "0.1.0", Some("0123abc"));
    const FULL: Version = Version::new(
        "herald",
        "0.1.0",
        Some("0123456789abcdef0123456789abcdef01234567"),
    );

    #[test]
    fn the_line_is_the_name_and_version_with_the_commit_when_set() {
        assert_eq!(PLAIN.to_string(), "herald 0.1.0");
        assert_eq!(BLANK.to_string(), "herald 0.1.0");
        assert_eq!(SHORT.to_string(), "herald 0.1.0 (0123abc)");
        assert_eq!(
            (SHORT.name(), SHORT.version(), SHORT.sha()),
            ("herald", "0.1.0", Some("0123abc"))
        );
        assert_eq!(BLANK.sha(), None);
        assert_eq!(SHORT.usage().to_string(), "usage: herald [--version]");
    }

    #[test]
    fn reeve_reads_every_line_a_version_prints() {
        for version in [PLAIN, BLANK, SHORT, FULL] {
            let printed = format!("{version}\n");
            assert!(
                names_version(printed.as_bytes(), "herald", "0.1.0"),
                "{printed:?}"
            );
        }
    }

    #[test]
    fn a_commit_reeve_would_refuse_is_refused() {
        let refused = [
            "012345",
            "0123ABC",
            "0123abg",
            "0123ab c",
            "0123456789abcdef0123456789abcdef012345678",
        ];
        for sha in refused {
            assert!(!is_commit(sha), "{sha:?}");
            let line = format!("herald 0.1.0 ({sha})");
            assert!(
                !names_version(line.as_bytes(), "herald", "0.1.0"),
                "{sha:?}"
            );
            let built = std::panic::catch_unwind(|| Version::new("herald", "0.1.0", Some(sha)));
            assert!(built.is_err(), "{sha:?}");
        }
    }
}
