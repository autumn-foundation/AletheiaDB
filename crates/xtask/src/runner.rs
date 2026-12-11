//! Run a lane's steps and report how each ended.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use smop::sh::{self, CommandBuilder};

use crate::gha::{self, Style};
use crate::lanes::{Lane, Program, Step};

/// Which steps of a lane to run.
#[derive(Debug, Default, Clone)]
pub struct Selection {
    /// Run only these step ids. Empty means every step.
    pub only: Vec<String>,
    /// Never run these step ids.
    pub skip: Vec<String>,
}

impl Selection {
    /// The steps of `lane` this selection keeps, in lane order.
    ///
    /// # Errors
    ///
    /// Returns an error when an id does not name a step of the lane: a typo
    /// must never turn into a silent no-op.
    pub fn steps<'l>(&self, lane: &'l Lane) -> Result<Vec<&'l Step>> {
        for id in self.only.iter().chain(&self.skip) {
            if !lane.steps.iter().any(|s| s.id == id) {
                let known: Vec<&str> = lane.steps.iter().map(|s| s.id).collect();
                bail!(
                    "lane `{}` has no step `{id}`; its steps are: {}",
                    lane.name,
                    known.join(", ")
                );
            }
        }
        Ok(lane
            .steps
            .iter()
            .filter(|s| self.only.is_empty() || self.only.iter().any(|o| o == s.id))
            .filter(|s| !self.skip.iter().any(|k| k == s.id))
            .collect())
    }
}

/// How one step ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Exited 0.
    Passed,
    /// Failed, and the step may fail without failing the lane.
    Tolerated(String),
    /// Failed.
    Failed(String),
    /// Not run: an earlier step failed and the lane stops at the first failure.
    NotRun,
}

/// One row of a [`Report`].
#[derive(Debug, Clone)]
pub struct Row {
    /// Step id.
    pub id: &'static str,
    /// Step title.
    pub title: String,
    /// How it ended.
    pub outcome: Outcome,
    /// How long it took.
    pub took: Duration,
}

/// The result of a lane run.
#[derive(Debug, Default)]
pub struct Report {
    /// One row per selected step, in order.
    pub rows: Vec<Row>,
}

impl Report {
    /// True when no step failed. A tolerated failure does not count.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.rows
            .iter()
            .all(|r| matches!(r.outcome, Outcome::Passed | Outcome::Tolerated(_)))
    }

    /// The summary table, as GitHub-flavoured markdown.
    #[must_use]
    pub fn markdown(&self, lane: &str) -> String {
        use std::fmt::Write as _;
        let mut out = format!(
            "### `cargo xtask ci {lane}`\n\n| Step | Result | Time |\n| --- | --- | --- |\n"
        );
        for row in &self.rows {
            let result = match &row.outcome {
                Outcome::Passed => "passed".to_owned(),
                Outcome::Tolerated(why) => format!("failed (informational): {why}"),
                Outcome::Failed(why) => format!("**failed**: {why}"),
                Outcome::NotRun => "not run".to_owned(),
            };
            let _ = writeln!(
                out,
                "| `{}` {} | {result} | {:.1}s |",
                row.id,
                row.title,
                row.took.as_secs_f64()
            );
        }
        out
    }
}

/// The command builder for `step`, run from `root`.
///
/// # Errors
///
/// Returns an error when the path of this executable cannot be found, for an
/// xtask step.
pub fn command(root: &Path, step: &Step) -> Result<CommandBuilder> {
    let mut cmd = match step.program {
        // `$CARGO` names one toolchain's cargo, which rejects `+toolchain`;
        // the rustup proxy on PATH accepts it.
        Program::Cargo if step.args.first().is_some_and(|a| a.starts_with('+')) => sh::cmd("cargo"),
        Program::Cargo => sh::cargo(),
        Program::Xtask => sh::cmd(std::env::current_exe()?),
    };
    cmd = cmd.args(&step.args).dir(root);
    for (key, value) in &step.env {
        cmd = cmd.env(key, value);
    }
    if let Some(log) = step.log {
        cmd = cmd.stderr_to_stdout().log_stdout(root.join(log));
    }
    Ok(cmd)
}

fn execute(root: &Path, step: &Step) -> Option<String> {
    let status = command(root, step).and_then(CommandBuilder::status);
    match status {
        Ok(status) if status.success() => None,
        Ok(status) => Some(status.code().map_or_else(
            || "killed by a signal".to_owned(),
            |code| format!("exit code {code}"),
        )),
        Err(err) => Some(format!("{err:#}")),
    }
}

/// Run the selected steps of `lane` from `root`, logging to `log`.
///
/// With `dry_run`, print the command lines and run nothing.
///
/// # Errors
///
/// Returns an error for an invalid selection or a failed write to `log`. A
/// failed step is recorded in the [`Report`], not returned.
pub fn run(
    root: &Path,
    lane: &Lane,
    selection: &Selection,
    dry_run: bool,
    style: Style,
    log: &mut impl Write,
) -> Result<Report> {
    run_with(root, lane, selection, dry_run, style, log, execute)
}

/// [`run`] with the step executor passed in, so tests need no processes.
///
/// # Errors
///
/// As [`run`].
pub fn run_with(
    root: &Path,
    lane: &Lane,
    selection: &Selection,
    dry_run: bool,
    style: Style,
    log: &mut impl Write,
    mut exec: impl FnMut(&Path, &Step) -> Option<String>,
) -> Result<Report> {
    let steps = selection.steps(lane)?;
    let mut report = Report::default();
    if dry_run {
        for step in steps {
            writeln!(
                log,
                "# {} ({})\n{}",
                step.title,
                step.id,
                step.command_line()
            )?;
        }
        return Ok(report);
    }
    let mut stopped = false;
    for step in steps {
        let row = |outcome, took| Row {
            id: step.id,
            title: step.title.clone(),
            outcome,
            took,
        };
        if stopped {
            report.rows.push(row(Outcome::NotRun, Duration::ZERO));
            continue;
        }
        writeln!(
            log,
            "{}\n{}",
            gha::group_start(style, &format!("{} ({})", step.title, step.id)),
            step.command_line()
        )?;
        log.flush()?;
        let started = Instant::now();
        let failure = exec(root, step);
        let took = started.elapsed();
        if let Some(end) = gha::group_end(style) {
            writeln!(log, "{end}")?;
        }
        let outcome = match failure {
            None => Outcome::Passed,
            Some(why) if step.allow_failure => {
                let msg = format!("{} ({}) failed: {why} (informational)", step.title, step.id);
                writeln!(log, "{}", gha::warning_line(style, &msg))?;
                Outcome::Tolerated(why)
            }
            Some(why) => {
                let msg = format!("{} ({}) failed: {why}", step.title, step.id);
                writeln!(log, "{}", gha::error_line(style, &msg))?;
                if !lane.keep_going {
                    stopped = true;
                }
                Outcome::Failed(why)
            }
        };
        report.rows.push(row(outcome, took));
    }
    Ok(report)
}

#[cfg(test)]
mod tests;
