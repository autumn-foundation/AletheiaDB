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

/// `edge.yml` sets `EDGE_FORCE` from an input that a scheduled run does not
/// have, so the variable is set but empty.
#[test]
fn an_empty_edge_force_means_false() {
    const CHILD: &str = "XTASK_TEST_EDGE_FORCE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let want = std::env::var("EDGE_FORCE").is_ok_and(|v| v == "true");
        let cli = Cli::try_parse_from(["xtask", "release", "edge", "plan"])
            .unwrap_or_else(|err| panic!("does not parse:\n{err}"));
        let Command::Release(ReleaseCmd::Edge(EdgeCmd::Plan { force })) = cli.command else {
            panic!("parsed as another command");
        };
        assert_eq!(force, want);
        return;
    }
    // The variable is process-wide, so each value gets its own process.
    for value in ["", "false", "true"] {
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "tests::an_empty_edge_force_means_false"])
            .env(CHILD, "1")
            .env("EDGE_FORCE", value)
            .status()
            .expect("run the test binary");
        assert!(status.success(), "EDGE_FORCE={value:?}");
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

/// A lockfile the `audit` lane skips ships unscanned: `python/Cargo.lock`
/// carried six RustSec vulnerabilities while CI scanned only the root one.
#[test]
fn audit_lane_scans_every_committed_lockfile() {
    let out = std::process::Command::new("git")
        .args(["ls-files", "--", "Cargo.lock", "*/Cargo.lock"])
        .current_dir(workspace_root())
        .output()
        .expect("run git ls-files");
    assert!(out.status.success(), "git ls-files failed");
    let mut committed: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    committed.sort();
    let mut audited: Vec<String> = lanes::AUDITED_LOCKFILES
        .iter()
        .map(|l| (*l).to_owned())
        .collect();
    audited.sort();
    assert_eq!(
        committed, audited,
        "AUDITED_LOCKFILES must list every committed Cargo.lock"
    );

    let lane = lanes::find("audit").expect("audit lane");
    let scanned: Vec<&str> = lane
        .steps
        .iter()
        .filter_map(|s| {
            s.args
                .iter()
                .position(|a| a == "--file")
                .and_then(|i| s.args.get(i + 1))
        })
        .map(String::as_str)
        .collect();
    assert_eq!(scanned, lanes::AUDITED_LOCKFILES);
}

/// Without this step a lockfile that contradicts `Cargo.toml` merges green
/// (#3931, #3932) and the `--locked` image build fails on trunk.
#[test]
fn audit_lane_checks_the_lockfiles_are_current() {
    let lane = lanes::find("audit").expect("audit lane");
    let first = lane.steps.first().expect("a step");
    assert_eq!(first.command_line(), "cargo xtask lockfiles");
    assert!(!first.allow_failure);
    assert!(Cli::try_parse_from(["cargo xtask", "lockfiles"]).is_ok());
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
fn the_linux_archive_is_built_on_a_named_ubuntu() {
    // `ubuntu-latest` moves to a newer glibc, and the binary then stops
    // working on the systems before it (`release::MAX_GLIBC`).
    for file in ["release.yml", "edge.yml"] {
        let text = std::fs::read_to_string(workspace_root().join(".github/workflows").join(file))
            .expect("read workflow");
        let entry = "- os: ubuntu-24.04\n            target: x86_64-unknown-linux-gnu";
        assert!(text.replace("\r\n", "\n").contains(entry), "{file}");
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

/// Each `actions/cache` step that caches `target`, as (workflow, job, key
/// template, step `if:` condition).
fn target_caches() -> Vec<(String, String, String, Option<String>)> {
    let mut out = Vec::new();
    for (file, text) in workflows() {
        let mut job = String::new();
        let mut in_jobs = false;
        let mut step_if: Option<String> = None;
        let mut caching_target = false;
        for line in text.lines() {
            if line.starts_with("jobs:") {
                in_jobs = true;
                continue;
            }
            let t = line.trim();
            // A job id is a two-space-indented `id:` line under `jobs:`.
            if in_jobs
                && line.starts_with("  ")
                && !line.starts_with("   ")
                && t.ends_with(':')
                && !t.contains(' ')
            {
                job = t.trim_end_matches(':').to_owned();
            }
            if t.starts_with("- name:") || t.starts_with("- uses:") {
                step_if = None;
                caching_target = false;
            }
            if let Some(cond) = t.strip_prefix("if:") {
                step_if = Some(cond.trim().to_owned());
            }
            if t == "path: target" {
                caching_target = true;
            }
            if caching_target && let Some(key) = t.strip_prefix("key:") {
                out.push((
                    file.clone(),
                    job.clone(),
                    key.trim().to_owned(),
                    step_if.clone(),
                ));
                caching_target = false;
            }
        }
    }
    out
}

/// A `target` cache key names one job's build (one toolchain, one feature
/// set). Before this rule six jobs in four workflows shared
/// `<os>-v2-cargo-build-target-<lock>`: the first job to save won, the rest
/// restored a target dir they rebuilt from scratch, and the 60-second demo
/// restored the ~20 GB test-suite target onto a runner with no room for it
/// (`No space left on device`, Quickstart TTFQ on trunk fa9e3d7).
#[test]
fn cache_keys_are_per_job() {
    // Jobs that run the same build may share a key. Each entry is a key
    // template and the (workflow, job) pairs allowed to use it.
    let shared: &[(&str, &[(&str, &str)])] = &[(
        "${{ runner.os }}-cargo-build-mcpbench-${{ hashFiles('**/Cargo.lock') }}",
        &[
            ("benchmark.yml", "mcp-roundtrip-nightly"),
            ("benchmark.yml", "mcp-roundtrip-smoke"),
        ],
    )];
    let caches = target_caches();
    assert!(caches.len() >= 8, "found only {caches:?}");
    let mut by_key: std::collections::BTreeMap<&str, Vec<(&str, &str)>> =
        std::collections::BTreeMap::new();
    for (file, job, key, _) in &caches {
        by_key
            .entry(key.as_str())
            .or_default()
            .push((file.as_str(), job.as_str()));
    }
    for (key, users) in &by_key {
        if users.len() < 2 {
            continue;
        }
        let allowed = shared.iter().find(|(k, _)| k == key).map(|(_, u)| *u);
        assert_eq!(
            allowed.map(<[_]>::to_vec),
            Some(users.clone()),
            "target cache key {key} is shared by {users:?}; give each job its own key"
        );
    }
    // The test matrix runs two toolchains, and a target dir from one rustc is
    // useless to the other, so the key must name the toolchain.
    let test_keys: Vec<_> = caches
        .iter()
        .filter(|(f, j, _, _)| f == "ci.yml" && j == "test")
        .collect();
    assert_eq!(test_keys.len(), 1, "{test_keys:?}");
    let (_, _, key, cond) = test_keys[0];
    assert!(key.contains("matrix.rust"), "ci.yml test key {key}");
    assert_eq!(
        cond.as_deref(),
        Some("runner.os == 'macOS'"),
        "the Windows and Linux test cells must not save their target cache"
    );
}
