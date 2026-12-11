//! The line writer every log line goes through, and the hook that keeps a panic's message out of
//! the journal.
//!
//! A line starts with a syslog priority, `<3>`, `<4>`, or `<6>`, which journald reads as the
//! line's level and drops from the message (`SyslogLevelPrefix=`, on by default). Each app picks
//! one [`Journal`] for all its lines, as a `const` in its logs module, and keeps every line's text
//! there:
//!
//! | [`Journal`] | Prefix | [`Priority::Error`] | [`Priority::Warning`], [`Priority::Info`] | For |
//! | --- | --- | --- | --- | --- |
//! | [`Journal::Service`] | always | stderr | stdout | a service that only ever runs under systemd |
//! | [`Journal::Command`] | only when `JOURNAL_STREAM` is set | stderr | stderr | a binary that also runs commands in a terminal, such as reeve, whose stdout is the command's output |
//!
//! The writer writes the message as it is given, so a newline in it starts a line of its own
//! that has no prefix. A line that cannot be written is dropped: no answer waits on the journal.
//!
//! `--version`'s line and [`crate::Usage`] answer a person, so they have no prefix and do not go
//! through the writer. The app writes them itself.
//!
//! With the `test-support` feature, a test that calls `capture::start` reads every line its
//! own thread writes, each with its `<N>` prefix in either mode. Cargo turns the feature on in
//! the app's binary that `cargo test` builds for its integration tests too, where nothing calls
//! `capture::start`, so every line still goes to stdout or stderr.

use std::fmt;
use std::io::Write;

/// A syslog priority, as journald reads it from a `<N>` prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// `<3>`: the service stopped, or something failed that an operator must see.
    Error = 3,
    /// `<4>`: a request or a step was refused or failed, and the service goes on.
    Warning = 4,
    /// `<6>`: news.
    Info = 6,
}

/// Where an app's lines go, and when they carry a prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Journal {
    /// Always a prefix. Errors to stderr, the rest to stdout.
    Service,
    /// A prefix only when `JOURNAL_STREAM` is set, as systemd sets it for a unit whose output
    /// goes to the journal. Every line to stderr.
    Command,
}

impl Journal {
    /// Writes `message` as one line at `priority`.
    pub fn line(self, priority: Priority, message: fmt::Arguments<'_>) {
        let level = priority as u8;
        #[cfg(any(test, feature = "test-support"))]
        if capture::write(level, message) {
            return;
        }
        let prefixed = match self {
            Journal::Service => true,
            Journal::Command => std::env::var_os("JOURNAL_STREAM").is_some(),
        };
        let stderr = match (self, priority) {
            (Journal::Command, _) | (Journal::Service, Priority::Error) => true,
            (Journal::Service, Priority::Warning | Priority::Info) => false,
        };
        let _ = match (stderr, prefixed) {
            (true, true) => writeln!(std::io::stderr(), "<{level}>{message}"),
            (true, false) => writeln!(std::io::stderr(), "{message}"),
            (false, true) => writeln!(std::io::stdout(), "<{level}>{message}"),
            (false, false) => writeln!(std::io::stdout(), "{message}"),
        };
    }
}

/// Replaces Rust's panic hook, which writes the panic's message and location to stderr, and so
/// to the journal, where request data or a secret in a message would stay. The new hook reads
/// neither and calls `line`, which takes nothing, so it cannot quote them either. `line` is the
/// app's own, such as a fixed `<3>` line through [`Journal::line`]. Call it first in `main`.
pub fn quiet_panics(line: fn()) {
    std::panic::set_hook(Box::new(move |_| line()));
}

/// What a test reads: every line one test thread writes through [`Journal::line`], prefix
/// included in either mode, in place of stdout and stderr. Thread-local, so tests running
/// beside it add nothing.
#[cfg(any(test, feature = "test-support"))]
pub mod capture {
    use std::cell::RefCell;
    use std::fmt;
    use std::io::Write;

    thread_local! {
        static LINES: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
    }

    /// From now on this thread's lines go to a buffer, not stdout or stderr.
    pub fn start() {
        LINES.with(|lines| *lines.borrow_mut() = Some(Vec::new()));
    }

    /// The lines since [`start`], and stdout and stderr again from now on.
    pub fn finish() -> String {
        let lines = LINES
            .with(|lines| lines.borrow_mut().take())
            .unwrap_or_default();
        String::from_utf8(lines).expect("every line is UTF-8")
    }

    /// Writes the line to this thread's buffer and returns `true`, or returns `false` when the
    /// thread has none.
    pub(super) fn write(level: u8, message: fmt::Arguments<'_>) -> bool {
        LINES.with(|lines| match lines.borrow_mut().as_mut() {
            Some(buffer) => {
                let _ = writeln!(buffer, "<{level}>{message}");
                true
            }
            None => false,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::panic;

    use super::*;

    #[test]
    fn a_captured_line_is_the_priority_and_the_message() {
        capture::start();
        Journal::Service.line(
            Priority::Info,
            format_args!("listening on {}", "/run/x/http.sock"),
        );
        Journal::Service.line(Priority::Warning, format_args!("setup refused"));
        Journal::Command.line(Priority::Error, format_args!("stopped: {}", 7));
        assert_eq!(
            capture::finish(),
            "<6>listening on /run/x/http.sock\n<4>setup refused\n<3>stopped: 7\n"
        );
        assert_eq!(capture::finish(), "");
    }

    fn panicked() {
        Journal::Service.line(
            Priority::Error,
            format_args!("a thread panicked; its message and location are not logged"),
        );
    }

    #[test]
    fn the_quiet_hook_writes_the_apps_line_and_neither_the_message_nor_the_location() {
        capture::start();
        let previous = panic::take_hook();
        quiet_panics(panicked);
        let caught = panic::catch_unwind(|| panic!("someone@example.com squatted 140 kg"));
        panic::set_hook(previous);
        assert!(caught.is_err());
        assert_eq!(
            capture::finish(),
            "<3>a thread panicked; its message and location are not logged\n"
        );
    }
}
