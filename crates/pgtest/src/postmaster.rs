//! A server's postmaster and its children, found and signalled only once they are verified.
//!
//! pgtest signals through the `kill` program, since the garden forbids unsafe code. The postmaster
//! is the pid on the first line of `<data>/postmaster.pid`, and only when that process has `<data>`
//! as its working folder, as a postmaster has. Its children are the processes whose parent it is,
//! read from `/proc` as they are signalled. Where `/proc` cannot be read, nothing is verified and
//! nothing is signalled.
//!
//! A server is signalled pid by pid, never as a process group. pg_ctl starts the postmaster after
//! `setsid()`, so the postmaster leads a group, but PostgreSQL 17's `InitPostmasterChild()` calls
//! `setsid()` in every child, so each backend leads a group of its own. SIGSTOP to the
//! postmaster's group would freeze the postmaster and leave every open connection answering, and
//! SIGSTOP to each child's group would miss a child that has not reached its `setsid()` yet.
//!
//! A postmaster killed with SIGKILL while its server is frozen leaves its frozen children behind,
//! and nothing here resumes them.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long a postmaster has to go after SIGQUIT, PostgreSQL's immediate shutdown.
const QUIT_WITHIN: Duration = Duration::from_secs(10);

/// How long a postmaster has to stop after SIGSTOP. `kill` returns once the signal is queued.
const STOP_WITHIN: Duration = Duration::from_secs(5);

/// The postmaster of the data folder `data`: the pid on the first line of `postmaster.pid`, when
/// that process works in `data`. `None` when the file is missing, or names a process that is gone
/// or is not this folder's postmaster.
pub(crate) fn postmaster(data: &Path) -> Option<u32> {
    let pid_file = std::fs::read_to_string(data.join("postmaster.pid")).ok()?;
    let pid: u32 = pid_file.lines().next()?.trim().parse().ok()?;
    (pid > 1 && works_in(pid, data)).then_some(pid)
}

/// Whether this process can read `/proc`, where a postmaster is verified. Where it can, a
/// `postmaster.pid` that [`postmaster`] does not verify is a dead postmaster's.
pub(crate) fn proc_readable() -> bool {
    std::fs::read_link("/proc/self/cwd").is_ok()
}

/// Whether process `pid` runs with `data` as its working folder. A process that has exited, a
/// zombie among them, has no working folder.
fn works_in(pid: u32, data: &Path) -> bool {
    let Ok(cwd) = std::fs::read_link(format!("/proc/{pid}/cwd")) else {
        return false;
    };
    std::fs::canonicalize(data).is_ok_and(|data| data == cwd)
}

/// Freezes the server of the postmaster `pm`. Sends SIGSTOP to the postmaster and waits up to 5
/// seconds until `/proc` shows it stopped, since only a stopped postmaster starts no more
/// children, then sends SIGSTOP to each of its children. Whether the postmaster's `kill`
/// succeeded and it stopped. A child's `kill` fails only for a child that exited meanwhile.
pub(crate) fn freeze(pm: u32) -> bool {
    if !(kill("-STOP", &[pm]) && within(STOP_WITHIN, || stopped(pm))) {
        return false;
    }
    kill("-STOP", &children(pm));
    true
}

/// Lets the server of the postmaster `pm` run again: SIGCONT to each child, while a frozen
/// postmaster can reap none of them and free its pid, then to the postmaster. A server that was
/// not frozen is unchanged. Whether the postmaster's `kill` succeeded.
pub(crate) fn thaw(pm: u32) -> bool {
    kill("-CONT", &children(pm));
    kill("-CONT", &[pm])
}

/// Ends the postmaster `pm` of `data`, unless it has gone: [`thaw`], so a frozen server can act,
/// then SIGQUIT to the postmaster, and a wait of up to 10 seconds. Whether it has gone.
pub(crate) fn end(pm: u32, data: &Path) -> bool {
    if !works_in(pm, data) {
        return true;
    }
    thaw(pm);
    kill("-QUIT", &[pm]);
    within(QUIT_WITHIN, || !works_in(pm, data))
}

/// Whether `done` holds within `limit`, asked every 20 milliseconds.
fn within(limit: Duration, done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// The processes whose parent is `pm`, from the fourth field of each `/proc/<pid>/stat`.
fn children(pm: u32) -> Vec<u32> {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    processes
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&pid| parent_of(pid) == Some(pm))
        .collect()
}

/// The parent of `pid`: the second of [`stat`]'s fields.
fn parent_of(pid: u32) -> Option<u32> {
    stat(pid)?.split_whitespace().nth(1)?.parse().ok()
}

/// Whether `pid` is stopped, as SIGSTOP leaves it: state `T`, the first of [`stat`]'s fields.
fn stopped(pid: u32) -> bool {
    stat(pid).is_some_and(|fields| fields.split_whitespace().next() == Some("T"))
}

/// The fields of `/proc/<pid>/stat` after the command name, which may hold spaces and parentheses.
fn stat(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    Some(stat[stat.rfind(')')? + 1..].to_owned())
}

/// `kill <signal> -- <pids>`, and whether every signal was sent. No pids is a success.
fn kill(signal: &str, pids: &[u32]) -> bool {
    if pids.is_empty() {
        return true;
    }
    Command::new("kill")
        .arg(signal)
        .arg("--")
        .args(pids.iter().map(u32::to_string))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}
