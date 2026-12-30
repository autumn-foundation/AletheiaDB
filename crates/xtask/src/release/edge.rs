//! Edge releases: a rolling GitHub prerelease of trunk (ADR-0075).
//!
//! One release, tagged [`EDGE_TAG`], is replaced by each run that finds a
//! new trunk commit. It carries the same CLI archives as a stable release
//! and the Python wheels. It never publishes to crates.io or PyPI, and it is
//! never marked the latest release.
//!
//! The build is stamped with a prerelease version so that `aletheia --version`
//! and the wheel names say what they are: `0.5.0` on trunk becomes
//! `0.5.1-edge.20261214181723+g331f08e` for Cargo and `0.5.1.dev20261214181723`
//! for Python. Both sort above the last stable release and below the next one.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use smop::sh;

use super::package_version;
use crate::gha;

/// The tag and release name of the rolling edge prerelease. It does not
/// match `v*.*.*` or `python-v*`, so it starts neither release workflow,
/// and `git describe` in the version bump skips it (`--match v[0-9]*`).
pub const EDGE_TAG: &str = "edge";

/// The versions an edge build is stamped with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeVersion {
    /// SemVer for the Cargo manifests: `0.5.1-edge.<stamp>+g<sha>`.
    pub cargo: String,
    /// PEP 440 for `pyproject.toml`: `0.5.1.dev<stamp>`.
    pub python: String,
}

impl EdgeVersion {
    /// The version for `python/Cargo.toml`: `0.5.1-dev<stamp>`. maturin
    /// reads the crate version as PEP 440 even when `pyproject.toml` sets
    /// one, and rejects `-edge.<stamp>+g<sha>`. `-dev<stamp>` is both valid
    /// SemVer and PEP 440 (it normalizes to [`Self::python`]). The Python
    /// crate is never published to crates.io, so it needs no `edge` label.
    ///
    /// # Errors
    ///
    /// Returns an error when [`Self::python`] is not `<core>.dev<stamp>`.
    pub fn python_crate(&self) -> Result<String> {
        let (core, stamp) = self
            .python
            .rsplit_once(".dev")
            .with_context(|| format!("{} is not a .dev version", self.python))?;
        Ok(format!("{core}-dev{stamp}"))
    }
}

/// Which edge version a stamped file takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stamp {
    /// [`EdgeVersion::cargo`].
    Cargo,
    /// [`EdgeVersion::python_crate`].
    PythonCrate,
    /// [`EdgeVersion::python`].
    Python,
}

/// The `(major, minor, patch)` of a SemVer version, ignoring any
/// prerelease or build suffix, and whether it had a prerelease.
fn core_version(version: &str) -> Result<((u64, u64, u64), bool)> {
    let no_build = version.split('+').next().unwrap_or(version);
    let (core, pre) = match no_build.split_once('-') {
        Some((core, _)) => (core, true),
        None => (no_build, false),
    };
    let parts: Vec<u64> = core
        .split('.')
        .map(str::parse)
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("{version} is not a SemVer version"))?;
    let [major, minor, patch] = parts[..] else {
        bail!("{version} is not a MAJOR.MINOR.PATCH version");
    };
    Ok(((major, minor, patch), pre))
}

/// The edge versions for a trunk at crate version `base`, committed at
/// `stamp` (UTC `YYYYMMDDHHMMSS`) as commit `sha`.
///
/// A stable `base` is followed by its next patch, so the edge build sorts
/// after the release it builds on. A prerelease `base` (`0.6.0-rc.1`)
/// already names the next release, so its core is kept.
///
/// # Errors
///
/// Returns an error when `base` is not a SemVer version, or `stamp` is not
/// 14 digits, or `sha` is not hex.
pub fn edge_version(base: &str, stamp: &str, sha: &str) -> Result<EdgeVersion> {
    if stamp.len() != 14 || !stamp.bytes().all(|b| b.is_ascii_digit()) || stamp.starts_with('0') {
        bail!("commit stamp {stamp:?} is not YYYYMMDDHHMMSS");
    }
    if sha.len() < 7 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("{sha:?} is not a commit sha");
    }
    let ((major, minor, patch), pre) = core_version(base)?;
    let patch = if pre { patch } else { patch + 1 };
    let core = format!("{major}.{minor}.{patch}");
    let short = &sha[..7];
    Ok(EdgeVersion {
        cargo: format!("{core}-edge.{stamp}+g{short}"),
        python: format!("{core}.dev{stamp}"),
    })
}

/// Whether a run publishes: always when forced, else only when the edge tag
/// does not already point at `head`.
#[must_use]
pub fn should_publish(head: &str, edge_tag: Option<&str>, force: bool) -> bool {
    force || edge_tag != Some(head)
}

/// The commit the remote's [`EDGE_TAG`] points at, from `git ls-remote`
/// output. An annotated tag's peeled `^{}` line wins over the tag object.
#[must_use]
pub fn remote_tag_commit(ls_remote: &str) -> Option<String> {
    let tag_ref = format!("refs/tags/{EDGE_TAG}");
    let peeled = format!("{tag_ref}^{{}}");
    let mut plain = None;
    for line in ls_remote.lines() {
        let Some((sha, name)) = line.split_once('\t') else {
            continue;
        };
        if name == peeled {
            return Some(sha.to_owned());
        }
        if name == tag_ref {
            plain = Some(sha.to_owned());
        }
    }
    plain
}

/// `text` with the `version = "..."` line of its `[section]` table set to
/// `version`. Only the first `version` key of that table changes, so a
/// dependency's `version` in another table is left alone.
///
/// # Errors
///
/// Returns an error when the table or its `version` key is missing.
pub fn set_table_version(text: &str, section: &str, version: &str) -> Result<String> {
    let header = format!("[{section}]");
    let mut out = Vec::new();
    let mut in_table = false;
    let mut done = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            in_table = trimmed.trim_end() == header;
        }
        let is_version = trimmed
            .strip_prefix("version")
            .is_some_and(|rest| rest.trim_start().starts_with('='));
        if in_table && !done && is_version {
            out.push(format!("version = \"{version}\""));
            done = true;
        } else {
            out.push(line.to_owned());
        }
    }
    if !done {
        bail!("no `version` key in the [{section}] table");
    }
    let mut joined = out.join("\n");
    if text.ends_with('\n') {
        joined.push('\n');
    }
    Ok(joined)
}

/// The files an edge build stamps, with the table that holds each version
/// and which of the two versions it takes.
const STAMPED: [(&str, &str, Stamp); 3] = [
    ("Cargo.toml", "package", Stamp::Cargo),
    ("python/Cargo.toml", "package", Stamp::PythonCrate),
    ("python/pyproject.toml", "project", Stamp::Python),
];

/// The lockfiles that name a stamped crate, with the package and its version.
/// maturin runs `cargo package --list --locked` for the source distribution,
/// which fails when the lockfile has another version than the manifest.
const STAMPED_LOCKS: [(&str, &str, Stamp); 3] = [
    ("Cargo.lock", "aletheiadb", Stamp::Cargo),
    ("python/Cargo.lock", "aletheiadb", Stamp::Cargo),
    ("python/Cargo.lock", "aletheiadb-py", Stamp::PythonCrate),
];

/// The text of a `Cargo.lock` with the version of `package` set to `version`.
/// It keeps the line endings: a checkout on Windows can have CRLF.
///
/// # Errors
///
/// Returns an error unless the lockfile has the package exactly one time.
pub fn set_lock_version(text: &str, package: &str, version: &str) -> Result<String> {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let name = format!("name = \"{package}\"{eol}version = \"");
    let mut parts = text.split(&name);
    let (Some(before), Some(after), None) = (parts.next(), parts.next(), parts.next()) else {
        bail!("the lockfile does not have the package {package} exactly one time");
    };
    let (_, rest) = after
        .split_once('"')
        .with_context(|| format!("{package} has no version in the lockfile"))?;
    Ok(format!("{before}{name}{version}\"{rest}"))
}

/// Rewrite the root crate, the Python crate, `pyproject.toml` and the
/// lockfiles to the edge versions. CI only: the stamped tree is never committed.
///
/// # Errors
///
/// Returns an error when a file cannot be read, has no version, or cannot
/// be written.
pub fn stamp(root: &Path, version: &EdgeVersion) -> Result<()> {
    let version_for = |which| {
        Ok::<_, anyhow::Error>(match which {
            Stamp::Cargo => version.cargo.clone(),
            Stamp::PythonCrate => version.python_crate()?,
            Stamp::Python => version.python.clone(),
        })
    };
    for (file, section, which) in STAMPED {
        let path = root.join(file);
        let text = smop::fs::read_string(&path)?;
        let v = version_for(which)?;
        let stamped =
            set_table_version(&text, section, &v).with_context(|| format!("stamping {file}"))?;
        smop::fs::write_string(&path, stamped)?;
        println!("{file}: {v}");
    }
    for (file, package, which) in STAMPED_LOCKS {
        let path = root.join(file);
        let text = smop::fs::read_string(&path)?;
        let v = version_for(which)?;
        let stamped =
            set_lock_version(&text, package, &v).with_context(|| format!("stamping {file}"))?;
        smop::fs::write_string(&path, stamped)?;
        println!("{file}: {package} {v}");
    }
    Ok(())
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    Ok(sh::cmd("git")
        .args(args)
        .dir(root)
        .output()?
        .trim()
        .to_owned())
}

/// Decide whether this run publishes and with which versions. Sets the
/// `publish`, `sha`, `cargo_version` and `python_version` step outputs.
///
/// # Errors
///
/// Returns an error when git fails or the outputs cannot be written.
pub fn plan(root: &Path, force: bool) -> Result<()> {
    let head = git(root, &["rev-parse", "HEAD"])?;
    let stamp = sh::cmd("git")
        .args([
            "show",
            "-s",
            "--format=%cd",
            "--date=format-local:%Y%m%d%H%M%S",
            "HEAD",
        ])
        .env("TZ", "UTC")
        .dir(root)
        .output()?
        .trim()
        .to_owned();
    let remote = git(
        root,
        &[
            "ls-remote",
            "--tags",
            "origin",
            &format!("refs/tags/{EDGE_TAG}*"),
        ],
    )?;
    let current = remote_tag_commit(&remote);
    let manifest = smop::fs::read_string(root.join("Cargo.toml"))?;
    let version = edge_version(&package_version(&manifest)?, &stamp, &head)?;
    let publish = should_publish(&head, current.as_deref(), force);
    println!(
        "head={head} edge={} publish={publish} cargo={} python={}",
        current.as_deref().unwrap_or("(none)"),
        version.cargo,
        version.python
    );
    if !publish {
        println!("The edge release already builds {head}; nothing to do.");
    }
    gha::set_output("publish", if publish { "true" } else { "false" })?;
    gha::set_output("sha", &head)?;
    gha::set_output("cargo_version", &version.cargo)?;
    gha::set_output("python_version", &version.python)
}

/// The edge release's notes.
#[must_use]
pub fn release_notes(sha: &str, version: &EdgeVersion, repo: &str) -> String {
    format!(
        "Rolling build of `trunk` at {sha}.\n\
         \n\
         **This is not a stable release.** It is rebuilt from the newest trunk \
         commit and replaced, assets and tag included, by the next build. Use a \
         `vX.Y.Z` release for anything you need to keep.\n\
         \n\
         - Crate version: `{cargo}` (`aletheia --version`)\n\
         - Python wheels: `{python}`\n\
         - Changes since the last release: the `[Unreleased]` section of \
         [CHANGELOG.md](https://github.com/{repo}/blob/{sha}/CHANGELOG.md)\n\
         \n\
         The CLI archives have the same names as a stable release's, so \
         `https://github.com/{repo}/releases/download/{tag}/<asset>` always \
         serves the newest edge build. Install a wheel with \
         `pip install <wheel URL>`.\n\
         \n\
         Edge builds are never published to crates.io or PyPI.\n",
        cargo = version.cargo,
        python = version.python,
        tag = EDGE_TAG,
    )
}

/// The asset files in `dir`, sorted, so the upload order is stable.
///
/// # Errors
///
/// Returns an error when `dir` cannot be read or holds no files.
pub fn assets(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    if files.is_empty() {
        bail!("{} holds no release assets", dir.display());
    }
    Ok(files)
}

/// Replace the edge release with one at `sha` carrying the files in `dir`.
/// `gh` reads the token from `GH_TOKEN` and the repository from `GH_REPO`.
///
/// # Errors
///
/// Returns an error when the assets are missing or `gh` fails.
pub fn publish(root: &Path, dir: &Path, sha: &str, version: &EdgeVersion) -> Result<()> {
    let files = assets(dir)?;
    let repo = std::env::var("GH_REPO")
        .or_else(|_| std::env::var("GITHUB_REPOSITORY"))
        .context("set GH_REPO to the owner/name of the repository")?;
    let notes = std::env::temp_dir().join("aletheiadb-edge-notes.md");
    smop::fs::write_string(&notes, release_notes(sha, version, &repo))?;

    // Delete the old release and its tag first: `gh release create` reuses
    // an existing tag and would not move it to the new commit.
    let exists = sh::cmd("gh")
        .args(["release", "view", EDGE_TAG, "--repo", &repo])
        .dir(root)
        .capture()?
        .success();
    if exists {
        sh::cmd("gh")
            .args(["release", "delete", EDGE_TAG, "--yes", "--repo", &repo])
            .dir(root)
            .echo()
            .run()?;
    }
    // A tag left behind by a failed run has no release; delete it too.
    let tag_ref = format!("repos/{repo}/git/refs/tags/{EDGE_TAG}");
    let tag_left = sh::cmd("gh")
        .args(["api", &tag_ref, "--silent"])
        .dir(root)
        .capture()?
        .success();
    if tag_left {
        sh::cmd("gh")
            .args(["api", "-X", "DELETE", &tag_ref, "--silent"])
            .dir(root)
            .echo()
            .run()?;
    }
    let title = format!("Edge {}", version.cargo);
    sh::cmd("gh")
        .args(["release", "create", EDGE_TAG, "--repo", &repo])
        .args(["--target", sha, "--title", &title])
        .arg("--notes-file")
        .arg(&notes)
        .args(["--prerelease", "--latest=false"])
        .args(&files)
        .dir(root)
        .echo()
        .run()
}

#[cfg(test)]
mod tests;
