use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use super::*;

#[test]
fn lane_names_and_step_ids_are_unique() {
    let lanes = all();
    let mut names = HashSet::new();
    for lane in &lanes {
        assert!(names.insert(lane.name), "duplicate lane {}", lane.name);
        assert!(!lane.steps.is_empty(), "lane {} has no steps", lane.name);
        let mut ids = HashSet::new();
        for step in &lane.steps {
            assert!(
                ids.insert(step.id),
                "lane {} repeats step id {}",
                lane.name,
                step.id
            );
        }
    }
}

#[test]
fn find_returns_the_named_lane() {
    assert_eq!(find("lint").map(|l| l.name), Some("lint"));
    assert!(find("no-such-lane").is_none());
}

#[test]
fn test_lane_runs_root_server_and_doc_tests() {
    let lane = find("test").expect("test lane");
    let lines: Vec<String> = lane.steps.iter().map(Step::command_line).collect();
    assert_eq!(
        lines,
        [
            "cargo test --verbose --features config-toml,mcp-server,sharding-rpc,simulation,cypher",
            "cargo test --verbose -p aletheia-server",
            "cargo test --doc --verbose",
            "cargo test -p xtask",
        ]
    );
}

#[test]
fn coverage_gate_enforces_88_percent_on_every_metric() {
    let lane = find("coverage-gate").expect("coverage-gate lane");
    let gate = lane
        .steps
        .iter()
        .find(|s| s.id == "thresholds")
        .expect("thresholds step");
    let line = gate.command_line();
    for flag in [
        "--fail-under-lines 88",
        "--fail-under-functions 88",
        "--fail-under-regions 88",
    ] {
        assert!(line.contains(flag), "{line} lacks {flag}");
    }
    // The report and the gate must measure the same build.
    let report = find("coverage").expect("coverage lane").steps[0].command_line();
    assert!(report.contains(COVERAGE_FEATURES));
    assert!(line.contains(COVERAGE_FEATURES));
    assert!(report.contains("-p aletheiadb -p aletheia-server"));
    assert!(line.contains("-p aletheiadb -p aletheia-server"));
}

#[test]
fn clippy_denies_warnings_across_the_workspace() {
    let lane = find("lint").expect("lint lane");
    let clippy = lane.steps[1].command_line();
    assert!(clippy.contains("--workspace --all-targets"));
    assert!(clippy.ends_with("-- -D warnings"), "{clippy}");
    assert_eq!(lane.steps[0].command_line(), "cargo fmt --all -- --check");
}

/// AGENTS.md: each `semantic-*` feature compiles alone. A new one must be
/// added to the feature matrix.
#[test]
fn every_semantic_feature_is_in_the_feature_matrix() {
    let manifest = std::fs::read_to_string(crate::workspace_root().join("Cargo.toml"))
        .expect("read Cargo.toml");
    let parsed: toml::Table = manifest.parse().expect("parse Cargo.toml");
    let features = parsed
        .get("features")
        .and_then(toml::Value::as_table)
        .expect("[features]");
    let checked: HashSet<&str> = FEATURE_CHECKS
        .iter()
        .flat_map(|(_, args)| args.iter())
        .flat_map(|a| a.split(','))
        .collect();
    for name in features.keys().filter(|k| k.starts_with("semantic-")) {
        assert!(
            checked.contains(name.as_str()),
            "feature {name} is not in FEATURE_CHECKS"
        );
    }
}

#[test]
fn feature_matrix_names_only_real_features() {
    let manifest = std::fs::read_to_string(crate::workspace_root().join("Cargo.toml"))
        .expect("read Cargo.toml");
    let parsed: toml::Table = manifest.parse().expect("parse Cargo.toml");
    let features = parsed
        .get("features")
        .and_then(toml::Value::as_table)
        .expect("[features]");
    for (label, args) in FEATURE_CHECKS {
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            if *arg == "--features" {
                let list = it.next().expect("--features takes a value");
                for name in list.split(',') {
                    assert!(
                        features.contains_key(name),
                        "{label}: unknown feature {name}"
                    );
                }
            }
        }
    }
}

#[test]
fn nightly_steps_use_the_rustup_proxy() {
    for name in ["nightly", "miri"] {
        for step in find(name).expect("lane").steps {
            assert_eq!(step.args[0], "+nightly", "{name}/{}", step.id);
        }
    }
}

#[test]
fn informational_lanes_never_fail_on_their_checks() {
    assert!(
        find("docs-quality")
            .expect("lane")
            .steps
            .iter()
            .all(|s| s.allow_failure),
        "docs-quality must stay informational"
    );
}

/// With tolerated failures the Miri job was green every night while its first
/// test aborted the run, so no test had finished.
#[test]
fn nightly_and_miri_fail_when_their_checks_fail() {
    for name in ["nightly", "miri"] {
        for step in find(name).expect("lane").steps {
            assert!(
                !step.allow_failure,
                "{name}/{} must not be tolerated",
                step.id
            );
        }
    }
}

/// Source files with `unsafe` code that Miri cannot interpret, and why.
const MIRI_CANNOT_RUN: &[(&str, &str)] = &[
    ("src/daemon_lock.rs", "calls libc::kill"),
    ("src/index/vector/hnsw.rs", "calls usearch, a C++ library"),
    (
        "src/storage/index_persistence/graph.rs",
        "maps a file into memory",
    ),
    (
        "src/storage/wal/flush_coordinator.rs",
        "test-only: turns a socket into a file",
    ),
    (
        "src/storage/wal/segment_reader.rs",
        "maps a file into memory",
    ),
];

/// Every `.rs` file under `dir` that is not test code.
fn production_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read dir") {
        let path = entry.expect("entry").path();
        let name = path
            .file_name()
            .expect("name")
            .to_string_lossy()
            .into_owned();
        if path.is_dir() {
            if name != "tests" {
                production_sources(&path, out);
            }
        } else if name.ends_with(".rs") && name != "tests.rs" && !name.ends_with("_tests.rs") {
            out.push(path);
        }
    }
}

/// True when a line of `text` that is not a comment uses the `unsafe` keyword.
fn has_unsafe_code(text: &str) -> bool {
    text.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .any(|l| {
            ["unsafe {", "unsafe fn", "unsafe impl", "unsafe extern"]
                .iter()
                .any(|k| l.contains(k))
        })
}

#[test]
fn every_unsafe_file_is_in_the_miri_lane_or_excused() {
    let root = crate::workspace_root();
    let mut files = Vec::new();
    production_sources(&root.join("src"), &mut files);
    let found: BTreeSet<String> = files
        .iter()
        .filter(|f| has_unsafe_code(&std::fs::read_to_string(f).expect("read source")))
        .map(|f| {
            f.strip_prefix(&root)
                .expect("under root")
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    let listed: BTreeSet<String> = MIRI_MODULES
        .iter()
        .map(|(_, _, file)| (*file).to_owned())
        .chain(MIRI_CANNOT_RUN.iter().map(|(file, _)| (*file).to_owned()))
        .collect();
    assert_eq!(
        found, listed,
        "list each file with unsafe code in MIRI_MODULES, or in MIRI_CANNOT_RUN with the reason"
    );
}

/// A filter that matches no test passes with "0 passed", so tie each filter
/// to the module's test file.
#[test]
fn every_miri_filter_names_a_module_with_tests() {
    let root = crate::workspace_root();
    for (id, filter, file) in MIRI_MODULES {
        let module = file.trim_start_matches("src/").trim_end_matches(".rs");
        assert_eq!(*filter, format!("{}::", module.replace('/', "::")), "{id}");
        let tests = root.join("src").join(module).join("tests.rs");
        let text = std::fs::read_to_string(&tests)
            .unwrap_or_else(|e| panic!("{id}: {}: {e}", tests.display()));
        assert!(
            text.contains("#[test]"),
            "{id}: {} has no test",
            tests.display()
        );
    }
}

#[test]
fn command_line_quotes_what_a_shell_would_split() {
    let step = Step::cargo("x", "x", &["doc", "--cfg docsrs", "it's"]).env("A", "b c");
    assert_eq!(
        step.command_line(),
        "A='b c' cargo doc '--cfg docsrs' 'it'\\''s'"
    );
    let xt = Step::xtask("y", "y", &["coverage", "lines"]);
    assert_eq!(xt.command_line(), "cargo xtask coverage lines");
}
