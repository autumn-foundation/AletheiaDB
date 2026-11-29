//! Guard: every production `unsafe` site must carry a `SAFETY` label (Issue #3884).
//!
//! A site passes in one of two cases. Case 1: a `//` comment with `SAFETY:`
//! appears within 6 lines above it. Case 2: a `/// # Safety` doc heading
//! appears in the comment block directly above it (for `unsafe fn`/`trait`).
//! The guard skips test code: `tests.rs`, `*_tests.rs`, `test_utils.rs`, and
//! inline `#[cfg(test)] mod x { ... }` blocks.

use std::fs;
use std::path::{Path, PathBuf};

fn is_test_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name == "tests.rs" || name == "test_utils.rs" || name.ends_with("_tests.rs")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") && !is_test_file(&path) {
            out.push(path);
        }
    }
}

/// True if `line` starts an unsafe block, impl, fn, trait, extern, or static.
fn is_unsafe_site(line: &str) -> bool {
    let s = line.trim_start();
    if s.starts_with("//") || s.starts_with('*') || s.starts_with("/*") {
        return false;
    }
    let mut rest = s;
    while let Some(i) = rest.find("unsafe") {
        let before_ok = i == 0
            || !rest.as_bytes()[i - 1].is_ascii_alphanumeric() && rest.as_bytes()[i - 1] != b'_';
        let after = rest[i + 6..].trim_start();
        if before_ok
            && (after.is_empty()
                || after.starts_with('{')
                || after.starts_with('(')
                || ["impl", "fn", "trait", "extern", "static"].iter().any(|k| {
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

/// Marks lines inside inline `#[cfg(test)] mod x { ... }` blocks.
fn test_mod_lines(lines: &[&str]) -> Vec<bool> {
    let mut skip = vec![false; lines.len()];
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim();
        if t.starts_with("#[cfg(test)]") || t.starts_with("#[cfg(all(test") {
            let mut j = i + 1;
            while j < lines.len() && lines[j].trim_start().starts_with("#[") {
                j += 1;
            }
            let is_mod = lines.get(j).is_some_and(|n| {
                let n = n.trim_start();
                let n = n.strip_prefix("pub ").unwrap_or(n);
                let n = n
                    .strip_prefix("pub(crate) ")
                    .or_else(|| n.strip_prefix("pub(super) "))
                    .unwrap_or(n);
                n.starts_with("mod ") && n.trim_end().ends_with('{')
            });
            if is_mod {
                let mut depth = 0i32;
                let mut k = j;
                while k < lines.len() {
                    depth += lines[k].matches('{').count() as i32;
                    depth -= lines[k].matches('}').count() as i32;
                    skip[k] = true;
                    if depth <= 0 {
                        break;
                    }
                    k += 1;
                }
                for s in &mut skip[i..j] {
                    *s = true;
                }
                i = k;
            }
        }
        i += 1;
    }
    skip
}

fn has_safety_label(lines: &[&str], i: usize) -> bool {
    if lines[i.saturating_sub(6)..i]
        .iter()
        .any(|l| l.trim_start().starts_with("//") && l.contains("SAFETY:"))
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
    lines[j..i]
        .iter()
        .any(|l| l.trim_start().starts_with("///") && l.contains("# Safety"))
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
        let bytes = fs::read(file).expect("read source");
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let skip = test_mod_lines(&lines);
        for i in 0..lines.len() {
            if !skip[i] && is_unsafe_site(lines[i]) && !has_safety_label(&lines, i) {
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
    assert!(is_unsafe_site("unsafe extern \"C\" {"));
    assert!(is_unsafe_site("    unsafe"));
    assert!(is_unsafe_site("#[unsafe(no_mangle)]"));
    assert!(!is_unsafe_site("    // unsafe { f() }"));
    assert!(!is_unsafe_site(" * unsafe { f() }"));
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

#[test]
fn scanner_rejects_weak_labels_and_scans_after_test_mod() {
    let far = [
        "// SAFETY: too far.",
        "a;",
        "b;",
        "c;",
        "d;",
        "e;",
        "f;",
        "let x = unsafe { f() };",
    ];
    assert!(!has_safety_label(&far, 7));
    let lax = ["#[allow(clippy::missing_safety_doc)]", "unsafe fn f() {}"];
    assert!(!has_safety_label(&lax, 1));
    let prose = ["// no safety concerns here", "let x = unsafe { f() };"];
    assert!(!has_safety_label(&prose, 1));

    let src = [
        "#[cfg(test)]",
        "mod tests {",
        "    fn t() { unsafe { f() } }",
        "}",
        "unsafe fn prod() {}",
    ];
    let skip = test_mod_lines(&src);
    assert_eq!(skip, vec![true, true, true, true, false]);
}
