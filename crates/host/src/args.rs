//! The binary's arguments after the program name, read before anything reads the environment.
//!
//! | Arguments | [`Command`] | What the app does |
//! | --- | --- | --- |
//! | none | [`Command::Serve`] | serves, as reeve's unit runs it |
//! | exactly `--version` | [`Command::Version`] | prints its [`crate::Version`] to stdout and exits [`crate::Exit::Clean`], reading no environment and binding nothing, as reeve's deploy runs it (D91) |
//! | anything else | [`Command::Usage`] | prints [`Usage`] to stderr and exits [`crate::Exit::Usage`] |
//!
//! So `cameo --verison` exits 64 rather than serving.

use std::ffi::OsString;
use std::fmt;

/// What the arguments ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// No arguments: serve.
    Serve,
    /// Exactly `--version`.
    Version,
    /// Anything else.
    Usage,
}

impl Command {
    /// `args`, the arguments after the program name.
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Command {
        let args: Vec<OsString> = args.into_iter().collect();
        match args.as_slice() {
            [] => Command::Serve,
            [flag] if flag == "--version" => Command::Version,
            _ => Command::Usage,
        }
    }
}

/// `usage: <name> [--version]`, the line for [`Command::Usage`]. It answers a person, so it has
/// no journal priority, and the app writes it to stderr itself. Made by
/// [`crate::Version::usage`], so it names the binary the version line does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage(pub(crate) &'static str);

impl fmt::Display for Usage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "usage: {} [--version]", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Command {
        Command::parse(args.iter().map(OsString::from))
    }

    #[test]
    fn no_arguments_serve_exactly_version_prints_it_and_anything_else_is_usage() {
        assert_eq!(parse(&[]), Command::Serve);
        assert_eq!(parse(&["--version"]), Command::Version);
        for args in [
            &["--verison"][..],
            &["serve"],
            &[""],
            &["--version", "x"],
            &["x", "--version"],
            &["--version", "--version"],
            &["-V"],
        ] {
            assert_eq!(parse(args), Command::Usage, "{args:?}");
        }
    }

    #[test]
    fn an_argument_that_is_not_unicode_is_usage() {
        use std::os::unix::ffi::OsStringExt;
        let args = [OsString::from_vec(vec![0x2d, 0x2d, 0xff])];
        assert_eq!(Command::parse(args), Command::Usage);
    }

    #[test]
    fn the_usage_line_names_the_binary() {
        assert_eq!(Usage("herald").to_string(), "usage: herald [--version]");
    }
}
