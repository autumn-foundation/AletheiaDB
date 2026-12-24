//! Layout rules from ADR-0071 that clippy cannot check.
//!
//! Unit tests live in a sibling file (`foo/tests.rs`, declared as
//! `#[cfg(test)] mod tests;`), not in an inline `mod tests { ... }` block
//! inside a production file (ADR-0071 D2, Phase 3 of
//! `docs/plans/2026-12-01-workspace-reorganization.md`).
//! `scripts/move_inline_tests.py` moves a block that slips back in.
//!
//! Code edges between the top-level modules of `src/` follow the layer map in
//! `docs/ARCHITECTURE.md#crate-map`. An edge that points up the map is a
//! known exception with a budget in [`UPWARD_EDGE_BUDGET`]. The budget is a
//! ratchet, like the lint ratchet in `[workspace.lints]`: a new upward pair or
//! a higher count fails, and a lower count must lower the budget. Phase 6 of
//! `docs/plans/2026-12-01-workspace-reorganization.md` cannot extract a crate
//! until the edges out of it are gone.
//!
//! Integration tests are modules of one binary, `tests/integration/main.rs`
//! (ADR-0071 D2, Phase 4). Each top-level `tests/*.rs` file is a test binary
//! of its own that links the whole library, so their number is a ratchet too:
//! [`TOP_LEVEL_TEST_FILE_BUDGET`]. A file in `tests/integration/` that
//! `main.rs` does not declare would never run, so that fails as well.

use std::collections::{BTreeMap, HashMap};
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

/// Layer of each top-level module of `src/`, from the diagram in
/// `docs/ARCHITECTURE.md#crate-map`. A module may depend on a lower layer.
/// Modules not listed here (`config`, `crypto_profile`, `embeddings`, ...)
/// have no place in the diagram yet and are not checked.
const LAYERS: &[(&str, u8)] = &[
    ("observability", 0),
    ("core", 1),
    ("encryption", 2),
    ("provenance_chain", 2),
    ("audit", 2),
    ("storage", 3),
    ("index", 3),
    ("api", 4),
    ("query", 4),
    ("experimental", 4),
    ("semantic_search", 4),
    ("cypher", 5),
    ("sql", 5),
    ("db", 6),
    ("mcp", 7),
    ("http", 7),
    ("auth", 7),
    ("tenant", 7),
    ("bin", 7),
];

/// Ratchet: `crate::` paths in production code that point up the layer map,
/// counted per (from, to) pair, measured at trunk `23fbd32` (2026-12-14).
/// Never add a pair or raise a count. When you remove edges, lower the count
/// (delete the pair at zero) in the same PR.
const UPWARD_EDGE_BUDGET: &[(&str, &str, usize)] = &[
    // `AletheiaDB` consumers placed below `db` in the diagram.
    ("experimental", "db", 52),
    ("semantic_search", "db", 17),
    // `From` impls in `core::error` and `core::error_code` (ADR-0071 D5,
    // Phase 6e).
    ("core", "storage", 17),
    ("core", "sql", 11),
    ("core", "cypher", 10),
    ("core", "encryption", 4),
    // Lower layers that call `AletheiaDB` or `api`.
    ("api", "db", 6),
    ("storage", "db", 6),
    ("cypher", "db", 3),
    ("query", "db", 1),
    ("audit", "db", 1),
    ("storage", "api", 1),
];

fn layer_of(module: &str) -> Option<u8> {
    LAYERS
        .iter()
        .find(|(name, _)| *name == module)
        .map(|(_, layer)| *layer)
}

/// Production source with comment lines and trailing `//` comments removed,
/// so doc links and prose do not count as edges.
fn strip_comments(source: &str) -> String {
    source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .map(|line| line.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// The first segment after every `crate::` in `code`. A group
/// `crate::{a::x, B}` yields `a` and `B`.
fn crate_path_heads(code: &str) -> Vec<String> {
    let bytes = code.as_bytes();
    let mut heads = Vec::new();
    for (at, _) in code.match_indices("crate::") {
        if at > 0 && is_ident_byte(bytes[at - 1]) {
            continue;
        }
        let mut i = at + "crate::".len();
        if bytes.get(i) != Some(&b'{') {
            let end = (i..bytes.len())
                .find(|&j| !is_ident_byte(bytes[j]))
                .unwrap_or(bytes.len());
            if end > i {
                heads.push(code[i..end].to_string());
            }
            continue;
        }
        // A group: take the first identifier of each top-level item.
        let mut depth = 0usize;
        let mut expect_head = true;
        let mut token = String::new();
        while i < bytes.len() {
            let b = bytes[i];
            if depth == 1 && is_ident_byte(b) {
                token.push(b as char);
            } else {
                if !token.is_empty() {
                    if expect_head {
                        heads.push(std::mem::take(&mut token));
                    }
                    token.clear();
                    expect_head = false;
                }
                match b {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    b',' if depth == 1 => expect_head = true,
                    _ => {}
                }
            }
            i += 1;
        }
    }
    heads
}

/// Names that `src/lib.rs` re-exports at the crate root, mapped to the
/// top-level module they come from (`AletheiaDB` -> `db`).
fn root_reexports(lib: &str) -> HashMap<String, String> {
    let code = strip_comments(lib);
    let mut map = HashMap::new();
    for stmt in code.split(';') {
        let stmt = stmt.trim();
        let Some(rest) = stmt.strip_prefix("pub use ") else {
            continue;
        };
        let Some((module, body)) = rest.split_once("::") else {
            continue;
        };
        for name in body
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|n| !n.is_empty())
        {
            map.entry(name.to_string())
                .or_insert_with(|| module.trim().to_string());
        }
    }
    map
}

/// Top-level module of a production file under `src/`, or `None` for crate
/// roots and test code.
fn production_module(src: &Path, path: &Path) -> Option<String> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let stem = path.file_stem().and_then(|n| n.to_str()).unwrap_or("");
    let rel = path.strip_prefix(src).ok()?;
    let is_test = name == "tests.rs"
        || stem.ends_with("_tests")
        || rel.components().any(|c| c.as_os_str() == "tests");
    let first = rel.components().next()?.as_os_str().to_str()?;
    let module = first.strip_suffix(".rs").unwrap_or(first);
    if is_test || matches!(module, "lib" | "main" | "test_utils") {
        return None;
    }
    Some(module.to_string())
}

/// Upward edge counts per (from, to) pair over the production files of `src/`.
fn upward_edges(src: &Path) -> BTreeMap<(String, String), usize> {
    let lib = fs::read_to_string(src.join("lib.rs")).expect("read src/lib.rs");
    let reexports = root_reexports(&lib);
    let mut files = Vec::new();
    rust_files(src, &mut files);
    let mut edges = BTreeMap::new();
    for path in &files {
        let Some(from) = production_module(src, path) else {
            continue;
        };
        let Some(from_layer) = layer_of(&from) else {
            continue;
        };
        let source = fs::read_to_string(path).expect("read source file");
        for head in crate_path_heads(&strip_comments(&source)) {
            let to = if layer_of(&head).is_some() {
                head
            } else if let Some(module) = reexports.get(&head) {
                module.clone()
            } else {
                continue;
            };
            if layer_of(&to).is_some_and(|l| l > from_layer) {
                *edges.entry((from.clone(), to)).or_insert(0) += 1;
            }
        }
    }
    edges
}

#[test]
fn upward_layer_edges_stay_within_the_ratchet() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let measured = upward_edges(&src);
    let budget: BTreeMap<(String, String), usize> = UPWARD_EDGE_BUDGET
        .iter()
        .map(|(f, t, n)| (((*f).to_string(), (*t).to_string()), *n))
        .collect();

    let mut problems = Vec::new();
    for ((from, to), &count) in &measured {
        match budget.get(&(from.clone(), to.clone())) {
            None => problems.push(format!(
                "new upward edge {from} -> {to} ({count}): depend on a lower layer, \
                 or record the decision before adding it to UPWARD_EDGE_BUDGET"
            )),
            Some(&allowed) if count > allowed => problems.push(format!(
                "{from} -> {to}: {count} edges, budget {allowed}; remove the new edges"
            )),
            Some(&allowed) if count < allowed => problems.push(format!(
                "{from} -> {to}: {count} edges, budget {allowed}; lower the budget to {count}"
            )),
            Some(_) => {}
        }
    }
    for (from, to) in budget.keys() {
        if !measured.contains_key(&(from.clone(), to.clone())) {
            problems.push(format!(
                "{from} -> {to}: no edges left; delete the pair from UPWARD_EDGE_BUDGET"
            ));
        }
    }
    assert!(
        problems.is_empty(),
        "layer map (docs/ARCHITECTURE.md#crate-map) ratchet:\n{}",
        problems.join("\n")
    );
}

#[test]
fn every_budgeted_pair_points_up_the_map() {
    for (from, to, count) in UPWARD_EDGE_BUDGET {
        let (Some(f), Some(t)) = (layer_of(from), layer_of(to)) else {
            panic!("{from} -> {to}: both modules need a layer in LAYERS");
        };
        assert!(t > f, "{from} -> {to} is not upward; delete it");
        assert!(*count > 0, "{from} -> {to}: delete a pair at zero");
    }
}

#[test]
fn crate_path_heads_reads_paths_and_groups() {
    let code = "use crate::db::AletheiaDB;\nlet x = crate::Error::Io;\n\
                use crate::{core::id::NodeId, AletheiaDB, storage::{a, b}};\n\
                macro_rules! m { () => { $crate::index::X } }\nfoo_crate::bar;";
    assert_eq!(
        crate_path_heads(code),
        ["db", "Error", "core", "AletheiaDB", "storage", "index"]
    );
}

#[test]
fn strip_comments_drops_doc_links() {
    let source = "/// See [`crate::db::AletheiaDB`].\nuse crate::core::X; // crate::db\n";
    assert_eq!(crate_path_heads(&strip_comments(source)), ["core"]);
}

#[test]
fn root_reexports_map_names_to_modules() {
    let lib = "pub mod db;\n// pub use x::Y;\npub use db::{\n    AletheiaDB, WriteOps,\n};\n\
               pub use core::error::{Error, Result};\npub use core::temporal::time;\n";
    let map = root_reexports(lib);
    assert_eq!(map.get("AletheiaDB").map(String::as_str), Some("db"));
    assert_eq!(map.get("Error").map(String::as_str), Some("core"));
    assert_eq!(map.get("time").map(String::as_str), Some("core"));
    assert!(!map.contains_key("Y"));
}

#[test]
fn production_module_skips_roots_and_tests() {
    let src = Path::new("src");
    let module = |p: &str| production_module(src, Path::new(p));
    assert_eq!(module("src/db.rs").as_deref(), Some("db"));
    assert_eq!(
        module("src/storage/wal/segment.rs").as_deref(),
        Some("storage")
    );
    assert_eq!(module("src/bin/aletheia.rs").as_deref(), Some("bin"));
    assert_eq!(module("src/lib.rs"), None);
    assert_eq!(module("src/storage/tests.rs"), None);
    assert_eq!(module("src/mcp/tests/tools.rs"), None);
    assert_eq!(module("src/test_utils/fixtures.rs"), None);
}

// ---------------------------------------------------------------------------
// Integration test binaries (ADR-0071 D2, Phase 4)
// ---------------------------------------------------------------------------

/// The number of top-level `tests/*.rs` files. Each one is a test binary that
/// links the library again: on a 4-core runner ten such binaries relink in
/// 8.8 s after a library change, and the same ten tests as modules of one
/// binary in 5.8 s, with a ninth of the disk. Put a new integration test in
/// `tests/integration/` and declare it in `tests/integration/main.rs`. Lower
/// this number when you move files there; never raise it.
const TOP_LEVEL_TEST_FILE_BUDGET: usize = 259;

/// The names of the `.rs` files directly under `dir`, without extension.
fn top_level_rust_files(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "rs"))
        .filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .collect();
    names.sort();
    names
}

/// The modules that `main.rs` source declares with `mod name;`.
fn declared_modules(main: &str) -> Vec<String> {
    strip_comments(main)
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let rest = line
                .strip_prefix("pub mod ")
                .or_else(|| line.strip_prefix("mod "))?;
            rest.strip_suffix(';').map(|name| name.trim().to_string())
        })
        .collect()
}

/// The module names of the files and directories in `dir` that `main.rs`
/// does not declare.
fn undeclared_modules(dir: &Path, main: &str) -> Vec<String> {
    let declared = declared_modules(main);
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut missing: Vec<String> = entries
        .flatten()
        .map(|e| e.path())
        .filter_map(|p| {
            let name = if p.is_dir() {
                p.file_name()?.to_string_lossy().into_owned()
            } else if p.extension().is_some_and(|e| e == "rs") {
                p.file_stem()?.to_string_lossy().into_owned()
            } else {
                return None;
            };
            (name != "main" && !declared.contains(&name)).then_some(name)
        })
        .collect();
    missing.sort();
    missing
}

#[test]
fn top_level_test_files_stay_within_the_ratchet() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let count = top_level_rust_files(&tests).len();
    assert!(
        count <= TOP_LEVEL_TEST_FILE_BUDGET,
        "{count} top-level tests/*.rs files, budget {TOP_LEVEL_TEST_FILE_BUDGET}: \
         each one is another test binary. Put the new test in tests/integration/ \
         and declare it with `mod` in tests/integration/main.rs"
    );
    assert!(
        count >= TOP_LEVEL_TEST_FILE_BUDGET,
        "{count} top-level tests/*.rs files, budget {TOP_LEVEL_TEST_FILE_BUDGET}: \
         lower TOP_LEVEL_TEST_FILE_BUDGET in tests/module_layout.rs to {count}"
    );
}

#[test]
fn every_integration_test_file_is_declared() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/integration");
    let main = fs::read_to_string(dir.join("main.rs")).unwrap_or_default();
    assert!(!main.is_empty(), "tests/integration/main.rs is missing");
    let missing = undeclared_modules(&dir, &main);
    assert!(
        missing.is_empty(),
        "files in tests/integration/ that main.rs does not declare never run; \
         add `mod {};` to tests/integration/main.rs",
        missing.join(";`, `mod ")
    );
}

#[test]
fn declared_modules_reads_mod_lines_only() {
    let main = "//! mod not_this;\nmod a;\n#[cfg(feature = \"x\")]\nmod b;\n\
                pub mod c;\nmod d { }\nuse e;\n// mod f;\n";
    assert_eq!(declared_modules(main), ["a", "b", "c"]);
}

#[test]
fn undeclared_modules_finds_files_and_directories() {
    let dir = std::env::temp_dir().join(format!("aletheia_module_layout_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("havoc")).unwrap_or_else(|e| panic!("{e}"));
    for file in ["main.rs", "a.rs", "b.rs", "notes.txt"] {
        fs::write(dir.join(file), "").unwrap_or_else(|e| panic!("{e}"));
    }
    assert_eq!(undeclared_modules(&dir, "mod a;\n"), ["b", "havoc"]);
    assert!(undeclared_modules(&dir, "mod a;\nmod b;\nmod havoc;\n").is_empty());
    assert_eq!(top_level_rust_files(&dir), ["a", "b", "main"]);
    let _ = fs::remove_dir_all(&dir);
}
