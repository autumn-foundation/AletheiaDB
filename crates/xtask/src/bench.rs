//! Benchmark runs: Criterion suites, the provenance write gate, the MCP
//! round-trip latency harness, the LDBC-style harness, and the GitHub Pages
//! bundle.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use smop::sh::{self, CommandBuilder};

use crate::gha;

/// Features of every Criterion run. `embeddings-onnx` is left out: ort-sys
/// needs a native ONNX Runtime the runners do not have, and no benchmark
/// uses it.
pub const FEATURES: &str = "config-toml,observability,semantic-search,embeddings";

/// Every Criterion bench, run weekly and on demand.
pub const ALL_BENCHES: &[&str] = &[
    "checkpoints",
    "current_state",
    "durability_modes",
    "aletheiadb",
    "hnsw_index",
    "performance_targets",
    "temporal_query",
    "temporal_vector",
    "transactions",
    "vector_similarity",
    "provenance_write_throughput",
];

/// The bench a push or PR runs: key performance targets, fast.
pub const PR_BENCHES: &[&str] = &["performance_targets"];

/// The benches the self-hosted rig runs.
pub const CURATED_BENCHES: &[&str] = &[
    "performance_targets",
    "current_state",
    "temporal_query",
    "vector_similarity",
    "checkpoints",
];

/// Short Criterion timing for shared CI runners.
const QUICK_TIMING: [(&str, &str); 3] = [
    ("BENCH_SAMPLE_SIZE", "10"),
    ("BENCH_MEASUREMENT_TIME", "1"),
    ("BENCH_WARMUP_TIME", "1"),
];

/// The `cargo bench` arguments for `benches`.
#[must_use]
pub fn bench_args(benches: &[&str]) -> Vec<String> {
    let mut args = vec![
        "bench".to_owned(),
        "--features".to_owned(),
        FEATURES.to_owned(),
    ];
    for b in benches {
        args.push("--bench".to_owned());
        args.push((*b).to_owned());
    }
    args
}

fn with_env(mut cmd: CommandBuilder, env: &[(&str, &str)]) -> CommandBuilder {
    for (k, v) in env {
        cmd = cmd.env(k, v);
    }
    cmd
}

/// Count the `estimates.json` files under `dir`.
#[must_use]
pub fn count_estimates(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .map(|p| {
            if p.is_dir() {
                count_estimates(&p)
            } else {
                usize::from(p.file_name().is_some_and(|n| n == "estimates.json"))
            }
        })
        .sum()
}

/// Check Criterion wrote results under `dir`.
///
/// # Errors
///
/// Returns an error when the directory is missing or holds no estimates.
pub fn verify_criterion(dir: &Path) -> Result<usize> {
    if !dir.is_dir() {
        bail!(
            "{} not found after running benchmarks; check output.txt",
            dir.display()
        );
    }
    let count = count_estimates(dir);
    println!("Found {count} benchmark results in {}", dir.display());
    if count == 0 {
        bail!(
            "no benchmark results (estimates.json) in {}; check output.txt",
            dir.display()
        );
    }
    Ok(count)
}

/// Run the Criterion suites with quick timing, teeing to `output.txt`, and
/// check they wrote results. Suite `all` runs every bench, `pr` only the
/// key performance targets.
///
/// # Errors
///
/// Returns an error for an unknown suite, or when a bench fails or wrote
/// nothing.
pub fn criterion(root: &Path, suite: &str) -> Result<()> {
    let benches = suite_benches(suite)?;
    println!("Running the {suite} suite: {}", benches.join(", "));
    with_env(sh::cargo().args(bench_args(benches)), &QUICK_TIMING)
        .dir(root)
        .stderr_to_stdout()
        .log_stdout(root.join("output.txt"))
        .echo()
        .run()?;
    verify_criterion(&root.join("target/criterion")).map(|_| ())
}

/// The benches of `suite`.
///
/// # Errors
///
/// Returns an error for an unknown suite.
pub fn suite_benches(suite: &str) -> Result<&'static [&'static str]> {
    match suite {
        "all" => Ok(ALL_BENCHES),
        "pr" => Ok(PR_BENCHES),
        other => bail!("unknown bench suite `{other}` (all or pr)"),
    }
}

/// Run the curated benches for the self-hosted rig at full timing.
///
/// # Errors
///
/// Returns an error when a bench fails.
pub fn curated(root: &Path) -> Result<()> {
    sh::cargo()
        .args(bench_args(CURATED_BENCHES))
        .dir(root)
        .stderr_to_stdout()
        .log_stdout(root.join("criterion_output.txt"))
        .echo()
        .run()
}

/// The provenance write-throughput run (Issue #3383). `gate` runs the
/// self-gate, which fails on a same-run ratio regression or a slow
/// recovery; otherwise it is a reduced-scale smoke that only reports.
///
/// # Errors
///
/// Returns an error when the bench (or, with `gate`, the gate) fails.
pub fn provenance(root: &Path, gate: bool) -> Result<()> {
    let mut env: Vec<(&str, &str)> =
        vec![("PROV_BENCH_JSON_OUT", "provenance_write_throughput.json")];
    let log = if gate {
        env.push(("PROV_BENCH_GATE", "1"));
        "prov-write-gate.txt"
    } else {
        env.push(("PROV_BENCH_WRITES", "5000"));
        env.extend(QUICK_TIMING);
        "prov-write-smoke.txt"
    };
    with_env(
        sh::cargo().args(bench_args(&["provenance_write_throughput"])),
        &env,
    )
    .dir(root)
    .stderr_to_stdout()
    .log_stdout(root.join(log))
    .echo()
    .run()
}

/// The MCP round-trip latency environment for `scale` (Issue #3361).
///
/// `nightly` enforces the absolute p99 < 5 ms ceiling (exit 3) and the
/// p50 <= 2x committed-baseline gate (exit 4). `smoke` reports only; the
/// registry-completeness check (exit 2) is always enforced.
///
/// # Errors
///
/// Returns an error for an unknown scale.
pub fn mcp_env(scale: &str) -> Result<Vec<(&'static str, &'static str)>> {
    let mut env = vec![("MCP_BENCH_JSON", "mcp_round_trip_results.json")];
    match scale {
        "nightly" => env.extend([
            ("MCP_BENCH_SCALE", "nightly"),
            ("MCP_BENCH_SAMPLE_SIZE", "1000"),
            ("MCP_BENCH_WARMUP", "50"),
            ("MCP_BENCH_ENFORCE_LATENCY", "1"),
            ("MCP_BENCH_ENFORCE_RELATIVE", "1"),
            (
                "MCP_BENCH_BASELINE",
                "benchmarks/baselines/mcp_round_trip_baseline.json",
            ),
        ]),
        "smoke" => env.extend([
            ("MCP_BENCH_SCALE", "smoke"),
            ("MCP_BENCH_SAMPLE_SIZE", "100"),
            ("MCP_BENCH_WARMUP", "15"),
            ("MCP_BENCH_ENFORCE_LATENCY", "0"),
        ]),
        other => bail!("unknown MCP bench scale `{other}` (nightly or smoke)"),
    }
    Ok(env)
}

/// Run the MCP round-trip harness at `scale`.
///
/// # Errors
///
/// As [`mcp_env`], or when the harness or one of its gates fails.
pub fn mcp(root: &Path, scale: &str) -> Result<()> {
    with_env(
        sh::cargo().args([
            "bench",
            "--bench",
            "mcp_round_trip",
            "--features",
            "mcp-server,config-toml",
        ]),
        &mcp_env(scale)?,
    )
    .dir(root)
    .echo()
    .run()
}

/// Options of an LDBC-style run.
#[derive(Debug, Clone, Default)]
pub struct Ldbc {
    /// `smoke`, `sf0.1`, ...
    pub scale: String,
    /// Measured iterations per operation.
    pub iterations: u32,
    /// Warmup iterations per operation.
    pub warmup: u32,
    /// Results file.
    pub out: String,
    /// Vector count override.
    pub vector_count: Option<String>,
    /// Vector dimension override.
    pub vector_dim: Option<String>,
    /// LDBC datagen output to load instead of the synthetic graph.
    pub datagen_dir: Option<String>,
    /// Compare against this baseline and fail on a regression.
    pub gate_baseline: Option<String>,
}

impl Ldbc {
    /// The `ldbc-bench` arguments.
    #[must_use]
    pub fn args(&self) -> Vec<String> {
        let mut args = vec![
            "run".to_owned(),
            "-p".to_owned(),
            "aletheia-bench-ldbc".to_owned(),
            "--release".to_owned(),
            "--bin".to_owned(),
            "ldbc-bench".to_owned(),
            "--".to_owned(),
            "--scale".to_owned(),
            self.scale.clone(),
            "--iterations".to_owned(),
            self.iterations.to_string(),
            "--warmup".to_owned(),
            self.warmup.to_string(),
            "--out".to_owned(),
            self.out.clone(),
        ];
        let optional = [
            ("--vector-count", &self.vector_count),
            ("--vector-dim", &self.vector_dim),
            ("--datagen-dir", &self.datagen_dir),
        ];
        for (flag, value) in optional {
            if let Some(v) = value.as_ref().filter(|v| !v.is_empty()) {
                args.push(flag.to_owned());
                args.push(v.clone());
            }
        }
        if let Some(baseline) = &self.gate_baseline {
            args.push("--check-gate".to_owned());
            args.push("--baseline".to_owned());
            args.push(baseline.clone());
        }
        args
    }
}

/// Run the LDBC-style harness and set the `out` step output.
///
/// # Errors
///
/// Returns an error when the harness (or its gate) fails.
pub fn ldbc(root: &Path, opts: &Ldbc) -> Result<()> {
    gha::set_output("out", &opts.out)?;
    sh::cargo().args(opts.args()).dir(root).echo().run()
}

fn field<'v>(v: &'v Value, key: &str) -> &'v Value {
    v.get(key).unwrap_or(&Value::Null)
}

fn shown(v: &Value) -> String {
    match v {
        Value::Null => "?".to_owned(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn stat(v: &Value, key: &str) -> f64 {
    field(v, key).as_f64().unwrap_or(0.0)
}

/// The job-summary markdown of an LDBC results document.
#[must_use]
pub fn ldbc_summary(results: &Value) -> String {
    let cfg = field(results, "config");
    let hw = field(results, "hardware");
    let mut md = format!(
        "## LDBC-style results — {} (source: {})\n\n",
        shown(field(cfg, "scale")),
        shown(field(cfg, "source"))
    );
    let _ = writeln!(
        md,
        "- nodes: {}, edges: {}, vectors: {} (dim {})",
        shown(field(cfg, "node_count")),
        shown(field(cfg, "edge_count")),
        shown(field(cfg, "vector_count")),
        shown(field(cfg, "vector_dim"))
    );
    let _ = writeln!(
        md,
        "- iterations: {}, warmup: {}",
        shown(field(cfg, "iterations")),
        shown(field(cfg, "warmup"))
    );
    let cpu = field(hw, "cpu_model")
        .as_str()
        .filter(|s| !s.is_empty())
        .map_or_else(String::new, |m| format!(", {m}"));
    let _ = writeln!(
        md,
        "- hardware: {} {}, {} logical CPUs{cpu}\n",
        shown(field(hw, "arch")),
        shown(field(hw, "os")),
        shown(field(hw, "logical_cpus"))
    );
    let _ = writeln!(
        md,
        "{}\n",
        field(results, "disclaimer").as_str().unwrap_or_default()
    );
    md.push_str("| key | description | p50 (µs) | p95 (µs) | p99 (µs) | vectors |\n");
    md.push_str("|-----|-------------|---------:|---------:|---------:|--------:|\n");
    let vectors = match field(cfg, "vector_count") {
        Value::Null => String::new(),
        v => shown(v),
    };
    if let Some(ops) = field(results, "operations").as_array() {
        for op in ops {
            let s = field(op, "stats");
            let _ = writeln!(
                md,
                "| {} | {} | {:.2} | {:.2} | {:.2} | {vectors} |",
                field(op, "key").as_str().unwrap_or_default(),
                field(op, "description").as_str().unwrap_or_default(),
                stat(s, "p50_us"),
                stat(s, "p95_us"),
                stat(s, "p99_us"),
            );
        }
    }
    md
}

/// Append the summary of the results file at `path` to the job summary. A
/// missing or unreadable file is reported in the summary, never an error.
pub fn summarize_ldbc(path: &Path) {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => {
            gha::summary(&format!("No results file ({}) produced.", path.display()));
            return;
        }
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(v) => gha::summary(&ldbc_summary(&v)),
        Err(e) => gha::summary(&format!("Could not parse results file for summary: {e}")),
    }
}

/// Run the Docker-based incumbent comparison
/// (`crates/aletheia-bench-ldbc/incumbents/run_all.sh`).
///
/// # Errors
///
/// Returns an error when the script fails.
pub fn incumbents(
    root: &Path,
    iterations: u32,
    warmup: u32,
    datagen_dir: Option<&str>,
) -> Result<()> {
    let mut cmd = sh::cmd("bash").arg("./run_all.sh").args([
        "--iterations",
        &iterations.to_string(),
        "--warmup",
        &warmup.to_string(),
    ]);
    if let Some(dir) = datagen_dir.filter(|d| !d.is_empty()) {
        cmd = cmd.args(["--datagen-dir", dir]);
    }
    cmd.dir(root.join("crates/aletheia-bench-ldbc/incumbents"))
        .echo()
        .run()
}

/// Run the Criterion report generator (`scripts/generate_benchmark_tables.py`)
/// with `args`.
///
/// # Errors
///
/// Returns an error when Python or the script fails.
pub fn tables(root: &Path, args: &[String]) -> Result<()> {
    sh::cmd("python3")
        .arg("scripts/generate_benchmark_tables.py")
        .args(args)
        .dir(root)
        .echo()
        .run()
}

/// The HTML tables (`benchmark-results/`) and the PR summary
/// (`benchmark-summary.md`, compared with the published history when
/// `gh-pages-history/dev/bench/data.js` exists), which is also appended to
/// the job summary.
///
/// # Errors
///
/// Returns an error when the generator fails or the summary cannot be read.
pub fn report(root: &Path) -> Result<()> {
    let args = |v: &[&str]| -> Vec<String> { v.iter().map(|s| (*s).to_owned()).collect() };
    tables(
        root,
        &args(&[
            "--input",
            "target/criterion",
            "--output",
            "benchmark-results",
            "--format",
            "html",
        ]),
    )?;
    let mut pr = args(&[
        "--input",
        "target/criterion",
        "--output",
        "benchmark-summary.md",
        "--format",
        "pr-comment",
    ]);
    let history = "gh-pages-history/dev/bench/data.js";
    if root.join(history).is_file() {
        pr.extend(args(&["--history", history]));
    }
    tables(root, &pr)?;
    gha::summary_only(&smop::fs::read_string(root.join("benchmark-summary.md"))?);
    Ok(())
}

/// Build the GitHub Pages tree in `gh-pages/`: everything already published
/// (`gh-pages-existing/`, minus `.git`), the benchmark-action history
/// (`dev/bench`), the HTML tables (`benchmark-results`) and Criterion's own
/// report.
///
/// # Errors
///
/// Returns an error when a copy fails.
pub fn pages(root: &Path) -> Result<()> {
    let out = root.join("gh-pages");
    smop::fs::create_dir_all(&out)?;
    let existing = root.join("gh-pages-existing");
    if existing.is_dir() {
        println!("Copying existing gh-pages content...");
        copy_tree(&existing, &out, &[".git"])?;
    }
    let history = root.join("dev/bench");
    if history.is_dir() {
        println!("Copying benchmark-action generated data...");
        copy_tree(&history, &out.join("dev/bench"), &[])?;
    }
    println!("Copying benchmark HTML tables...");
    let tables = root.join("benchmark-results");
    if !tables.is_dir() {
        bail!("benchmark-results/ is missing; run `cargo xtask bench tables` first");
    }
    copy_tree(&tables, &out.join("benchmarks"), &[])?;
    let report = root.join("target/criterion/report");
    if report.is_dir() {
        println!("Copying Criterion HTML reports...");
        copy_tree(&report, &out.join("benchmarks/criterion"), &[])?;
    } else {
        gha::warning("No Criterion report found at target/criterion/report");
    }
    println!("GitHub Pages content prepared in {}", out.display());
    Ok(())
}

/// Copy the contents of `from` into `to`, merging with what is there and
/// leaving out top-level entries named in `exclude`.
///
/// # Errors
///
/// Returns an error when a directory cannot be read or a file copied.
pub fn copy_tree(from: &Path, to: &Path, exclude: &[&str]) -> Result<()> {
    smop::fs::create_dir_all(to)?;
    for entry in
        std::fs::read_dir(from).with_context(|| format!("cannot list {}", from.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        if exclude.iter().any(|x| name == **x) {
            continue;
        }
        let src = entry.path();
        let dst = to.join(&name);
        if src.is_dir() {
            copy_tree(&src, &dst, &[])?;
        } else {
            std::fs::copy(&src, &dst)
                .with_context(|| format!("cannot copy {} to {}", src.display(), dst.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
