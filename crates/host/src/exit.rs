//! How a service stops: the exit table reeve's unit reads (reeve D68, `units.rs`).
//!
//! | Code | [`Exit`] | When |
//! | --- | --- | --- |
//! | 0 | [`Exit::Clean`] | a stop on SIGTERM or SIGINT, or `--version` |
//! | 64 | [`Exit::Usage`] | an argument the binary does not take |
//! | 65 | [`Exit::DataErr`] | the database holds a migration this release lacks, or another text of one it has |
//! | 78 | [`Exit::Config`] | the host's setup is wrong: the environment, the passed socket, the settings row, or a login, database or privilege the database refuses |
//! | 1 | [`Exit::Failure`] | anything else, the database unreachable at boot among them, so systemd tries again |
//!
//! reeve's unit sets `RestartPreventExitStatus=65 78`: a restart cannot fix either, so systemd
//! leaves the service stopped until its socket's next connection starts it again.
//!
//! An app places each of its errors here by type, its database errors included, so no code
//! picks a number.
//!
//! A panic that unwinds out of `main` exits 101, Rust's own code, outside this table. systemd
//! retries it as it does 1.

use std::process::ExitCode;

/// A code of the exit table, by the class of what stopped the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// 0: SIGTERM or SIGINT, or `--version`.
    Clean,
    /// 64, sysexits' `EX_USAGE`: an argument the binary does not take.
    Usage,
    /// 65, sysexits' `EX_DATAERR`: the database's migrations are not this release's.
    DataErr,
    /// 78, sysexits' `EX_CONFIG`: the host's setup is wrong.
    Config,
    /// 1: any other failure, one a restart may pass.
    Failure,
}

impl Exit {
    /// The process's exit status.
    pub const fn code(self) -> u8 {
        match self {
            Exit::Clean => 0,
            Exit::Usage => 64,
            Exit::DataErr => 65,
            Exit::Config => 78,
            Exit::Failure => 1,
        }
    }
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> ExitCode {
        ExitCode::from(exit.code())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_class_exits_with_the_code_reeves_unit_reads() {
        let table = [
            (Exit::Clean, 0),
            (Exit::Usage, 64),
            (Exit::DataErr, 65),
            (Exit::Config, 78),
            (Exit::Failure, 1),
        ];
        for (exit, code) in table {
            assert_eq!(exit.code(), code, "{exit:?}");
            assert_eq!(ExitCode::from(exit), ExitCode::from(code), "{exit:?}");
        }
    }
}
