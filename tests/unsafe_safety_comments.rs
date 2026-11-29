//! Guard: every production `unsafe` site must carry a `SAFETY` label (Issue #3884).
//!
//! A site passes in one of two cases. Case 1: `SAFETY` appears within 6 lines
//! above it. Case 2: the word "safety" appears in the comment or attribute
//! block directly above it (this accepts a `/// # Safety` doc section).
//! The guard skips test code: `*_tests.rs` files and inline
//! `#[cfg(test)] mod x {` blocks.

use std::fs;
use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs")
            && !path.to_string_lossy().ends_with("_tests.rs")
        {
            out.push(path);
        }
    }
}

/// True if `line` starts an unsafe block, impl, fn, or trait.
fn is_unsafe_site(line: &str) -> bool {
    let s = line.trim_start();
    if s.starts_with("//") {
        return false;
    }
    let mut rest = s;
    while let Some(i) = rest.find("unsafe") {
        let before_ok = i == 0
            || !rest.as_bytes()[i - 1].is_ascii_alphanumeric() && rest.as_bytes()[i - 1] != b'_';
        let after = rest[i + 6..].trim_start();
        if before_ok
            && (after.starts_with('{')
                || ["impl", "fn", "trait"].iter().any(|k| {
                    after.starts_with(k)
                        && !after[k.len()..]
                            .starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                }))
        {
            return true;
        }
        rest = &rest[i + 6..];
    }
    false
}

fn is_inline_test_mod(lines: &[&str], i: usize) -> bool {
    if lines[i].trim() != "#[cfg(test)]" {
        return false;
    }
    lines.get(i + 1).is_some_and(|n| {
        let n = n.trim_start();
        let n = n.strip_prefix("pub ").unwrap_or(n);
        let n = n.strip_prefix("pub(crate) ").unwrap_or(n);
        n.starts_with("mod ") && n.trim_end().ends_with('{')
    })
}

fn has_safety_label(lines: &[&str], i: usize) -> bool {
    if lines[i.saturating_sub(6)..=i]
        .iter()
        .any(|l| l.contains("SAFETY"))
    {
        return true;
    }
    let mut j = i;
    while j > 0 {
        let p = lines[j - 1].trim_start();
        if p.starts_with("//") || p.starts_with("#[") {
            j -= 1;
        } else {
            break;
        }
    }
    lines[j..=i]
        .iter()
        .any(|l| l.to_ascii_lowercase().contains("safety"))
}

#[test]
fn production_unsafe_sites_have_safety_comments() {
    let mut files = Vec::new();
    rust_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    files.sort();

    let mut missing = Vec::new();
    for file in &files {
        let text = fs::read_to_string(file).expect("read source");
        let lines: Vec<&str> = text.lines().collect();
        let end = (0..lines.len())
            .find(|&i| is_inline_test_mod(&lines, i))
            .unwrap_or(lines.len());
        for i in 0..end {
            if is_unsafe_site(lines[i]) && !has_safety_label(&lines, i) {
                missing.push(format!("{}:{}: {}", file.display(), i + 1, lines[i].trim()));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "unsafe sites without a SAFETY comment:\n{}",
        missing.join("\n")
    );
}

#[test]
fn scanner_flags_bare_unsafe_and_accepts_labelled() {
    assert!(is_unsafe_site("    let x = unsafe { f() };"));
    assert!(is_unsafe_site("unsafe impl Send for T {}"));
    assert!(!is_unsafe_site("    // unsafe { f() }"));
    assert!(!is_unsafe_site("let unsafe_count = 1;"));

    let bare = ["let a = 1;", "let x = unsafe { f() };"];
    assert!(!has_safety_label(&bare, 1));
    let labelled = ["// SAFETY: ok.", "let x = unsafe { f() };"];
    assert!(has_safety_label(&labelled, 1));
    let doc = [
        "/// # Safety",
        "///",
        "/// Caller checks.",
        "unsafe fn f() {}",
    ];
    assert!(has_safety_label(&doc, 3));
}
