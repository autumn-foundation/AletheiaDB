//! The mutation-score gate over cargo-mutants output.
//!
//! `gate` enforces the PR-diff threshold over one `mutants.out` directory or
//! the sum of a sharded run. `summarize` aggregates weekly shards into an
//! informational project-wide score. Both write a markdown report.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::OUTCOME_FILES;

/// GitHub drops a step summary over 1 MiB, so the missed list is capped and
/// points at the uploaded artifact for the rest.
pub const MAX_MISSED_LINES: usize = 200;

/// The file of a `mutants.out` directory that lists the mutants the run plans
/// to test. cargo-mutants writes it before it tests the first one.
pub const MUTANTS_LIST: &str = "mutants.json";

/// The gate configuration, `.github/mutants-gate.toml`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Config {
    /// Minimum score, in percent.
    pub threshold: f64,
    /// Below this many viable mutants the score is reported, never enforced.
    pub min_mutants: u64,
}

impl Config {
    /// Parse and validate the configuration text. `path` names it in errors.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed TOML, an unknown key (a typo must not
    /// silently disable the gate), or a missing or out-of-range value.
    pub fn parse(text: &str, path: &Path) -> Result<Self> {
        let shown = path.display();
        let table: toml::Table = text
            .parse()
            .with_context(|| format!("malformed gate config {shown}"))?;
        let mut unknown: Vec<&str> = table
            .keys()
            .map(String::as_str)
            .filter(|k| !matches!(*k, "threshold" | "min_mutants"))
            .collect();
        unknown.sort_unstable();
        if !unknown.is_empty() {
            bail!(
                "gate config {shown}: unknown key(s) {} (allowed: min_mutants, threshold); check for typos",
                unknown.join(", ")
            );
        }
        let threshold = match table.get("threshold") {
            Some(toml::Value::Float(f)) => *f,
            Some(toml::Value::Integer(i)) => {
                #[allow(clippy::cast_precision_loss)]
                let f = *i as f64;
                f
            }
            other => bail!("gate config {shown}: 'threshold' must be a number, got {other:?}"),
        };
        let min_mutants = match table.get("min_mutants") {
            Some(toml::Value::Integer(i)) => u64::try_from(*i).map_err(|_| {
                anyhow::anyhow!("gate config {shown}: 'min_mutants' must be >= 0, got {i}")
            })?,
            other => bail!("gate config {shown}: 'min_mutants' must be an integer, got {other:?}"),
        };
        if !(0.0..=100.0).contains(&threshold) {
            bail!("gate config {shown}: 'threshold' must be within [0, 100], got {threshold}");
        }
        Ok(Self {
            threshold,
            min_mutants,
        })
    }

    /// Read and validate the configuration at `path`.
    ///
    /// # Errors
    ///
    /// As [`Config::parse`], or when the file cannot be read.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read gate config {}", path.display()))?;
        Self::parse(&text, path)
    }
}

/// Outcome counts of one run, or of several summed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    /// Mutants a test caught.
    pub caught: u64,
    /// Mutants no test caught.
    pub missed: u64,
    /// Mutants that made the suite time out.
    pub timeout: u64,
    /// Mutants that did not compile.
    pub unviable: u64,
    /// The missed mutants, one description per line.
    pub missed_lines: Vec<String>,
}

impl Counts {
    /// Caught, timed out and missed: the score's denominator.
    #[must_use]
    pub const fn viable(&self) -> u64 {
        self.caught + self.timeout + self.missed
    }

    /// Caught and timed out: the score's numerator.
    #[must_use]
    pub const fn detected(&self) -> u64 {
        self.caught + self.timeout
    }

    /// The score in percent, for display only. Never compare it with the
    /// threshold: 29/50*100 is 57.99999999999999 and would fail a 58.0
    /// threshold it meets. Use [`Counts::meets`].
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn score(&self) -> Option<f64> {
        let viable = self.viable();
        (viable > 0).then(|| self.detected() as f64 / viable as f64 * 100.0)
    }

    /// Exact threshold test without division:
    /// `detected / viable * 100 >= threshold` is
    /// `detected * 100 >= threshold * viable`.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn meets(&self, threshold: f64) -> bool {
        (self.detected() * 100) as f64 >= threshold * self.viable() as f64
    }

    /// Every mutant with an outcome.
    #[must_use]
    pub const fn tested(&self) -> u64 {
        self.viable() + self.unviable
    }

    /// Add `other` into `self`.
    pub fn add(&mut self, other: Self) {
        self.caught += other.caught;
        self.missed += other.missed;
        self.timeout += other.timeout;
        self.unviable += other.unviable;
        self.missed_lines.extend(other.missed_lines);
    }
}

fn read_lines(path: &Path) -> Result<Vec<String>> {
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_owned)
        .collect())
}

fn has_outcomes(dir: &Path) -> bool {
    dir.is_dir() && OUTCOME_FILES.iter().any(|n| dir.join(n).is_file())
}

/// Read the counts of one `mutants.out` directory. A missing outcome file is
/// zero, as long as the directory holds at least one of the four.
///
/// # Errors
///
/// Returns an error when the directory is missing, holds no outcome file, or
/// a file cannot be read.
pub fn read_counts(dir: &Path) -> Result<Counts> {
    if !dir.is_dir() {
        bail!("mutants output directory not found: {}", dir.display());
    }
    if !has_outcomes(dir) {
        bail!(
            "{} exists but contains none of {}; the cargo-mutants run did not produce usable output",
            dir.display(),
            OUTCOME_FILES.join(", ")
        );
    }
    let lines = |name: &str| -> Result<Vec<String>> {
        let p = dir.join(name);
        if p.is_file() {
            read_lines(&p)
        } else {
            Ok(Vec::new())
        }
    };
    let count = |name: &str| -> Result<u64> { Ok(lines(name)?.len() as u64) };
    let missed_lines = lines("missed.txt")?;
    Ok(Counts {
        caught: count("caught.txt")?,
        missed: missed_lines.len() as u64,
        timeout: count("timeout.txt")?,
        unviable: count("unviable.txt")?,
        missed_lines,
    })
}

/// How many mutants the run in `dir` planned to test. `None` when its
/// [`MUTANTS_LIST`] is missing or is not a list.
fn planned_mutants(dir: &Path) -> Option<u64> {
    let bytes = std::fs::read(dir.join(MUTANTS_LIST)).ok()?;
    let list: Vec<serde_json::Value> = serde_json::from_slice(&bytes).ok()?;
    Some(list.len() as u64)
}

/// Shard artifacts under `dir`: `(found, skipped)`. `found` maps each
/// artifact's name to its outcome directory (the artifact root or a nested
/// `mutants.out/`). `skipped` names artifacts with no outcome files, which a
/// caller must report, never drop.
///
/// When the download pattern matches one artifact, download-artifact
/// extracts it straight into `dir`. Outcome files at `dir` itself are then
/// that one artifact, and its subdirectories are cargo-mutants' `log/` and
/// `diff/`, not shards.
///
/// # Errors
///
/// Returns an error when `dir` is missing or holds no usable artifact.
pub fn find_shard_outputs(dir: &Path) -> Result<(BTreeMap<String, PathBuf>, Vec<String>)> {
    if !dir.is_dir() {
        bail!("shards directory not found: {}", dir.display());
    }
    let name = dir.file_name().map_or_else(
        || dir.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    for candidate in [dir.to_path_buf(), dir.join("mutants.out")] {
        if has_outcomes(&candidate) {
            return Ok((BTreeMap::from([(name, candidate)]), Vec::new()));
        }
    }
    let mut subdirs: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("cannot list {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    subdirs.sort();
    let mut found = BTreeMap::new();
    let mut skipped = Vec::new();
    for sub in subdirs {
        let sub_name = sub
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        match [sub.clone(), sub.join("mutants.out")]
            .into_iter()
            .find(|c| has_outcomes(c))
        {
            Some(out) => {
                found.insert(sub_name, out);
            }
            None => skipped.push(sub_name),
        }
    }
    if found.is_empty() {
        bail!(
            "no shard artifacts with mutants output found under {}",
            dir.display()
        );
    }
    Ok((found, skipped))
}

/// Sum every PR shard. Each expected shard must hold usable output: a
/// missing or empty shard means part of the diff was never tested.
///
/// # Errors
///
/// Returns an error for a skipped shard, a shard count other than
/// `expected`, or an unreadable shard.
pub fn read_shard_counts(dir: &Path, expected: Option<usize>) -> Result<Counts> {
    let (found, skipped) = find_shard_outputs(dir)?;
    if !skipped.is_empty() {
        bail!(
            "shard artifacts without mutants output: {}",
            skipped.join(", ")
        );
    }
    if let Some(expected) = expected
        && found.len() != expected
    {
        let names: Vec<&str> = found.keys().map(String::as_str).collect();
        bail!(
            "found {} shard artifacts, expected {expected}: {}",
            found.len(),
            names.join(", ")
        );
    }
    let mut total = Counts::default();
    for out in found.values() {
        total.add(read_counts(out)?);
    }
    Ok(total)
}

/// A score for display. Within 0.05 of the threshold it gets two decimals,
/// so a message never reads "58.0% < 58.0%".
#[must_use]
pub fn fmt_score(score: Option<f64>, threshold: Option<f64>) -> String {
    match score {
        None => "n/a".to_owned(),
        Some(s) if threshold.is_some_and(|t| (s - t).abs() < 0.05) => format!("{s:.2}%"),
        Some(s) => format!("{s:.1}%"),
    }
}

/// The threshold for display, with the same precision rule as [`fmt_score`].
#[must_use]
pub fn fmt_threshold(threshold: f64, score: Option<f64>) -> String {
    if score.is_some_and(|s| (s - threshold).abs() < 0.05) {
        format!("{threshold:.2}%")
    } else {
        format!("{threshold:.1}%")
    }
}

/// The collapsible missed-mutant list, capped at [`MAX_MISSED_LINES`].
#[must_use]
pub fn missed_details(missed: &[String]) -> String {
    if missed.is_empty() {
        return String::new();
    }
    let shown = &missed[..missed.len().min(MAX_MISSED_LINES)];
    let mut body = shown.join("\n");
    let hidden = missed.len() - shown.len();
    if hidden > 0 {
        let _ = write!(body, "\n… and {hidden} more — see the mutants artifact");
    }
    format!(
        "\n<details><summary>Missed mutants ({})</summary>\n\n```\n{body}\n```\n</details>\n",
        missed.len()
    )
}

/// A gate verdict and its report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// True when the gate passes.
    pub pass: bool,
    /// The markdown report.
    pub markdown: String,
}

/// Judge `counts` against `config`.
#[must_use]
pub fn judge(counts: &Counts, config: Config) -> Verdict {
    let score = counts.score();
    let score_s = fmt_score(score, Some(config.threshold));
    let threshold_s = fmt_threshold(config.threshold, score);
    let viable = counts.viable();
    let (pass, reason) = if viable == 0 {
        (true, "no mutants in diff".to_owned())
    } else if viable < config.min_mutants {
        (
            true,
            format!(
                "only {viable} viable mutants (< min_mutants = {}); sample too small to enforce — reported for information only",
                config.min_mutants
            ),
        )
    } else if counts.meets(config.threshold) {
        (true, format!("score {score_s} >= threshold {threshold_s}"))
    } else {
        (false, format!("score {score_s} < threshold {threshold_s}"))
    };
    let verdict = if pass { "PASS" } else { "FAIL" };
    let markdown = format!(
        "## Mutation-score gate: {verdict}\n\n{reason}\n\n| Metric | Value |\n|---|---|\n\
         | Caught | {} |\n| Timeout (counted as caught) | {} |\n| Missed | {} |\n\
         | Unviable (excluded) | {} |\n| Viable total | {viable} |\n| Score | {score_s} |\n\
         | Threshold | {threshold_s} |\n| min_mutants floor | {} |\n{}",
        counts.caught,
        counts.timeout,
        counts.missed,
        counts.unviable,
        config.min_mutants,
        missed_details(&counts.missed_lines)
    );
    Verdict { pass, markdown }
}

impl Verdict {
    /// Say in the report that the run was a sample that left `skipped` mutants
    /// out. No change when it left none out.
    #[must_use]
    pub fn with_skipped(mut self, skipped: u64) -> Self {
        if skipped > 0 {
            let _ = write!(
                self.markdown,
                "\n**Sampled:** the diff has more mutants than the jobs can test in time. \
                 This score is from an even sample; {skipped} mutants were not tested.\n"
            );
        }
        self
    }
}

/// What the gate reads.
#[derive(Debug, Clone)]
pub enum Input {
    /// One `mutants.out` directory. With `allow_missing`, an absent path is
    /// "no mutants in diff"; a file where the directory should be is still
    /// an error.
    Single {
        /// The directory.
        dir: PathBuf,
        /// Treat an absent directory as an empty diff.
        allow_missing: bool,
    },
    /// The downloaded shard artifacts of a sharded run.
    Shards {
        /// The directory holding one subdirectory per artifact.
        dir: PathBuf,
        /// The exact number of artifacts that must be there.
        expected: Option<usize>,
    },
}

/// Run the gate over `input`.
///
/// # Errors
///
/// Returns an error for an infrastructure problem: missing or unusable
/// output, or a missing shard. A failing score is a [`Verdict`], not an
/// error.
pub fn gate(input: &Input, config: Config) -> Result<Verdict> {
    match input {
        Input::Single { dir, allow_missing } => {
            if *allow_missing && !dir.exists() {
                return Ok(Verdict {
                    pass: true,
                    markdown: "## Mutation-score gate: PASS\n\nNo mutants output directory was produced — no mutants in diff.\n".to_owned(),
                });
            }
            Ok(judge(&read_counts(dir)?, config))
        }
        Input::Shards { dir, expected } => Ok(judge(&read_shard_counts(dir, *expected)?, config)),
    }
}

/// The weekly aggregate: its report and its `score.json`.
#[derive(Debug, Clone)]
pub struct Summary {
    /// The markdown report.
    pub markdown: String,
    /// `score.json`.
    pub score_json: serde_json::Value,
    /// Every missed mutant, for `combined-missed.txt`.
    pub missed: Vec<String>,
}

/// Aggregate the weekly shard artifacts under `dir`. Fewer usable shards
/// than `expected`, a skipped one, or one that stopped before it tested its
/// whole list, marks the result partial.
///
/// # Errors
///
/// Returns an error when `dir` holds no usable shard or one cannot be read.
pub fn summarize(
    dir: &Path,
    config: Config,
    week: Option<u64>,
    expected: Option<usize>,
) -> Result<Summary> {
    let (found, skipped) = find_shard_outputs(dir)?;
    let mut total = Counts::default();
    let mut rows = Vec::new();
    let mut unfinished = Vec::new();
    let mut unfinished_notes = Vec::new();
    for (name, out) in &found {
        let c = read_counts(out)?;
        let planned = planned_mutants(out);
        if planned.is_none_or(|p| c.tested() < p) {
            let of = planned.map_or_else(|| "unknown".to_owned(), |p| p.to_string());
            unfinished_notes.push(format!("{name} ({} of {of} mutants tested)", c.tested()));
            unfinished.push(name);
        }
        rows.push(format!(
            "| {name} | {} | {} | {} | {} | {} |",
            c.caught,
            c.timeout,
            c.missed,
            c.unviable,
            fmt_score(c.score(), None)
        ));
        total.add(c);
    }
    let score = total.score();
    let partial =
        !skipped.is_empty() || !unfinished.is_empty() || expected.is_some_and(|e| found.len() < e);
    let score_json = serde_json::json!({
        "week": week,
        "shards": found.len(),
        "expected_shards": expected,
        "partial": partial,
        "skipped_shards": skipped,
        "unfinished_shards": unfinished,
        "caught": total.caught,
        "timeout": total.timeout,
        "missed": total.missed,
        "unviable": total.unviable,
        "viable": total.viable(),
        "score": score.map(|s| (s * 100.0).round() / 100.0),
        "threshold": config.threshold,
    });
    let threshold = config.threshold;
    let comparison = score.map_or_else(
        || "no viable mutants in this sample".to_owned(),
        |s| {
            format!(
                "{} vs PR-gate threshold {} {}",
                fmt_score(Some(s), Some(threshold)),
                fmt_threshold(threshold, Some(s)),
                if total.meets(threshold) {
                    "(at or above)"
                } else {
                    "(below — informational, does not fail this run)"
                }
            )
        },
    );
    let week_label = week.map_or_else(|| "week unknown".to_owned(), |w| format!("week {w}"));
    let mut md = format!("## Weekly mutation score (rotating sample, {week_label})\n\n");
    if partial {
        let of = expected.map_or_else(String::new, |e| format!(" of {e} expected"));
        let _ = writeln!(
            md,
            "> **:warning: PARTIAL result** — {}{of} shard artifacts held usable output and {} finished; the score below covers part of the sample and must not be treated as the weekly estimate.",
            found.len(),
            found.len() - unfinished.len()
        );
    }
    if !skipped.is_empty() {
        let _ = writeln!(
            md,
            "> Skipped shard artifacts with no outcome files: {}",
            skipped.join(", ")
        );
    }
    if !unfinished_notes.is_empty() {
        let _ = writeln!(
            md,
            "> Unfinished shards: {}. If they ran out of time, raise `TOTAL_SHARDS` in `crates/xtask/src/mutants.rs`.",
            unfinished_notes.join(", ")
        );
    }
    if partial {
        md.push('\n');
    }
    let total_score = fmt_score(score, Some(threshold));
    let _ = write!(
        md,
        "Combined score across {} shard(s): **{total_score}** — {comparison}\n\n\
         | Shard | Caught | Timeout | Missed | Unviable | Score |\n|---|---|---|---|---|---|\n{}\n\
         | **Total** | {} | {} | {} | {} | {total_score} |\n{}",
        found.len(),
        rows.join("\n"),
        total.caught,
        total.timeout,
        total.missed,
        total.unviable,
        missed_details(&total.missed_lines)
    );
    Ok(Summary {
        markdown: md,
        score_json,
        missed: total.missed_lines,
    })
}

/// Write `score.json` and `combined-missed.txt` into `dir`.
///
/// # Errors
///
/// Returns an error when a file cannot be written.
pub fn write_summary_files(dir: &Path, summary: &Summary) -> Result<()> {
    let json = serde_json::to_string_pretty(&summary.score_json)?;
    smop::fs::write_string(dir.join("score.json"), format!("{json}\n"))?;
    let missed: String = summary.missed.iter().map(|l| format!("{l}\n")).collect();
    smop::fs::write_string(dir.join("combined-missed.txt"), missed)?;
    Ok(())
}

#[cfg(test)]
mod tests;
