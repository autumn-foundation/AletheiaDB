use std::collections::HashSet;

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

/// CLAUDE.md: each `semantic-*` feature compiles alone. A new one must be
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
    for name in ["docs-quality", "nightly"] {
        assert!(
            find(name)
                .expect("lane")
                .steps
                .iter()
                .all(|s| s.allow_failure),
            "{name} must stay informational"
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
