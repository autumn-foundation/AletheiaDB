//! Mutation testing: plan the PR-diff shards, run one shard, and gate the
//! combined score (TESTING.md, "Mutation Testing").
//!
//! Score = (caught + timeout) / (caught + timeout + missed) * 100. A timeout
//! counts as caught: the mutant made the suite hang, so it was detected.
//! Unviable mutants (they did not compile) are left out entirely.

pub mod gate;

use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result, bail};
use smop::sh;

use crate::gha;

/// Features the mutants build turns on. `http-server`, `parquet` and the
/// `semantic-*` set are here so src/http, src/api/export and src/experimental
/// are compiled and tested: without them every mutant there survives
/// (Issues #3899, #3925, #3989).
/// `semantic-reasoning` also turns on `semantic-diagnostics`. `embeddings`,
/// `semantic-retrieval-fusion` and `semantic-search` compile the MCP
/// embedding tools, fused `find_similar` and the semantic-search tools, whose
/// mutants would survive otherwise.
pub const FEATURES: &str = "config-toml,mcp-server,sharding-rpc,sql,cypher,http-server,parquet,semantic-temporal,semantic-characterization,semantic-reasoning,semantic-retrieval-fusion,semantic-search,embeddings";

/// PR mode: mutants per shard job. One mutant costs up to 14 minutes and
/// the baseline up to 28, so a shard of 7 fits the 150-minute job limit.
pub const PR_MUTANTS_PER_SHARD: usize = 7;

/// PR mode: the most shard jobs one PR may start. A diff with more mutants than
/// they can test in time gets a sample (see [`pr_shards`]).
pub const PR_MAX_SHARDS: usize = 25;

/// Weekly mode: round-robin shards the whole mutant set is split into. It
/// must be a multiple of [`JOBS_PER_WEEK`].
///
/// A shard must finish in the 350-minute job limit: a cancelled shard stops
/// at the same place in the tree each time, so the rest is never tested
/// (Issue #4268). With 28,547 mutants a shard has 24, about 4.3 hours on the
/// slowest runner. Raise this number when the weekly report names unfinished
/// shards.
pub const TOTAL_SHARDS: u64 = 1_200;

/// Weekly mode: shard jobs per run. The `idx` matrix in mutants.yml must list
/// `0..JOBS_PER_WEEK`; a test checks it.
pub const JOBS_PER_WEEK: u64 = 12;

/// Weekly mode: weeks until every shard has run once. Also the distance
/// between the shards of one week.
pub const ROTATION_WEEKS: u64 = TOTAL_SHARDS / JOBS_PER_WEEK;

const _: () = assert!(TOTAL_SHARDS.is_multiple_of(JOBS_PER_WEEK));

/// The diff the PR mode mutates.
pub const DIFF_PATH: &str = "mutants-diff.patch";

/// Where cargo-mutants writes its output.
pub const OUTPUT_DIR: &str = "mutants-run";

/// The outcome files of a `mutants.out` directory.
pub const OUTCOME_FILES: [&str; 4] = ["caught.txt", "missed.txt", "timeout.txt", "unviable.txt"];

const SECONDS_PER_WEEK: u64 = 604_800;

/// The shard jobs of one PR diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrShards {
    /// Shards the mutants are split into, round-robin.
    pub of: usize,
    /// The shards that run. All of them, or [`PR_MAX_SHARDS`] spread evenly
    /// over `0..of` when there are more: the run is then a sample.
    pub run: Vec<usize>,
    /// Mutants in the shards that do not run.
    pub skipped: usize,
}

/// Split `mutants` mutants into shards of at most [`PR_MUTANTS_PER_SHARD`],
/// and pick the ones to run.
#[must_use]
pub fn pr_shards(mutants: usize) -> PrShards {
    let of = mutants.div_ceil(PR_MUTANTS_PER_SHARD);
    let jobs = of.min(PR_MAX_SHARDS);
    let run: Vec<usize> = (0..jobs).map(|i| i * of / jobs).collect();
    // Round-robin: shard `i` gets the mutants `i`, `i + of`, `i + 2 * of`, ...
    let tested: usize = run.iter().map(|i| (mutants - i).div_ceil(of)).sum();
    PrShards {
        of,
        run,
        skipped: mutants - tested,
    }
}

/// The JSON matrix of `shards`, for example `[0,1,2]`.
#[must_use]
pub fn matrix(shards: &[usize]) -> String {
    let items: Vec<String> = shards.iter().map(ToString::to_string).collect();
    format!("[{}]", items.join(","))
}

/// The epoch week of `unix_seconds`. Weeks start on Thursday 00:00 UTC.
#[must_use]
pub const fn epoch_week(unix_seconds: u64) -> u64 {
    unix_seconds / SECONDS_PER_WEEK
}

/// The first shard of `week`. Consecutive weeks walk through every shard
/// every [`ROTATION_WEEKS`] weeks.
#[must_use]
pub const fn start_shard(week: u64) -> u64 {
    week % ROTATION_WEEKS
}

/// The shard job `idx` runs in the week that starts at `start`. The shards of
/// one week are [`ROTATION_WEEKS`] apart, so together they test every
/// `ROTATION_WEEKS`-th mutant of the list. Adjacent shards would test groups
/// of neighbors in a few files.
#[must_use]
pub const fn rotating_shard(start: u64, idx: u64) -> u64 {
    (start + idx * ROTATION_WEEKS) % TOTAL_SHARDS
}

/// True when a cargo-mutants exit code is a result: 0 all caught, 2 missed
/// mutants, 3 timeouts. Any other code is an infrastructure failure: usage
/// (1), baseline tests failing (4), diff problems (5, 6), internal (70).
/// See <https://mutants.rs/exit-codes.html>.
#[must_use]
pub const fn is_result_exit(code: i32) -> bool {
    matches!(code, 0 | 2 | 3)
}

/// The base branch of the PR: `$GITHUB_BASE_REF`, else `trunk`.
fn base_ref(explicit: Option<&str>) -> String {
    explicit
        .map(str::to_owned)
        .or_else(|| std::env::var("GITHUB_BASE_REF").ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "trunk".to_owned())
}

/// Write the PR diff to [`DIFF_PATH`]: a three-dot diff from the merge base,
/// so only the PR's own changes are mutated, not trunk's drift.
///
/// # Errors
///
/// Returns an error when git fails.
pub fn write_diff(root: &Path, base: Option<&str>) -> Result<u64> {
    let base = base_ref(base);
    sh::cmd("git")
        .args(["diff", &format!("origin/{base}...HEAD")])
        .dir(root)
        .stdout_file(root.join(DIFF_PATH))
        .echo()
        .run()?;
    let len = std::fs::metadata(root.join(DIFF_PATH))
        .with_context(|| format!("cannot stat {DIFF_PATH}"))?
        .len();
    println!("{DIFF_PATH}: {len} bytes");
    Ok(len)
}

/// Plan the PR shards: list the diff's mutants, size the matrix, and set the
/// `shards` (jobs to run), `of` (shards in all), `skipped` (mutants left out)
/// and `matrix` step outputs.
///
/// # Errors
///
/// Returns an error when git or cargo-mutants fails, or an output cannot be
/// written.
pub fn plan(root: &Path, base: Option<&str>) -> Result<usize> {
    let len = write_diff(root, base)?;
    let count = if len == 0 {
        0
    } else {
        // Listing parses the source only; it does not build.
        sh::cargo()
            .args([
                "mutants",
                "--list",
                "--features",
                FEATURES,
                "--in-diff",
                DIFF_PATH,
            ])
            .dir(root)
            .echo()
            .output_lines()?
            .iter()
            .filter(|l| !l.is_empty())
            .count()
    };
    let PrShards { of, run, skipped } = pr_shards(count);
    let shards = run.len();
    let mut plan = format!("{count} mutants in diff -> {shards} shard(s)");
    if skipped > 0 {
        gha::warning(&format!(
            "SAMPLED: {count} mutants are more than {shards} jobs can test in time. This run tests an even sample of {} and skips {skipped}.",
            count - skipped
        ));
        let _ = write!(
            plan,
            " of {of}. SAMPLED: {} tested, {skipped} skipped",
            count - skipped
        );
    }
    println!("{plan}");
    gha::set_output("shards", &shards.to_string())?;
    gha::set_output("of", &of.to_string())?;
    gha::set_output("skipped", &skipped.to_string())?;
    gha::set_output("matrix", &matrix(&run))?;
    gha::summary_only(&format!("## Mutation test plan\n\n{plan}"));
    Ok(shards)
}

/// Run cargo-mutants with `args` and map its exit code: a result code is
/// `Ok`, anything else an error.
fn run_mutants(root: &Path, args: &[String]) -> Result<i32> {
    let status = sh::cargo().args(args).dir(root).echo().status()?;
    let code = status.code().unwrap_or(-1);
    println!("cargo-mutants exit code: {code}");
    if !is_result_exit(code) {
        bail!("cargo-mutants infrastructure failure (exit {code})");
    }
    Ok(code)
}

/// The cargo-mutants arguments shared by both modes.
fn common_args(shard: u64, of: u64) -> Vec<String> {
    [
        "mutants",
        "-vV",
        "--features",
        FEATURES,
        "--test-tool",
        "nextest",
        "--sharding",
        "round-robin",
        "--shard",
        &format!("{shard}/{of}"),
        "--output",
        OUTPUT_DIR,
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect()
}

/// Make sure every outcome file exists under `out`, so a shard that drew no
/// mutants uploads an explicit empty result the gate can tell from a crash.
///
/// # Errors
///
/// Returns an error when a file cannot be created.
pub fn touch_outcomes(out: &Path) -> Result<()> {
    std::fs::create_dir_all(out).with_context(|| format!("cannot create {}", out.display()))?;
    for name in OUTCOME_FILES {
        let path = out.join(name);
        if !path.exists() {
            std::fs::write(&path, "")
                .with_context(|| format!("cannot create {}", path.display()))?;
        }
    }
    Ok(())
}

/// Run PR shard `index` of `of` over the diff. Missed mutants are a result
/// for the gate job, not a failure here.
///
/// # Errors
///
/// Returns an error for an infrastructure failure.
pub fn pr_shard(root: &Path, base: Option<&str>, index: u64, of: u64) -> Result<()> {
    write_diff(root, base)?;
    let mut args = common_args(index, of);
    args.insert(1, "--in-place".to_owned());
    args.extend(["--in-diff".to_owned(), DIFF_PATH.to_owned()]);
    run_mutants(root, &args)?;
    touch_outcomes(&root.join(OUTPUT_DIR).join("mutants.out"))
}

/// Compute this run's week and start shard and set them as step outputs.
/// The setup job computes them once so a re-run shard job after the week
/// boundary stays in the same window.
///
/// # Errors
///
/// Returns an error when the clock is before 1970 or an output cannot be
/// written.
pub fn weekly_setup() -> Result<(u64, u64)> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("system clock is before 1970")?
        .as_secs();
    let week = epoch_week(now);
    let start = start_shard(week);
    println!("Week {week} -> start shard {start} ({JOBS_PER_WEEK} jobs of {TOTAL_SHARDS} shards)");
    gha::set_output("week", &week.to_string())?;
    gha::set_output("start", &start.to_string())?;
    Ok((week, start))
}

/// The job-summary lines for one weekly shard.
#[must_use]
pub fn shard_summary(out: &Path, shard: u64, idx: u64) -> String {
    use std::fmt::Write as _;
    let mut text = format!("## Mutation sample shard {shard} of {TOTAL_SHARDS} (job {idx})\n");
    for name in OUTCOME_FILES {
        if let Ok(body) = std::fs::read_to_string(out.join(name)) {
            let stem = name.trim_end_matches(".txt");
            let _ = writeln!(text, "- {stem}: **{}**", body.lines().count());
        }
    }
    text
}

/// Run weekly job `idx` of the week that starts at shard `start`, then write its
/// summary whatever the outcome.
///
/// # Errors
///
/// Returns an error for an infrastructure failure.
pub fn weekly_shard(root: &Path, start: u64, idx: u64) -> Result<()> {
    let shard = rotating_shard(start, idx);
    println!("Start {start}, job {idx} -> shard {shard} of {TOTAL_SHARDS} (round-robin sharding)");
    let result = run_mutants(root, &common_args(shard, TOTAL_SHARDS));
    gha::summary_only(&shard_summary(
        &root.join(OUTPUT_DIR).join("mutants.out"),
        shard,
        idx,
    ));
    result.map(|_| ())
}

/// Check the plan and shard jobs both finished. A missing or failed shard
/// means part of the diff was never tested.
///
/// # Errors
///
/// Returns an error naming the job that did not succeed.
pub fn check_jobs(plan: &str, shards: &str, runs: &str) -> Result<()> {
    if plan != "success" {
        bail!("mutants plan job: {plan}");
    }
    if shards != "0" && runs != "success" {
        bail!("mutants shard jobs: {runs} (every shard must finish)");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
