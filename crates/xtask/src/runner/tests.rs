use std::path::Path;

use super::*;
use crate::lanes;

fn lane(keep_going: bool) -> Lane {
    let mut lane = lanes::find("lint").expect("lint lane");
    lane.keep_going = keep_going;
    lane
}

fn fail_on(id: &'static str) -> impl FnMut(&Path, &Step) -> Option<String> {
    move |_, step| (step.id == id).then(|| "exit code 1".to_owned())
}

#[test]
fn fail_fast_lane_stops_after_the_first_failure() {
    let mut log = Vec::new();
    let report = run_with(
        Path::new("."),
        &lane(false),
        &Selection::default(),
        false,
        Style::Plain,
        &mut log,
        fail_on("fmt"),
    )
    .expect("run");
    assert!(!report.passed());
    assert_eq!(
        report.rows[0].outcome,
        Outcome::Failed("exit code 1".into())
    );
    assert_eq!(report.rows[1].outcome, Outcome::NotRun);
}

#[test]
fn keep_going_lane_runs_every_step() {
    let mut log = Vec::new();
    let report = run_with(
        Path::new("."),
        &lane(true),
        &Selection::default(),
        false,
        Style::GitHub,
        &mut log,
        fail_on("fmt"),
    )
    .expect("run");
    assert_eq!(report.rows[1].outcome, Outcome::Passed);
    let text = String::from_utf8(log).expect("utf8");
    assert!(text.contains("::group::Check formatting (fmt)"));
    assert!(text.contains("::endgroup::"));
    assert!(text.contains("::error::Check formatting (fmt) failed: exit code 1"));
}

#[test]
fn tolerated_failure_does_not_fail_the_lane() {
    let lane = lanes::find("docs-quality").expect("lane");
    let mut log = Vec::new();
    let report = run_with(
        Path::new("."),
        &lane,
        &Selection::default(),
        false,
        Style::GitHub,
        &mut log,
        |_, _| Some("exit code 101".into()),
    )
    .expect("run");
    assert!(report.passed());
    assert!(
        String::from_utf8(log)
            .expect("utf8")
            .contains("::warning::")
    );
    assert!(
        report
            .markdown("docs-quality")
            .contains("failed (informational)")
    );
}

#[test]
fn selection_filters_and_rejects_unknown_ids() {
    let lane = lane(true);
    let only = Selection {
        only: vec!["clippy".into()],
        skip: vec![],
    };
    let ids: Vec<&str> = only
        .steps(&lane)
        .expect("steps")
        .iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(ids, ["clippy"]);
    let skip = Selection {
        only: vec![],
        skip: vec!["clippy".into()],
    };
    let ids: Vec<&str> = skip
        .steps(&lane)
        .expect("steps")
        .iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(ids, ["fmt"]);
    let typo = Selection {
        only: vec!["clipy".into()],
        skip: vec![],
    };
    let err = typo.steps(&lane).expect_err("unknown id");
    assert!(err.to_string().contains("no step `clipy`"), "{err}");
}

#[test]
fn dry_run_prints_commands_and_runs_nothing() {
    let mut log = Vec::new();
    let report = run_with(
        Path::new("."),
        &lane(true),
        &Selection::default(),
        true,
        Style::Plain,
        &mut log,
        |_, _| panic!("dry run must not execute"),
    )
    .expect("run");
    assert!(report.rows.is_empty());
    let text = String::from_utf8(log).expect("utf8");
    assert!(text.contains("cargo fmt --all -- --check"));
}

#[test]
fn markdown_lists_every_row() {
    let report = Report {
        rows: vec![
            Row {
                id: "a",
                title: "A".into(),
                outcome: Outcome::Passed,
                took: Duration::from_millis(1500),
            },
            Row {
                id: "b",
                title: "B".into(),
                outcome: Outcome::Failed("exit code 2".into()),
                took: Duration::ZERO,
            },
            Row {
                id: "c",
                title: "C".into(),
                outcome: Outcome::NotRun,
                took: Duration::ZERO,
            },
        ],
    };
    let md = report.markdown("x");
    assert!(md.contains("| `a` A | passed | 1.5s |"));
    assert!(md.contains("| `b` B | **failed**: exit code 2 | 0.0s |"));
    assert!(md.contains("| `c` C | not run | 0.0s |"));
}

#[test]
fn plus_toolchain_steps_use_the_rustup_proxy() {
    let step = lanes::find("nightly").expect("lane").steps[0].clone();
    let cmd = command(Path::new("."), &step).expect("command");
    assert!(cmd.to_string().starts_with("cargo +nightly"), "{cmd}");
}
