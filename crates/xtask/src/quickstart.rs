//! The 60-second quickstart: build the guided demo, run it inside the
//! time-to-first-query budget, and check every guided query printed its
//! answer.

use std::path::Path;
use std::time::Instant;

use anyhow::{Result, bail};
use smop::sh;

/// Default run-time budget. The one-time build is not counted.
pub const DEFAULT_BUDGET_SECONDS: u64 = 60;

/// A line each guided query must print, verbatim.
pub const EXPECTED_LINES: &[&str] = &[
    "Alice is currently: CTO",
    "Alice KNOWS Bob",
    "On founding day, Alice was: Engineer",
    "\"Engineer\" then vs \"CTO\" now",
    "v3: title = CTO",
];

/// The expected lines `output` lacks.
#[must_use]
pub fn missing_lines(output: &str) -> Vec<&'static str> {
    EXPECTED_LINES
        .iter()
        .copied()
        .filter(|l| !output.contains(l))
        .collect()
}

/// Build and run the demo, enforce `budget_seconds`, and check its output.
/// The output is also written to `demo_output.txt`.
///
/// # Errors
///
/// Returns an error when the build or the demo fails, the run is over
/// budget, or a guided query's line is missing.
pub fn demo(root: &Path, budget_seconds: u64) -> Result<()> {
    let build = Instant::now();
    sh::cargo()
        .args(["build", "--example", "demo"])
        .dir(root)
        .echo()
        .run()?;
    println!(
        "Cold/warm build wall-clock: {} s (excluded from TTFQ)",
        build.elapsed().as_secs()
    );

    let exe = root
        .join("target/debug/examples")
        .join(format!("demo{}", std::env::consts::EXE_SUFFIX));
    let started = Instant::now();
    let captured = sh::cmd(&exe).dir(root).capture()?;
    let elapsed_ms = started.elapsed().as_millis();
    print!("{}", captured.stdout());
    eprint!("{}", captured.stderr());
    smop::fs::write_string(root.join("demo_output.txt"), captured.stdout())?;
    println!("----------------------------------------------------------");
    println!("Demo exit status: {}", captured.code());
    println!(
        "Demo run wall-clock: {elapsed_ms} ms (budget: {} ms)",
        budget_seconds * 1000
    );
    if !captured.success() {
        bail!("demo exited non-zero: a guided query errored");
    }
    if elapsed_ms > u128::from(budget_seconds) * 1000 {
        bail!(
            "TTFQ {elapsed_ms} ms exceeded budget {} ms",
            budget_seconds * 1000
        );
    }
    let missing = missing_lines(captured.stdout());
    if !missing.is_empty() {
        bail!("the demo did not print: {}", missing.join(" | "));
    }
    println!("All guided queries produced their expected output.");
    Ok(())
}

/// Build and run the first-use doc snippets in a clean-room project
/// (`scripts/onramp/clean_room_snippets.py`). `target_dir`, relative to the
/// root, keeps the snippet builds out of the main target directory.
///
/// # Errors
///
/// Returns an error when a snippet does not build or run.
pub fn snippets(
    root: &Path,
    work: Option<&str>,
    log: Option<&str>,
    target_dir: Option<&str>,
) -> Result<()> {
    let mut cmd = sh::cmd("python3").arg("scripts/onramp/clean_room_snippets.py");
    if let Some(dir) = target_dir {
        cmd = cmd.env("CARGO_TARGET_DIR", root.join(dir));
    }
    if let Some(w) = work {
        cmd = cmd.args(["--work", w]);
    }
    if let Some(l) = log {
        cmd = cmd.args(["--log", l]);
    }
    cmd.dir(root).echo().run()
}

/// Start the server as `clients/typescript/README.md` says, then run that
/// page's blocks and the SDK examples
/// (`scripts/onramp/clean_room_typescript.py`).
///
/// # Errors
///
/// Returns an error when the server does not start, or a block or an example
/// fails.
pub fn typescript(root: &Path, work: Option<&str>) -> Result<()> {
    let mut cmd = sh::cmd("python3").arg("scripts/onramp/clean_room_typescript.py");
    if let Some(w) = work {
        cmd = cmd.args(["--work", w]);
    }
    cmd.dir(root).echo().run()
}

#[cfg(test)]
mod tests;
