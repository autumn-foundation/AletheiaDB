//! Layout rules from ADR-0071 that clippy cannot check.
//!
//! Unit tests live in a sibling file (`foo/tests.rs`, declared as
//! `#[cfg(test)] mod tests;`), not in an inline `mod tests { ... }` block
//! inside a production file (ADR-0071 D2, Phase 3 of
//! `docs/plans/2026-12-01-workspace-reorganization.md`).
//! `scripts/move_inline_tests.py` moves a block that slips back in.

use std::fs;
use std::path::{Path, PathBuf};

/// Every `.rs` file under `dir`, recursively.
fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The source directories of the root package and of every member crate.
fn source_roots(root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![root.join("src")];
    if let Ok(entries) = fs::read_dir(root.join("crates")) {
        for entry in entries.flatten() {
            roots.push(entry.path().join("src"));
        }
    }
    roots
}

/// Files the rule does not cover, matching the script: crate roots (a
/// `mod tests;` there would resolve next to every other root) and files that
/// are already test code.
fn exempt(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let stem = path.file_stem().and_then(|n| n.to_str()).unwrap_or("");
    let in_dir = |dir: &str| path.components().any(|c| c.as_os_str() == dir);
    matches!(name, "lib.rs" | "main.rs" | "build.rs")
        || in_dir("bin")
        || name == "tests.rs"
        || stem.ends_with("_tests")
        || in_dir("tests")
}

/// A `cfg` attribute that turns the item on in test builds.
fn is_test_cfg(attr: &str) -> bool {
    attr.contains("cfg(") && !attr.contains("not(test)") && {
        let bytes = attr.as_bytes();
        attr.match_indices("test").any(|(at, _)| {
            let before = at.checked_sub(1).map(|i| bytes[i]);
            let after = bytes.get(at + 4);
            matches!(before, Some(b'(' | b' ' | b','))
                && !matches!(after, Some(c) if c.is_ascii_alphanumeric() || *c == b'_')
        })
    }
}

/// Line numbers (1-based) of top-level inline modules gated on `test`.
fn inline_test_modules(source: &str) -> Vec<(usize, String)> {
    let lines: Vec<&str> = source.lines().collect();
    let mut found = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let decl = line
            .strip_prefix("pub(crate) ")
            .or_else(|| line.strip_prefix("pub(super) "))
            .or_else(|| line.strip_prefix("pub "))
            .unwrap_or(line);
        let Some(name) = decl
            .strip_prefix("mod ")
            .and_then(|rest| rest.strip_suffix(" {"))
        else {
            continue;
        };
        let attrs = lines[..i]
            .iter()
            .rev()
            .take_while(|l| l.starts_with("#[") || l.starts_with("///"));
        // Doc comments are walked over but never decide: a doc line that
        // mentions `cfg(test)` does not gate the module.
        if attrs.clone().any(|a| a.starts_with("#[") && is_test_cfg(a)) {
            found.push((i + 1, name.to_string()));
        }
    }
    found
}

#[test]
fn no_inline_test_modules_in_production_files() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in source_roots(root) {
        rust_files(&dir, &mut files);
    }
    assert!(files.len() > 100, "scanned too few files: {}", files.len());

    let mut offenders = Vec::new();
    for path in files.iter().filter(|p| !exempt(p)) {
        let source = fs::read_to_string(path).expect("read source file");
        for (line, name) in inline_test_modules(&source) {
            let rel = path.strip_prefix(root).unwrap_or(path);
            offenders.push(format!("{}:{line}: mod {name}", rel.display()));
        }
    }
    assert!(
        offenders.is_empty(),
        "inline test modules in production files; move each to a sibling file \
         with `python3 scripts/move_inline_tests.py <file>`:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn detects_inline_test_modules() {
    let source = "fn f() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {}\n}\n";
    assert_eq!(inline_test_modules(source), vec![(4, "tests".to_string())]);

    let gated =
        "#[cfg(all(test, feature = \"x\"))]\n#[allow(unused)]\npub(crate) mod proptests {\n}\n";
    assert_eq!(
        inline_test_modules(gated),
        vec![(3, "proptests".to_string())]
    );
}

#[test]
fn ignores_declarations_and_non_test_modules() {
    let declared = "#[cfg(test)]\nmod tests;\n";
    assert!(inline_test_modules(declared).is_empty());

    let not_test =
        "#[cfg(not(test))]\nmod real {\n}\n#[cfg(feature = \"testing\")]\nmod hooks {\n}\n";
    assert!(inline_test_modules(not_test).is_empty());

    // Regression: `race_seam` in api/transaction/write.rs is production code
    // whose doc comment quotes a test cfg.
    let documented = "/// only compiled under\n/// `#[cfg(any(test, feature = \"testing\"))]`.\n#[doc(hidden)]\npub mod race_seam {\n}\n";
    assert!(inline_test_modules(documented).is_empty());

    let nested = "mod outer {\n    #[cfg(test)]\n    mod tests {\n    }\n}\n";
    assert!(inline_test_modules(nested).is_empty());
}

#[test]
fn exempts_crate_roots_and_test_files() {
    assert!(exempt(Path::new("src/lib.rs")));
    assert!(exempt(Path::new("src/bin/aletheia.rs")));
    assert!(exempt(Path::new("src/storage/tests.rs")));
    assert!(exempt(Path::new("src/storage/wal/sentry_tests.rs")));
    assert!(exempt(Path::new("src/mcp/tests/tools.rs")));
    assert!(!exempt(Path::new("src/storage/wal.rs")));
}
