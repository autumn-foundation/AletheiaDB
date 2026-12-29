//! `cargo xtask verus`: verify the Verus proofs in `formal/verus`.
//!
//! `VERUS` names a local `verus` binary. Without it, the task downloads the
//! pinned release and checks its SHA-256. The release names the Rust toolchain
//! that it links to, and rustup installs that toolchain.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use smop::{fs, sh};

/// The pinned release. Verus keeps the files of its weekly releases, and only
/// the newest of the rolling ones.
const RELEASE: &str = "0.2026.10.04.426d8b0";

/// The SHA-256 of the zip of [`RELEASE`].
const SHA256: &str = "624018662868563a7bec0dd07be5e4dd0c3d61124b4b55105765884bf2d4d1a0";

/// The proofs. Each is a crate root that Verus checks on its own; a test
/// compares the list with the directory.
const PROOFS: &[&str] = &["merge_rule.rs"];

/// The directory of [`PROOFS`], relative to the workspace root.
const PROOF_DIR: &str = "formal/verus";

/// `$VERUS`, or the pinned release, unpacked in `work`.
fn binary(work: &Path) -> Result<PathBuf> {
    if let Some(verus) = std::env::var_os("VERUS").filter(|verus| !verus.is_empty()) {
        return Ok(PathBuf::from(verus));
    }
    let zip = work.join("verus.zip");
    sh::cmd("curl")
        .args(["-fsSL", "--retry", "3", "-o"])
        .arg(&zip)
        .arg(format!(
            "https://github.com/verus-lang/verus/releases/download/release%2F{RELEASE}/verus-{RELEASE}-x86-linux.zip"
        ))
        .echo()
        .run()?;
    let sum = std::process::Command::new("sha256sum")
        .arg(&zip)
        .output()
        .context("run sha256sum")?;
    let sum = String::from_utf8_lossy(&sum.stdout);
    ensure!(
        sum.split_whitespace().next() == Some(SHA256),
        "the Verus download has SHA-256 `{sum}`, want {SHA256}"
    );
    sh::cmd("unzip")
        .arg("-q")
        .arg(&zip)
        .arg("-d")
        .arg(work)
        .run()?;
    Ok(work.join("verus-x86-linux/verus"))
}

/// The toolchain in the `version.json` of a release. The field is one line,
/// `"toolchain": "<name> (<note>)"`.
fn toolchain(version_json: &str) -> Option<&str> {
    version_json
        .split_once("\"toolchain\":")?
        .1
        .split('"')
        .nth(1)?
        .split_whitespace()
        .next()
}

/// Whether the log reports at least one proof and no error.
fn proved(log: &str) -> bool {
    log.lines()
        .filter_map(|line| line.strip_prefix("verification results:: "))
        .any(|line| line.ends_with(" verified, 0 errors") && !line.starts_with("0 "))
}

/// Get Verus, run it on each proof and check its result line.
///
/// # Errors
///
/// Returns an error when a proof fails, or when Verus cannot be installed.
pub fn check(root: &Path) -> Result<()> {
    let work = fs::temp_dir()?;
    let verus = binary(work.path())?;
    let versions = verus.with_file_name("version.json");
    let text = std::fs::read_to_string(&versions)
        .with_context(|| format!("read {}", versions.display()))?;
    let toolchain = toolchain(&text).context("version.json names no toolchain")?;
    sh::cmd("rustup")
        .args(["toolchain", "install", toolchain, "--profile", "minimal"])
        .echo()
        .run()?;
    for proof in PROOFS {
        // Under `cargo xtask`, rustup sets RUSTUP_TOOLCHAIN. Verus must choose
        // its own.
        let output = std::process::Command::new(&verus)
            .arg(root.join(PROOF_DIR).join(proof))
            .arg("--crate-type=lib")
            .env_remove("RUSTUP_TOOLCHAIN")
            .output()
            .with_context(|| format!("run {}", verus.display()))?;
        let log = String::from_utf8_lossy(&output.stdout);
        print!("{proof}: {log}");
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        ensure!(output.status.success(), "{proof}: verus: {}", output.status);
        ensure!(
            proved(&log),
            "{proof}: want `verification results:: <n> verified, 0 errors`"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
