//! GitHub Actions plumbing: log groups, annotations, step outputs and the job
//! summary.
//!
//! Every function takes the file it writes as an argument, so tests drive it
//! with a temporary file instead of the process environment.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// How the log is framed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// Plain `==> title` headers, for a terminal.
    Plain,
    /// `::group::` folding and `::error::` annotations.
    GitHub,
}

impl Style {
    /// `GitHub` when the process runs under GitHub Actions.
    #[must_use]
    pub fn detect() -> Self {
        if std::env::var_os("GITHUB_ACTIONS").is_some_and(|v| v == "true") {
            Self::GitHub
        } else {
            Self::Plain
        }
    }
}

/// The open-group line for `title`.
#[must_use]
pub fn group_start(style: Style, title: &str) -> String {
    match style {
        Style::Plain => format!("\n==> {title}"),
        Style::GitHub => format!("::group::{title}"),
    }
}

/// The close-group line, if the style has one.
#[must_use]
pub const fn group_end(style: Style) -> Option<&'static str> {
    match style {
        Style::Plain => None,
        Style::GitHub => Some("::endgroup::"),
    }
}

/// An error line: an annotation under GitHub Actions, `error: ...` otherwise.
#[must_use]
pub fn error_line(style: Style, message: &str) -> String {
    match style {
        Style::Plain => format!("error: {message}"),
        Style::GitHub => format!("::error::{message}"),
    }
}

/// A warning line: an annotation under GitHub Actions, `warning: ...` otherwise.
#[must_use]
pub fn warning_line(style: Style, message: &str) -> String {
    match style {
        Style::Plain => format!("warning: {message}"),
        Style::GitHub => format!("::warning::{message}"),
    }
}

/// Print an error line for the current style to stderr.
pub fn error(message: &str) {
    eprintln!("{}", error_line(Style::detect(), message));
}

/// Print a warning line for the current style to stderr.
pub fn warning(message: &str) {
    eprintln!("{}", warning_line(Style::detect(), message));
}

/// The file named by environment variable `var`, when it is set and not empty.
fn env_file(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn append(path: &Path, text: &str) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    file.write_all(text.as_bytes())
        .with_context(|| format!("cannot write {}", path.display()))
}

/// The text that sets step output `key` to `value` in a `$GITHUB_OUTPUT` file.
///
/// A one-line value is `key=value`. A multi-line value uses the heredoc form
/// with a delimiter that does not occur in the value.
#[must_use]
pub fn output_record(key: &str, value: &str) -> String {
    if !value.contains('\n') && !value.contains('\r') {
        return format!("{key}={value}\n");
    }
    let mut n = 0_u32;
    let delimiter = loop {
        let candidate = format!("XTASK_EOF_{n}");
        if !value.contains(&candidate) {
            break candidate;
        }
        n += 1;
    };
    let body = value.strip_suffix('\n').unwrap_or(value);
    format!("{key}<<{delimiter}\n{body}\n{delimiter}\n")
}

/// Write step output `key` to `file`.
///
/// # Errors
///
/// Returns an error when the file cannot be written.
pub fn write_output_to(file: &Path, key: &str, value: &str) -> Result<()> {
    append(file, &output_record(key, value))
}

/// Set step output `key`: appended to `$GITHUB_OUTPUT` when it is set, and
/// always printed as `key=value`.
///
/// # Errors
///
/// Returns an error when `$GITHUB_OUTPUT` is set but cannot be written.
pub fn set_output(key: &str, value: &str) -> Result<()> {
    println!("{key}={value}");
    match env_file("GITHUB_OUTPUT") {
        Some(file) => write_output_to(&file, key, value),
        None => Ok(()),
    }
}

/// Append `markdown` to the job summary at `file`.
///
/// # Errors
///
/// Returns an error when the file cannot be written.
pub fn write_summary_to(file: &Path, markdown: &str) -> Result<()> {
    let mut text = markdown.to_owned();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    append(file, &text)
}

/// Print `markdown` and append it to `$GITHUB_STEP_SUMMARY` when that is set.
///
/// A summary that cannot be written is a warning, never a failure: the
/// verdict already went to the log.
pub fn summary(markdown: &str) {
    println!("{markdown}");
    if let Some(file) = env_file("GITHUB_STEP_SUMMARY")
        && let Err(err) = write_summary_to(&file, markdown)
    {
        warning(&format!("could not write GITHUB_STEP_SUMMARY: {err:#}"));
    }
}

/// Append `markdown` to `$GITHUB_STEP_SUMMARY` only, without printing it.
pub fn summary_only(markdown: &str) {
    if let Some(file) = env_file("GITHUB_STEP_SUMMARY")
        && let Err(err) = write_summary_to(&file, markdown)
    {
        warning(&format!("could not write GITHUB_STEP_SUMMARY: {err:#}"));
    }
}

#[cfg(test)]
mod tests;
