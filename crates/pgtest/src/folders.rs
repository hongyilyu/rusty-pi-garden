//! Where a server's files live, the lock that says whose they are, and the sweep that removes a
//! killed run's.
//!
//! Every server, and [`nothing_answers`]'s folder, has a stem `<pid>-<n>` and a lock file
//! `target/tmp/pg/<stem>.lock` that its process created and holds locked for as long as the
//! files live. Its other files are named for the stem, and [`StemFiles`] is the one list of them:
//!
//! - `target/tmp/pg/<stem>`, the data folder.
//! - `target/tmp/pg/<stem>.pgpass`, the password file only initdb reads.
//! - The socket folder, the first of these whose socket path fits: `target/tmp/pg/<stem>.s`,
//!   `$XDG_RUNTIME_DIR/pgtest-<stem>`, `<temp folder>/pgtest-<stem>`.
//!
//! The kernel releases a lock when its process dies, SIGKILL included, and std opens files
//! close-on-exec, so no postmaster inherits one. A lock file nobody holds is a dead run's, and
//! [`sweep`] stops its server and removes its files.

use std::ffi::OsStr;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::postmaster;

/// The most bytes a Unix socket's path holds: `sun_path`'s 108, less its closing NUL. PostgreSQL
/// refuses a longer one and says only that it could not start.
const SOCKET_PATH_MAX: usize = 107;

/// The `<n>` of each stem this process takes.
static STEMS: AtomicUsize = AtomicUsize::new(0);

/// `target/tmp/pg`, made if missing, for the binary that runs.
pub(crate) fn root() -> PathBuf {
    let exe = std::env::current_exe().expect("the running binary's path");
    let root = root_of(&exe);
    std::fs::create_dir_all(&root)
        .unwrap_or_else(|e| panic!("make the tests' scratch folder {}: {e}", root.display()));
    root
}

/// `target/tmp/pg` for the binary `exe`, by herald's rule: the binary's folder, less a last
/// `deps` (a test binary is in `target/<profile>/deps/`), then its parent's `tmp/pg`. So a
/// non-test binary in `target/<profile>/`, such as `herald-dev`, finds the same folder.
/// `CARGO_TARGET_TMPDIR` does not compile in a library.
fn root_of(exe: &Path) -> PathBuf {
    let mut profile = exe.parent().expect("the binary is in a folder");
    if profile.ends_with("deps") {
        profile = profile.parent().expect("deps/ is in target/<profile>/");
    }
    profile
        .parent()
        .expect("the binary is in target/<profile>/")
        .join("tmp")
        .join("pg")
}

/// A stem this process owns, by the lock file it created and holds.
pub(crate) struct Claim {
    /// `<pid>-<n>`.
    pub(crate) stem: String,
    /// `<root>/<stem>.lock`.
    pub(crate) path: PathBuf,
    /// Held locked until it closes, as this drops.
    _file: File,
}

impl Claim {
    /// Takes the next free stem in `root`. A stem whose lock file exists, or whose file a sweep
    /// removed between its creation and its lock, is passed over.
    pub(crate) fn take(root: &Path) -> Claim {
        loop {
            let stem = format!(
                "{}-{}",
                std::process::id(),
                STEMS.fetch_add(1, Ordering::Relaxed)
            );
            let path = root.join(format!("{stem}.lock"));
            let file = match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("make the lock file {}: {e}", path.display()),
            };
            file.lock()
                .unwrap_or_else(|e| panic!("lock {}: {e}", path.display()));
            if names(&path, &file) {
                return Claim {
                    stem,
                    path,
                    _file: file,
                };
            }
        }
    }
}

/// Whether `path` still names `file`: the same device and inode.
fn names(path: &Path, file: &File) -> bool {
    match (std::fs::symlink_metadata(path), file.metadata()) {
        (Ok(named), Ok(held)) => named.dev() == held.dev() && named.ino() == held.ino(),
        _ => false,
    }
}

/// The files named for a stem in `root`, other than its lock file: what a server of the stem makes,
/// what its drop removes and what [`sweep`] removes once its run has gone.
pub(crate) struct StemFiles {
    /// `<root>/<stem>`.
    pub(crate) data: PathBuf,
    /// `<root>/<stem>.pgpass`, which only initdb reads.
    pub(crate) password: PathBuf,
    /// The socket folders a server of the stem may take, [`socket_candidates`] from this process's
    /// `$XDG_RUNTIME_DIR` and temp folder. The first is `<root>/<stem>.s`, and the rest are the
    /// fallbacks outside `root`.
    pub(crate) sockets: Vec<PathBuf>,
}

impl StemFiles {
    pub(crate) fn of(root: &Path, stem: &str) -> StemFiles {
        StemFiles {
            data: root.join(stem),
            password: root.join(format!("{stem}.pgpass")),
            sockets: socket_candidates(
                root,
                std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
                &std::env::temp_dir(),
                stem,
            ),
        }
    }

    /// Removes the data folder, `socket` and the password file, in that order, until one stays.
    /// Whether all are gone.
    pub(crate) fn remove_with(&self, socket: &Path) -> bool {
        [&*self.data, socket, &*self.password]
            .into_iter()
            .all(remove)
    }
}

/// The socket folders a server of `stem` may take, in the order X2 rules: `<root>/<stem>.s`, then
/// `<runtime_dir>/pgtest-<stem>` when `runtime_dir` (`$XDG_RUNTIME_DIR`) is set and absolute, then
/// `<temp>/pgtest-<stem>`.
fn socket_candidates(
    root: &Path,
    runtime_dir: Option<&OsStr>,
    temp: &Path,
    stem: &str,
) -> Vec<PathBuf> {
    let mut candidates = vec![root.join(format!("{stem}.s"))];
    if let Some(runtime_dir) = runtime_dir.map(Path::new).filter(|dir| dir.is_absolute()) {
        candidates.push(runtime_dir.join(format!("pgtest-{stem}")));
    }
    candidates.push(temp.join(format!("pgtest-{stem}")));
    candidates
}

/// The first of `candidates`, as [`socket_candidates`] gives them, that [`socket_fits`].
///
/// # Errors
///
/// When none fits: what [`socket_fits`] says of the first, the one under `target/`.
pub(crate) fn choose(candidates: &[PathBuf]) -> Result<PathBuf, String> {
    match candidates.iter().find(|dir| socket_fits(dir).is_ok()) {
        Some(dir) => Ok(dir.clone()),
        None => Err(socket_fits(&candidates[0]).unwrap_err()),
    }
}

/// Whether the socket PostgreSQL makes in `dir` has a path of at most 107 bytes, and `dir` is
/// UTF-8, which pg's socket URL needs; if not, what to say, naming the path and the fix.
fn socket_fits(dir: &Path) -> Result<(), String> {
    let socket = dir.join(format!(".s.PGSQL.{}", pg::PORT));
    let length = socket.as_os_str().len();
    if dir.to_str().is_none() {
        return Err(format!(
            "the tests' PostgreSQL socket would be {}, which is not UTF-8, so no socket URL can \
             name it: run the tests from another checkout, or set CARGO_TARGET_DIR to a UTF-8 \
             folder",
            socket.display()
        ));
    }
    if length > SOCKET_PATH_MAX {
        return Err(format!(
            "the tests' PostgreSQL socket would be {}, {length} bytes, past the {SOCKET_PATH_MAX} \
             a Unix socket's path holds: run the tests from a shorter checkout, or set \
             CARGO_TARGET_DIR to a shorter folder",
            socket.display()
        ));
    }
    Ok(())
}

/// Whether pg_ctl can start a server in the data folder `data`. pg_ctl hands sh the folder in
/// double quotes, where `"`, `$`, a backtick and `\` do not stand for themselves.
pub(crate) fn data_fits(data: &Path) -> Result<(), String> {
    let quoted = b"\"$`\\";
    match data
        .as_os_str()
        .as_bytes()
        .iter()
        .find(|byte| quoted.contains(byte))
    {
        Some(&byte) => Err(format!(
            "the tests' PostgreSQL data folder would be {}, which holds {:?}, a character sh does \
             not take as itself inside the double quotes pg_ctl puts the folder in: set \
             CARGO_TARGET_DIR to a folder whose path has no \", $, ` or \\",
            data.display(),
            char::from(byte)
        )),
        None => Ok(()),
    }
}

/// Makes `dir`, mode 0700, so only this user reaches what is in it.
pub(crate) fn make_private(dir: &Path) {
    DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .unwrap_or_else(|e| panic!("make the folder {}: {e}", dir.display()));
}

/// Removes `path`, a folder with all it holds or a file. Whether it is gone, as it is when it
/// was never there.
pub(crate) fn remove(path: &Path) -> bool {
    let removed = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) => Err(e),
    };
    match removed {
        Ok(()) => true,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// A socket-form URL for a fresh 0700 folder no server listens in, the URL an app sees while
/// PostgreSQL is not up yet. Connecting through it fails at once with no such socket, which pg
/// names `StoreError::Unreachable`.
///
/// One folder per process, made on the first call. It stays until the process ends, and the next
/// run's sweep removes it.
///
/// # Panics
///
/// When the folder cannot be made, or no socket folder fits, with the fix.
pub fn nothing_answers() -> String {
    static NOTHING: OnceLock<(String, Claim)> = OnceLock::new();
    let (url, _claim) = NOTHING.get_or_init(|| {
        let root = root();
        let claim = Claim::take(&root);
        let folder =
            choose(&StemFiles::of(&root, &claim.stem).sockets).unwrap_or_else(|e| panic!("{e}"));
        make_private(&folder);
        (pg::socket_url_of(&folder, "pgtest", "pgtest"), claim)
    });
    url.clone()
}

/// Stops the servers of runs that have gone and removes their files: every stem in `root` whose
/// lock file no live process holds. Never panics.
///
/// For each such stem, a verified postmaster gets SIGCONT and SIGQUIT and up to 10 seconds to go.
/// One that stays keeps its files for the next sweep. A postmaster that cannot be verified, as
/// where `/proc` does not show it, is not signalled, and its files go. Outside `root` only the two
/// fallback socket folders of a dead stem go, each only when it is empty or its socket's lock file
/// names the stem's data folder.
pub(crate) fn sweep(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(stem) = name.to_str().and_then(|name| name.strip_suffix(".lock"))
            && is_stem(stem)
        {
            sweep_stem(root, stem);
        }
    }
}

/// Whether `name` is `<digits>-<digits>`.
fn is_stem(name: &str) -> bool {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    name.split_once('-')
        .is_some_and(|(pid, n)| digits(pid) && digits(n))
}

fn sweep_stem(root: &Path, stem: &str) {
    let lock = root.join(format!("{stem}.lock"));
    let Ok(file) = File::open(&lock) else {
        return;
    };
    // Held: its run lives. Then the path must still name the file locked, since another sweep
    // may have removed it and a new run made its own.
    if file.try_lock().is_err() || !names(&lock, &file) {
        return;
    }
    let files = StemFiles::of(root, stem);
    if let Some(pm) = postmaster::postmaster(&files.data)
        && !postmaster::end(pm, &files.data)
    {
        return;
    }
    let (in_root, fallbacks) = (&files.sockets[0], &files.sockets[1..]);
    let mut gone = files.remove_with(in_root);
    for fallback in fallbacks {
        gone &= remove_fallback(fallback, &files.data);
    }
    if gone {
        remove(&lock);
    }
}

/// Removes the fallback socket folder `dir` of a dead stem, when it is empty or its socket's
/// lock file names the stem's data folder `data` on its second line. Whether it is gone.
fn remove_fallback(dir: &Path, data: &Path) -> bool {
    if std::fs::remove_dir(dir).is_ok() || !dir.exists() {
        return true;
    }
    let lock = dir.join(format!(".s.PGSQL.{}.lock", pg::PORT));
    let ours = std::fs::read_to_string(lock)
        .is_ok_and(|text| text.lines().nth(1).map(Path::new) == Some(data));
    ours && remove(dir)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    use super::*;

    /// A folder whose socket's path is `length` bytes long.
    fn folder_for(length: usize) -> PathBuf {
        let socket = "/.s.PGSQL.5432".len();
        PathBuf::from(format!("/{}", "d".repeat(length - socket - 1)))
    }

    #[test]
    fn a_socket_path_of_107_bytes_fits_and_one_of_108_is_refused_naming_it_and_the_fix() {
        let fits = folder_for(107);
        assert_eq!(fits.join(".s.PGSQL.5432").as_os_str().len(), 107);
        assert_eq!(socket_fits(&fits), Ok(()));
        let long = folder_for(108);
        let refused = socket_fits(&long).unwrap_err();
        let socket = long.join(".s.PGSQL.5432");
        assert!(
            refused.contains(&format!("{}, 108 bytes", socket.display())),
            "{refused}"
        );
        assert!(refused.contains("shorter checkout"), "{refused}");
        assert!(refused.contains("CARGO_TARGET_DIR"), "{refused}");
    }

    #[test]
    fn the_socket_folder_is_the_first_that_fits_in_x2s_order() {
        let short_root = Path::new("/t/target/tmp/pg");
        let long_root = folder_for(120);
        let runtime = OsString::from("/run/user/1000");
        let temp = Path::new("/tmp");
        let pick = |root: &Path, runtime: Option<&OsStr>, temp: &Path| {
            choose(&socket_candidates(root, runtime, temp, "12-3"))
        };
        assert_eq!(
            pick(short_root, Some(&runtime), temp),
            Ok(PathBuf::from("/t/target/tmp/pg/12-3.s"))
        );
        assert_eq!(
            pick(&long_root, Some(&runtime), temp),
            Ok(PathBuf::from("/run/user/1000/pgtest-12-3"))
        );
        for unusable in [
            None,
            Some(OsStr::new("")),
            Some(OsStr::new("run/user/1000")),
        ] {
            assert_eq!(
                pick(&long_root, unusable, temp),
                Ok(PathBuf::from("/tmp/pgtest-12-3")),
                "{unusable:?}"
            );
        }
        let long_runtime = folder_for(110).into_os_string();
        assert_eq!(
            pick(&long_root, Some(&long_runtime), temp),
            Ok(PathBuf::from("/tmp/pgtest-12-3"))
        );
        let refused = pick(&long_root, Some(&long_runtime), &folder_for(110)).unwrap_err();
        assert!(
            refused.contains(&long_root.join("12-3.s").display().to_string()),
            "{refused}"
        );
        assert!(refused.contains("CARGO_TARGET_DIR"), "{refused}");
    }

    #[test]
    fn a_folder_that_is_not_utf8_does_not_fit() {
        let root = PathBuf::from(OsString::from_vec(b"/t/\xff".to_vec()));
        assert!(socket_fits(&root.join("1-0.s")).is_err());
        assert_eq!(
            choose(&socket_candidates(&root, None, Path::new("/tmp"), "1-0")),
            Ok(PathBuf::from("/tmp/pgtest-1-0"))
        );
    }

    #[test]
    fn the_root_is_beside_the_binaries_for_a_test_and_for_a_dev_binary() {
        for exe in [
            "/c/target/debug/deps/store-1a2b",
            "/c/target/debug/herald-dev",
        ] {
            assert_eq!(
                root_of(Path::new(exe)),
                PathBuf::from("/c/target/tmp/pg"),
                "{exe}"
            );
        }
    }

    #[test]
    fn a_data_folder_holding_what_sh_reads_in_double_quotes_is_refused_naming_the_fix() {
        assert_eq!(data_fits(Path::new("/t/a b,c'd/1-0")), Ok(()));
        for byte in ['"', '$', '`', '\\'] {
            let data = PathBuf::from(format!("/t/a{byte}b/1-0"));
            let refused = data_fits(&data).unwrap_err();
            assert!(refused.contains("CARGO_TARGET_DIR"), "{refused}");
            assert!(refused.contains(&format!("{byte:?}")), "{refused}");
        }
    }

    #[test]
    fn a_stem_is_two_numbers() {
        for stem in ["1-0", "123456-78"] {
            assert!(is_stem(stem), "{stem}");
        }
        for name in ["1", "1-", "-0", "1-0.s", "a-0", "1-0-2", "pgtest-1"] {
            assert!(!is_stem(name), "{name}");
        }
    }
}
