//! Run one cargo-fuzz target under AddressSanitizer.

use std::path::Path;

use anyhow::{Result, bail};
use smop::sh;

use crate::gha;

/// The fuzz targets CI runs. Each is a `[[bin]]` of `fuzz/Cargo.toml`, and
/// fuzz.yml's matrix lists exactly these; tests check both.
pub const TARGETS: &[&str] = &[
    "wal_entry_parsing",
    "wal_replay",
    "temporal_reconstruction",
    "property_serialization",
    "timestamp_arithmetic",
];

/// The job summary for one target's run.
#[must_use]
pub fn summary(target: &str, seconds: u64) -> String {
    format!(
        "## Fuzz target: {target}\n\n- Duration: {seconds}s\n- Sanitizer: address\n\
         - Corpus: fuzz/corpus/{target}\n- Crash artifacts: fuzz/artifacts/{target}\n"
    )
}

/// Install cargo-fuzz with the stable toolchain when it is missing.
///
/// # Errors
///
/// Returns an error when the install fails.
pub fn ensure_cargo_fuzz() -> Result<()> {
    if sh::cmd("cargo").args(["fuzz", "--version"]).success()? {
        return Ok(());
    }
    sh::cmd("cargo")
        .args(["+stable", "install", "cargo-fuzz", "--locked"])
        .echo()
        .run()
}

/// Fuzz `target` for `seconds` on nightly with AddressSanitizer, then write
/// the job summary whatever the outcome.
///
/// # Errors
///
/// Returns an error for an unknown target, or when the fuzzer finds a crash
/// or cannot run.
pub fn run(root: &Path, target: &str, seconds: u64) -> Result<()> {
    if !TARGETS.contains(&target) {
        bail!(
            "unknown fuzz target `{target}`; the targets are: {}",
            TARGETS.join(", ")
        );
    }
    ensure_cargo_fuzz()?;
    let result = sh::cmd("cargo")
        .args([
            "+nightly",
            "fuzz",
            "run",
            "--sanitizer",
            "address",
            target,
            "--",
            &format!("-max_total_time={seconds}"),
        ])
        .dir(root)
        .echo()
        .run();
    gha::summary_only(&summary(target, seconds));
    result
}

#[cfg(test)]
mod tests;
