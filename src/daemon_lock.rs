//! The single-owner claim on a data directory (Issue #2905).
//!
//! AletheiaDB is an embedded, **single-writer** store. When a daemon owns a data
//! directory, any other process that opens it becomes an unsupported second
//! writer — the exact configuration daemon mode exists to retire. This module is
//! the one place that claim is written and read, so the daemon, the CLI, the MCP
//! server, and the HTTP server cannot drift into disagreeing about who owns
//! what.
//!
//! # What the lock is, and is not
//!
//! [`DaemonLock::acquire`] creates `{data_dir}/daemon.lock` **exclusively**
//! (`O_CREAT|O_EXCL`) containing the owning process id. Exclusive creation is
//! what makes two daemons racing to claim the same directory resolve to one
//! winner rather than both believing they won, and it means the path is never
//! opened through a pre-existing symlink.
//!
//! A lock left behind by a **crashed** daemon is reclaimed: the recorded pid is
//! probed for liveness and, if dead, the stale file is removed and the claim
//! retried. Liveness — not mere file existence — is the test, so an unclean
//! shutdown never permanently bricks a data directory.
//!
//! It is *not* an OS-enforced mutual-exclusion primitive. A process that ignores
//! this module entirely can still open the directory. The lock defends against
//! accident (two daemons, a CLI command run while the daemon is up), not against
//! a hostile local process — which, having write access to the data directory,
//! could corrupt it directly anyway.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Name of the lock file inside a data directory.
pub const LOCK_FILE_NAME: &str = "daemon.lock";

/// How many times [`DaemonLock::acquire`] retries after reclaiming a stale lock.
///
/// One retry is the expected path (reclaim, then claim). The extra attempts
/// cover a second process reclaiming the same stale lock concurrently; a
/// persistent conflict means a live owner, which is reported rather than
/// retried forever.
const MAX_ACQUIRE_ATTEMPTS: usize = 3;

/// An exclusive claim on a data directory, released when dropped.
#[derive(Debug)]
pub struct DaemonLock {
    path: PathBuf,
    pid: u32,
}

impl DaemonLock {
    /// Claim `{data_dir}/daemon.lock` for the current process.
    ///
    /// # Errors
    ///
    /// Returns a human-readable message naming the owning pid when another live
    /// process holds the directory, or describing the I/O failure when the lock
    /// cannot be written.
    pub fn acquire(data_dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(data_dir).map_err(|e| {
            format!(
                "failed to create data directory '{}': {e}",
                data_dir.display()
            )
        })?;
        let path = data_dir.join(LOCK_FILE_NAME);
        let pid = std::process::id();

        for _ in 0..MAX_ACQUIRE_ATTEMPTS {
            match create_exclusive(&path) {
                Ok(mut file) => {
                    write!(file, "{pid}").map_err(|e| {
                        format!("failed to write lock file '{}': {e}", path.display())
                    })?;
                    file.sync_all().map_err(|e| {
                        format!("failed to flush lock file '{}': {e}", path.display())
                    })?;
                    return Ok(Self { path, pid });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    // Someone holds it. Live owner → refuse; dead owner (or an
                    // unreadable/garbage file) → reclaim and retry.
                    if let Some(owner) = owner_of(&path) {
                        return Err(already_owned_message(data_dir, owner));
                    }
                    if let Err(e) = fs::remove_file(&path)
                        && e.kind() != std::io::ErrorKind::NotFound
                    {
                        return Err(format!(
                            "failed to clear the stale lock file '{}': {e}",
                            path.display()
                        ));
                    }
                }
                Err(e) => {
                    return Err(format!(
                        "failed to write lock file '{}': {e}",
                        path.display()
                    ));
                }
            }
        }

        // Every attempt lost the race to another process claiming the same
        // stale lock. Whoever won is the owner.
        match owner_of(&path) {
            Some(owner) => Err(already_owned_message(data_dir, owner)),
            None => Err(format!(
                "could not claim the lock file '{}': it is being created and removed \
                 concurrently by another process",
                path.display()
            )),
        }
    }

    /// The lock file's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DaemonLock {
    /// Release the claim — but **only** if this process still owns it.
    ///
    /// Without the ownership check, a process whose lock had been reclaimed as
    /// stale (or replaced by an operator) would delete the *current* owner's
    /// lock on its way out, silently opening the directory to a second writer.
    fn drop(&mut self) {
        if owner_of(&self.path) == Some(self.pid) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Create the lock file, failing if it already exists.
///
/// `create_new` maps to `O_CREAT|O_EXCL`, which the kernel fails on a path whose
/// final component is a symlink — so this cannot be redirected into truncating
/// another file. On Unix the file is created `0600`: the pid is not a secret,
/// but a world-writable lock would let any local user forge ownership.
fn create_exclusive(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

/// The pid of the **live** process recorded in a lock file, if any.
///
/// `None` for an absent, unreadable, malformed, or stale lock — every one of
/// which means "no live owner", so a crashed daemon never blocks startup.
///
/// A lock recording *this* process's pid counts as held, deliberately: exempting
/// it would let one process acquire the same directory twice, ending with two
/// `DaemonLock` values whose `Drop`s each release a claim the other still
/// believes it holds.
#[must_use]
pub fn owner_of(lock_path: &Path) -> Option<u32> {
    let pid = fs::read_to_string(lock_path)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()?;
    pid_is_alive(pid).then_some(pid)
}

/// The pid of the live daemon owning `data_dir`, if any.
///
/// The check every non-daemon process runs before opening a data directory.
#[must_use]
pub fn live_owner(data_dir: &Path) -> Option<u32> {
    owner_of(&data_dir.join(LOCK_FILE_NAME))
}

/// The operator-facing refusal message, shared so every surface says the same
/// thing about the same situation.
#[must_use]
pub fn already_owned_message(data_dir: &Path, owner_pid: u32) -> String {
    format!(
        "data directory '{}' is owned by a running AletheiaDB daemon (pid {owner_pid}). \
         Opening it here would make this process a second writer, which AletheiaDB does \
         not support. Use the daemon's HTTP or MCP surface (`aletheia daemon status` \
         shows the URLs), or stop it first with `aletheia daemon stop`.",
        data_dir.display()
    )
}

/// Whether a process id currently exists.
///
/// Deliberately asymmetric: a false positive (pid reuse) costs a recoverable
/// startup refusal whose message says exactly how to proceed, while a false
/// negative costs data-directory corruption. Where the answer is uncertain,
/// this reports "alive".
#[cfg(unix)]
#[must_use]
pub fn pid_is_alive(pid: u32) -> bool {
    // `kill(pid, 0)` delivers no signal; it performs only the existence and
    // permission check, and unlike `/proc` it works on every Unix.
    //
    // SAFETY: both arguments are plain integers, no memory is accessed, and
    // signal 0 cannot affect the target process. A nonexistent pid returns -1
    // with ESRCH.
    if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        return true;
    }
    // EPERM: the process exists but belongs to another user.
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Windows counterpart of [`pid_is_alive`]: there is no `/proc` and no `kill`,
/// so the task list is the available existence check.
///
/// `tasklist.exe` is invoked by **absolute path** under `%SystemRoot%`: resolving
/// it through `PATH` would let a user-writable directory earlier in the search
/// order decide whether a daemon is considered alive — and a forged "not alive"
/// answer is what admits a second writer.
#[cfg(windows)]
#[must_use]
pub fn pid_is_alive(pid: u32) -> bool {
    let Ok(output) = std::process::Command::new(system32_tool("tasklist.exe"))
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .output()
    else {
        // Cannot tell: fail closed (assume live) so the lock never admits a
        // second writer because a helper was unavailable.
        return true;
    };
    tasklist_reports_pid(&String::from_utf8_lossy(&output.stdout), pid)
}

#[cfg(not(any(unix, windows)))]
#[must_use]
pub fn pid_is_alive(_pid: u32) -> bool {
    // Unknown platform: fail closed.
    true
}

/// Absolute path to a System32 tool, so process resolution never consults a
/// user-writable `PATH` entry.
#[cfg(windows)]
#[must_use]
pub fn system32_tool(name: &str) -> std::path::PathBuf {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    Path::new(&root).join("System32").join(name)
}

/// Whether `tasklist /FO CSV /NH` output reports `pid` as a running process.
///
/// Parses the **pid column** rather than substring-matching the whole output:
/// `tasklist` also prints session ids and memory figures, so a bare
/// `output.contains("512")` reports pid 512 as alive whenever any process uses
/// 512 K of memory. It also prints an informational "no tasks" line (not CSV)
/// when the filter matches nothing, which must read as "not alive".
///
/// CSV rows are `"Image Name","PID","Session Name","Session#","Mem Usage"`.
#[must_use]
pub fn tasklist_reports_pid(stdout: &str, pid: u32) -> bool {
    stdout.lines().any(|line| {
        line.split(',')
            .nth(1)
            .map(|field| field.trim().trim_matches('"'))
            .is_some_and(|field| field.parse::<u32>() == Ok(pid))
    })
}

#[cfg(test)]
mod tests;
