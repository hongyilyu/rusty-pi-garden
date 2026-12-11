use std::ffi::OsString;

/// What the arguments ask for, read before anything reads the environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Args {
    /// No arguments: serve, as reeve's unit runs it.
    Serve,
    /// Exactly `--version`: print the [`crate::Version`] line to stdout and exit
    /// [`crate::Exit::Clean`], reading no environment and binding nothing, as reeve's deploy runs
    /// it (D91).
    Version,
    /// Anything else: print [`crate::Usage`] to stderr and exit [`crate::Exit::Usage`].
    Usage,
}

impl Args {
    /// `args`, the arguments after the program name.
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Args {
        let args: Vec<OsString> = args.into_iter().collect();
        match args.as_slice() {
            [] => Args::Serve,
            [flag] if flag == "--version" => Args::Version,
            _ => Args::Usage,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Args {
        Args::parse(args.iter().map(OsString::from))
    }

    #[test]
    fn no_arguments_serve_exactly_version_prints_it_and_anything_else_is_usage() {
        assert_eq!(parse(&[]), Args::Serve);
        assert_eq!(parse(&["--version"]), Args::Version);
        for args in [
            &["--verison"][..],
            &["serve"],
            &[""],
            &["--version", "x"],
            &["x", "--version"],
            &["--version", "--version"],
            &["-V"],
        ] {
            assert_eq!(parse(args), Args::Usage, "{args:?}");
        }
    }

    #[test]
    fn an_argument_that_is_not_unicode_is_usage() {
        use std::os::unix::ffi::OsStringExt;
        let args = [OsString::from_vec(vec![0x2d, 0x2d, 0xff])];
        assert_eq!(Args::parse(args), Args::Usage);
    }
}
