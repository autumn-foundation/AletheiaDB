//! Guard: startup and replay functions stay small (Issue #3885).
//!
//! `with_unified_config` and the WAL replay apply loop were each hundreds of
//! lines long. This test fails when one of them, or a function in the phase
//! modules split out of them, grows past [`MAX_LINES`].

use std::fs;
use std::path::Path;

/// Line limit for one function, from the `fn` line to its closing brace.
const MAX_LINES: usize = 100;

/// Named functions to check: `(file, fn name)`.
const NAMED: &[(&str, &str)] = &[
    ("src/db/config.rs", "with_unified_config"),
    ("src/db/config.rs", "open_unified"),
    (
        "src/storage/recovery.rs",
        "replay_entries_into_storage_with_constraints",
    ),
];

/// Files in which every function is checked.
const WHOLE_FILES: &[&str] = &["src/db/config/startup.rs", "src/storage/recovery/replay.rs"];

/// Removes a `//` comment from a line, so braces in comments do not count.
fn code_part(line: &str) -> &str {
    line.find("//").map_or(line, |i| &line[..i])
}

/// Returns the function name if `line` starts a function item.
fn fn_name(line: &str) -> Option<&str> {
    let code = code_part(line).trim_start();
    let at = code.find("fn ")?;
    let head = &code[..at];
    let allowed = [
        "pub",
        "pub(crate)",
        "pub(super)",
        "const",
        "async",
        "unsafe",
    ];
    if !head.split_whitespace().all(|w| allowed.contains(&w)) {
        return None;
    }
    let rest = &code[at + 3..];
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    Some(&rest[..end])
}

/// Returns the line count of the function that starts at `start`.
///
/// Limits: block comments, and braces in strings that are not balanced on
/// their line, can give a wrong count. The checked files have neither.
fn fn_length(lines: &[&str], start: usize) -> usize {
    let mut depth = 0i32;
    let mut opened = false;
    for (i, line) in lines.iter().enumerate().skip(start) {
        let code = code_part(line);
        // A line that ends in `;` before any `{` is a body-less declaration.
        if !opened && code.trim_end().ends_with(';') && !code.contains('{') {
            return i - start + 1;
        }
        for c in code.chars() {
            match c {
                '{' => {
                    depth += 1;
                    opened = true;
                }
                '}' => depth -= 1,
                _ => {}
            }
        }
        if opened && depth <= 0 {
            return i - start + 1;
        }
    }
    lines.len() - start
}

fn read(path: &str) -> String {
    let full = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    fs::read_to_string(&full).unwrap_or_else(|e| panic!("cannot read {path}: {e}"))
}

/// Returns `(name, start line, length)` for each function in `src`.
fn functions(src: &str) -> Vec<(String, usize, usize)> {
    let lines: Vec<&str> = src.lines().collect();
    lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| fn_name(l).map(|n| (n.to_string(), i + 1, fn_length(&lines, i))))
        .collect()
}

#[test]
fn named_startup_and_replay_functions_are_small() {
    let mut failures = Vec::new();
    for (file, name) in NAMED {
        let fns = functions(&read(file));
        let found: Vec<_> = fns.iter().filter(|(n, _, _)| n == name).collect();
        assert!(!found.is_empty(), "{file}: fn `{name}` not found");
        for (_, line, len) in found {
            if *len > MAX_LINES {
                failures.push(format!("{file}:{line} `{name}` is {len} lines"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "functions longer than {MAX_LINES} lines:\n{}",
        failures.join("\n")
    );
}

#[test]
fn phase_module_functions_are_small() {
    let mut failures = Vec::new();
    for file in WHOLE_FILES {
        for (name, line, len) in functions(&read(file)) {
            if len > MAX_LINES {
                failures.push(format!("{file}:{line} `{name}` is {len} lines"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "functions longer than {MAX_LINES} lines:\n{}",
        failures.join("\n")
    );
}

#[test]
fn length_counter_counts_a_known_function() {
    let src = "fn a() {\n    let x = 1; // }\n    if x > 0 {\n    }\n}\nfn b();\n\
               fn c(\n    x: [u8; 4],\n) -> u8 {\n    x[0]\n}\n";
    let fns = functions(src);
    assert_eq!(fns.len(), 3);
    assert_eq!(fns[0], ("a".to_string(), 1, 5));
    assert_eq!(fns[1], ("b".to_string(), 6, 1));
    assert_eq!(fns[2], ("c".to_string(), 7, 5));
}
