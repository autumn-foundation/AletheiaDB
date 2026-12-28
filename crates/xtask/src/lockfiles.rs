//! Each committed `Cargo.lock` is the one its manifests resolve to.
//!
//! Cargo rewrites a stale lockfile without a word unless it gets `--locked`,
//! and `cargo xtask` is itself a cargo build. So a pull request whose lockfile
//! contradicts `Cargo.toml` is green in every job, while each job builds other
//! versions than the lockfile names. `cargo build --locked` in the
//! `Dockerfile` then fails on trunk, after the merge.

use std::path::Path;

use anyhow::{Result, bail};
use smop::sh;

/// The manifest that `lockfile` belongs to: the `Cargo.toml` beside it.
#[must_use]
pub fn manifest_of(lockfile: &str) -> String {
    lockfile
        .strip_suffix("Cargo.lock")
        .map_or_else(|| lockfile.to_owned(), |dir| format!("{dir}Cargo.toml"))
}

/// Git exports these to its hooks, and they override the working directory.
const GIT_LOCATION_ENV: [&str; 3] = ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"];

/// Why `lockfile` is stale, or `None` when it is current.
fn stale_reason(root: &Path, lockfile: &str) -> Result<Option<String>> {
    // The cargo run that built this binary already repaired a stale root
    // lockfile on disk, so only a comparison with the commit can see it.
    let mut diff = sh::cmd("git")
        .args(["diff", "--name-only", "HEAD", "--", lockfile])
        .dir(root);
    for var in GIT_LOCATION_ENV {
        diff = diff.env_remove(var);
    }
    let changed = diff.output()?;
    if !changed.trim().is_empty() {
        return Ok(Some(
            "differs from the committed file: cargo updated it to match the \
             manifests, or it has edits that are not committed"
                .to_owned(),
        ));
    }
    // `--workspace` re-resolves the members alone, so newer releases of
    // other crates do not count as a change. It downloads no crate.
    let resolved = sh::cargo()
        .args(["update", "--workspace", "--locked", "--manifest-path"])
        .arg(manifest_of(lockfile))
        .dir(root)
        .capture()?;
    Ok((!resolved.success()).then(|| resolved.stderr().trim().to_owned()))
}

/// Check every one of `lockfiles` and report all the stale ones together.
///
/// # Errors
///
/// Returns an error that names each stale lockfile and the command that
/// updates it, or when git or cargo cannot run.
pub fn check(root: &Path, lockfiles: &[&str]) -> Result<()> {
    let mut stale = Vec::new();
    for &lockfile in lockfiles {
        if let Some(reason) = stale_reason(root, lockfile)? {
            stale.push(format!(
                "{lockfile}: {reason}\n  fix: cargo update --workspace --manifest-path {}, \
                 then commit {lockfile}",
                manifest_of(lockfile)
            ));
        } else {
            println!("{lockfile}: matches its manifests");
        }
    }
    if stale.is_empty() {
        return Ok(());
    }
    bail!("stale lockfiles:\n{}", stale.join("\n"))
}

#[cfg(test)]
mod tests;
