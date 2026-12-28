//! Compat fixtures: a data directory that a **published** release wrote, for
//! `tests/integration/release_compat.rs` to open.

use std::path::Path;

use anyhow::{Result, bail};
use smop::sh;

const FIXTURES: &str = "tests/fixtures/compat";

/// The manifest of the throwaway crate that writes the fixture. `[workspace]`
/// keeps it out of this workspace, whose `target/` it is built in.
///
/// # Errors
///
/// Returns an error when `version` is not `x.y.z`.
pub fn generator_manifest(version: &str) -> Result<String> {
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 3 || !parts.iter().all(|p| p.parse::<u64>().is_ok()) {
        bail!("'{version}' is not a release version such as 0.6.0");
    }
    Ok(format!(
        "[package]\nname = \"generator\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
         [dependencies]\naletheiadb = \"={version}\"\n\n[workspace]\n"
    ))
}

/// Build the generator against the published `version` and write its fixture.
/// A fixture that exists is left as it is: it is a record, not a build output.
///
/// # Errors
///
/// Returns an error for a bad version, or when the build or the run fails.
pub fn write_fixture(root: &Path, version: &str) -> Result<()> {
    let manifest = generator_manifest(version)?;
    let fixtures = root.join(FIXTURES);
    let out = fixtures.join(format!("aletheiadb-{version}"));
    if out.exists() {
        println!("{} exists, nothing to do", out.display());
        return Ok(());
    }

    let krate = root.join("target/compat-fixture").join(version);
    let src = krate.join("src");
    smop::fs::create_dir_all(&src)?;
    std::fs::write(krate.join("Cargo.toml"), manifest)?;
    smop::fs::copy(fixtures.join("generator.rs"), src.join("main.rs"))?;
    smop::fs::copy(
        root.join("tests/integration/release_compat/state.rs"),
        src.join("state.rs"),
    )?;

    // Write next to the crate and move at the end, so a failed run leaves no
    // half fixture that the next run takes for a complete one.
    let staging = krate.join("fixture");
    if staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }
    for setup in ["plain", "encrypted"] {
        let dir = staging.join(setup);
        smop::fs::create_dir_all(&dir)?;
        sh::cargo()
            .args(["run", "--quiet", "--", setup])
            .arg(&dir)
            .arg(fixtures.join("test-key.hex"))
            .dir(&krate)
            .echo()
            .run()?;
        // Lock files of the live handle, not data.
        for lock in ["wal/writer.lock", "indexes/writer.lock"] {
            let lock = dir.join(lock);
            if lock.exists() {
                std::fs::remove_file(lock)?;
            }
        }
    }
    std::fs::rename(&staging, &out)?;
    println!("wrote {}", out.display());
    Ok(())
}

#[cfg(test)]
mod tests;
