//! Read an lcov report and list what it never ran (Issue #3948).
//!
//! The coverage job prints both lists so a contributor can aim tests without
//! Codecov access or a long local instrumented run.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

/// A function with zero hits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UncoveredFunction {
    /// Source path, relative to the root when it starts with it.
    pub file: String,
    /// The line the function starts on.
    pub line: u32,
    /// Its mangled name. Pipe the output through `rustfilt` to read it.
    pub name: String,
}

fn relative(source: &str, root: &str) -> String {
    if root.is_empty() {
        return source.to_owned();
    }
    let prefix = format!("{}/", root.trim_end_matches('/'));
    source.strip_prefix(&prefix).unwrap_or(source).to_owned()
}

fn parse_u64(text: &str) -> u64 {
    text.trim().parse().unwrap_or(0)
}

/// Every function of `report` with no hits, in file order then line order.
///
/// A generic function's instantiations share one source location; the
/// location counts as run when any instantiation ran.
#[must_use]
pub fn uncovered_functions(report: &str, root: &str) -> Vec<UncoveredFunction> {
    let mut out = Vec::new();
    let mut source: Option<&str> = None;
    // name -> first line seen; insertion order kept for the representative.
    let mut lines: Vec<(&str, u32)> = Vec::new();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let mut hits: HashMap<&str, u64> = HashMap::new();
    for line in report.lines() {
        if let Some(path) = line.strip_prefix("SF:") {
            source = Some(path);
            lines.clear();
            seen.clear();
            hits.clear();
        } else if let Some(rest) = line.strip_prefix("FN:") {
            if let Some((number, name)) = rest.split_once(',')
                && !seen.contains_key(name)
            {
                seen.insert(name, lines.len());
                let number = u32::try_from(parse_u64(number)).unwrap_or(u32::MAX);
                lines.push((name, number));
            }
        } else if let Some(rest) = line.strip_prefix("FNDA:") {
            if let Some((count, name)) = rest.split_once(',') {
                *hits.entry(name).or_default() += parse_u64(count);
            }
        } else if line == "end_of_record"
            && let Some(path) = source.take()
        {
            let file = relative(path, root);
            let mut by_location: BTreeMap<u32, Vec<&str>> = BTreeMap::new();
            for (name, number) in &lines {
                by_location.entry(*number).or_default().push(name);
            }
            for (number, names) in by_location {
                if names.iter().all(|n| hits.get(n).copied().unwrap_or(0) == 0) {
                    out.push(UncoveredFunction {
                        file: file.clone(),
                        line: number,
                        name: names[0].to_owned(),
                    });
                }
            }
        }
    }
    out
}

/// The uncovered-function listing: one `file:line<TAB>name` per function,
/// the total, then a count per file, most-missed first.
#[must_use]
pub fn functions_report(report: &str, root: &str) -> String {
    let functions = uncovered_functions(report, root);
    let mut out = String::new();
    let mut per_file: Vec<(String, usize)> = Vec::new();
    for f in &functions {
        let _ = writeln!(out, "{}:{}\t{}", f.file, f.line, f.name);
        match per_file.iter_mut().find(|(file, _)| *file == f.file) {
            Some((_, n)) => *n += 1,
            None => per_file.push((f.file.clone(), 1)),
        }
    }
    let _ = writeln!(out, "\n{} uncovered functions", functions.len());
    // Stable: files with equal counts keep report order.
    per_file.sort_by_key(|a| std::cmp::Reverse(a.1));
    for (file, count) in per_file {
        let _ = writeln!(out, "{count:5}  {file}");
    }
    out
}

/// Every file of `report` with zero-hit lines, as `(file, sorted lines)`, in
/// report order.
#[must_use]
pub fn zero_hit_lines(report: &str, root: &str) -> Vec<(String, Vec<u32>)> {
    let mut out = Vec::new();
    let mut source: Option<&str> = None;
    let mut hits: BTreeMap<u32, u64> = BTreeMap::new();
    for line in report.lines() {
        if let Some(path) = line.strip_prefix("SF:") {
            source = Some(path);
            hits.clear();
        } else if let Some(rest) = line.strip_prefix("DA:") {
            let mut parts = rest.split(',');
            if let (Some(number), Some(count)) = (parts.next(), parts.next()) {
                let number = u32::try_from(parse_u64(number)).unwrap_or(u32::MAX);
                *hits.entry(number).or_default() += parse_u64(count);
            }
        } else if line == "end_of_record"
            && let Some(path) = source.take()
        {
            let missed: Vec<u32> = hits
                .iter()
                .filter(|&(_, count)| *count == 0)
                .map(|(n, _)| *n)
                .collect();
            if !missed.is_empty() {
                out.push((relative(path, root), missed));
            }
        }
    }
    out
}

/// Collapse sorted line numbers into `a-b,c` form.
#[must_use]
pub fn ranges(numbers: &[u32]) -> String {
    let mut parts = Vec::new();
    let mut iter = numbers.iter().copied();
    let Some(first) = iter.next() else {
        return String::new();
    };
    let (mut start, mut prev) = (first, first);
    let push = |parts: &mut Vec<String>, start: u32, prev: u32| {
        parts.push(if start == prev {
            start.to_string()
        } else {
            format!("{start}-{prev}")
        });
    };
    for n in iter {
        if n == prev + 1 {
            prev = n;
        } else {
            push(&mut parts, start, prev);
            start = n;
            prev = n;
        }
    }
    push(&mut parts, start, prev);
    parts.join(",")
}

/// The uncovered-lines listing: one line per file, most-missed first, at most
/// `top` files: the count, the path, and the ranges.
#[must_use]
pub fn lines_report(report: &str, root: &str, top: usize) -> String {
    let mut files = zero_hit_lines(report, root);
    files.sort_by_key(|a| std::cmp::Reverse(a.1.len()));
    let mut out = String::new();
    for (file, missed) in files.into_iter().take(top) {
        let _ = writeln!(out, "{:5}  {file}  {}", missed.len(), ranges(&missed));
    }
    out
}

#[cfg(test)]
mod tests;
