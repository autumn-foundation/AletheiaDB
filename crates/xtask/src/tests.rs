//! The workflows and xtask must agree: every `cargo xtask` call a workflow
//! makes parses, every lane it names exists, and every matrix that mirrors a
//! constant here lists the same values.

use clap::{CommandFactory, Parser};

use super::*;

fn workflows() -> Vec<(String, String)> {
    let dir = workspace_root().join(".github/workflows");
    let mut out: Vec<(String, String)> = std::fs::read_dir(&dir)
        .expect("read workflows")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "yml"))
        .map(|p| {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            (name, std::fs::read_to_string(&p).expect("read workflow"))
        })
        .collect();
    out.sort();
    out
}

/// Each `cargo xtask ...` command line in the workflows, with `${{ }}`
/// expressions and `$VAR` words replaced by a placeholder value.
fn xtask_calls() -> Vec<(String, Vec<String>)> {
    let mut calls = Vec::new();
    for (file, text) in workflows() {
        for line in text.lines() {
            if line.trim_start().starts_with('#') {
                continue;
            }
            // `cargo xtask ...` or `cargo +toolchain xtask ...`.
            let Some(at) = line.find("cargo ") else {
                continue;
            };
            let rest = &line[at + "cargo ".len()..];
            let rest = match rest.strip_prefix('+') {
                Some(r) => r.split_once(' ').map_or("", |(_, tail)| tail),
                None => rest,
            };
            let Some(cmd) = rest.strip_prefix("xtask ") else {
                continue;
            };
            let mut cmd = cmd.to_owned();
            while let Some(start) = cmd.find("${{") {
                let end = cmd[start..].find("}}").map_or(cmd.len(), |e| start + e + 2);
                cmd.replace_range(start..end, "1");
            }
            let words: Vec<String> = cmd
                .split_whitespace()
                .map(|w| w.trim_matches('"'))
                // A shell variable stands for a value, as `${{ }}` does.
                .map(|w| {
                    if w.starts_with('$') {
                        "1".to_owned()
                    } else {
                        w.to_owned()
                    }
                })
                .collect();
            calls.push((file.clone(), words));
        }
    }
    calls
}

#[test]
fn the_cli_definition_is_consistent() {
    Cli::command().debug_assert();
}

#[test]
fn every_workflow_xtask_call_parses() {
    let calls = xtask_calls();
    assert!(calls.len() > 20, "found only {} xtask calls", calls.len());
    for (file, words) in calls {
        let argv = std::iter::once("xtask".to_owned()).chain(words.iter().cloned());
        if let Err(err) = Cli::try_parse_from(argv) {
            panic!(
                "{file}: `cargo xtask {}` does not parse:\n{err}",
                words.join(" ")
            );
        }
    }
}

#[test]
fn every_lane_a_workflow_names_exists_and_every_lane_is_used() {
    let calls = xtask_calls();
    let named: Vec<&str> = calls
        .iter()
        .filter(|(_, w)| w.first().is_some_and(|c| c == "ci"))
        .filter_map(|(_, w)| w.get(1).map(String::as_str))
        .collect();
    for lane in &named {
        assert!(
            lanes::find(lane).is_some(),
            "workflow runs unknown lane {lane}"
        );
    }
    for lane in lanes::all() {
        assert!(
            named.contains(&lane.name),
            "lane {} is in no workflow",
            lane.name
        );
    }
}

fn matrix_list(text: &str, key: &str) -> Vec<String> {
    let line = text
        .lines()
        .find(|l| l.trim_start().starts_with(&format!("{key}: [")))
        .unwrap_or_else(|| panic!("no `{key}: [...]` matrix"));
    let inner = line
        .split_once('[')
        .and_then(|(_, r)| r.split_once(']'))
        .map(|(l, _)| l)
        .unwrap_or_default();
    inner.split(',').map(|s| s.trim().to_owned()).collect()
}

#[test]
fn weekly_mutants_matrix_matches_jobs_per_week() {
    let text = std::fs::read_to_string(workspace_root().join(".github/workflows/mutants.yml"))
        .expect("mutants.yml");
    let idx = matrix_list(&text, "idx");
    let want: Vec<String> = (0..mutants::JOBS_PER_WEEK).map(|i| i.to_string()).collect();
    assert_eq!(idx, want);
    assert!(
        text.contains(&format!("--expected-shards {}", mutants::JOBS_PER_WEEK)),
        "the weekly summarize step must expect JOBS_PER_WEEK shards"
    );
}

#[test]
fn fuzz_matrix_matches_the_targets() {
    let text = std::fs::read_to_string(workspace_root().join(".github/workflows/fuzz.yml"))
        .expect("fuzz.yml");
    for target in fuzz::TARGETS {
        assert!(
            text.contains(&format!("- {target}")),
            "fuzz.yml lacks {target}"
        );
    }
}

#[test]
fn no_workflow_calls_a_ported_script() {
    for (file, text) in workflows() {
        for gone in [
            "mutants_gate.py",
            "test_mutants_gate.py",
            "uncovered_functions.py",
            "uncovered_lines.py",
            "docker-smoke.sh",
            "just check-features",
        ] {
            assert!(!text.contains(gone), "{file} still calls {gone}");
        }
    }
}

#[test]
fn docs_redirect_points_at_the_crate() {
    assert!(DOCS_REDIRECT.contains("url=aletheiadb/index.html"));
}

#[test]
fn workspace_root_holds_the_root_manifest() {
    assert!(workspace_root().join("Cargo.toml").is_file());
    assert!(workspace_root().join("crates/xtask/Cargo.toml").is_file());
}

/// The `(target, artifact_name)` pairs of a workflow's release matrix.
fn release_matrix(file: &str) -> Vec<(String, String)> {
    let text = std::fs::read_to_string(workspace_root().join(".github/workflows").join(file))
        .expect("read workflow");
    let value = |line: &str, key: &str| {
        line.trim_start()
            .strip_prefix(key)
            .map(|v| v.trim().to_owned())
    };
    let mut pairs = Vec::new();
    let mut target = None;
    for line in text.lines() {
        if let Some(t) = value(line, "target:") {
            target = Some(t);
        } else if let Some(name) = value(line, "artifact_name:") {
            pairs.push((target.take().expect("target before artifact_name"), name));
        }
    }
    pairs
}

#[test]
fn release_and_edge_ship_the_same_targets() {
    let want: Vec<(String, String)> = release::RELEASE_TARGETS
        .iter()
        .map(|(t, n)| ((*t).to_owned(), (*n).to_owned()))
        .collect();
    for file in ["release.yml", "edge.yml"] {
        assert_eq!(release_matrix(file), want, "{file} matrix");
    }
}

#[test]
fn edge_never_publishes_to_a_registry() {
    let text = std::fs::read_to_string(workspace_root().join(".github/workflows/edge.yml"))
        .expect("read edge.yml");
    for banned in [
        "cargo publish",
        "release publish",
        "CARGO_REGISTRY_TOKEN",
        "pypi-publish",
    ] {
        assert!(
            !text
                .lines()
                .any(|l| !l.trim_start().starts_with('#') && l.contains(banned)),
            "edge.yml must not use {banned}"
        );
    }
    // The PyPI job of the called wheel workflow runs only for a python-v* tag.
    let wheels =
        std::fs::read_to_string(workspace_root().join(".github/workflows/python-wheels.yml"))
            .expect("read python-wheels.yml");
    assert!(wheels.contains("if: startsWith(github.ref, 'refs/tags/python-v')"));
}
