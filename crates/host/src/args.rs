use std::ffi::OsString;
use std::fmt;

/// What the arguments ask for, read before anything reads the environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// No arguments: serve, as reeve's unit runs it.
    Serve,
    /// Exactly `--version`: print the [`crate::Version`] line to stdout and exit
    /// [`crate::Exit::Clean`], reading no environment and binding nothing, as reeve's deploy runs
    /// it (D91).
    Version,
    /// Anything else: print [`Usage`] to stderr and exit [`crate::Exit::Usage`].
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
