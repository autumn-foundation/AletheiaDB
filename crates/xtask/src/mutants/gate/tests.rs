//! Ported from the Python gate's unit tests: the same cases, the same
//! verdicts.

use std::path::{Path, PathBuf};

use super::*;

const GOOD: Config = Config {
    threshold: 60.0,
    min_mutants: 10,
};

fn config(threshold: f64) -> Config {
    Config {
        threshold,
        min_mutants: 10,
    }
}

/// A `mutants.out`-style directory with `n` synthetic lines per file. With
/// `omit_empty`, a zero-count file is not created at all.
fn write_out(
    dir: &Path,
    caught: usize,
    missed: usize,
    timeout: usize,
    unviable: usize,
    omit_empty: bool,
) {
    std::fs::create_dir_all(dir).expect("mkdir");
    for (name, count) in [
        ("caught.txt", caught),
        ("missed.txt", missed),
        ("timeout.txt", timeout),
        ("unviable.txt", unviable),
    ] {
        if omit_empty && count == 0 {
            continue;
        }
        let stem = name.trim_end_matches(".txt");
        let body: String = (0..count)
            .map(|i| format!("src/fake.rs:{i}:1: replace thing_{stem}_{i} with ()\n"))
            .collect();
        std::fs::write(dir.join(name), body).expect("write");
    }
}

/// The `mutants.json` cargo-mutants writes when it starts: the shard's list.
fn write_planned(dir: &Path, planned: usize) {
    let list = vec![serde_json::json!({"name": "m"}); planned];
    let body = serde_json::to_string(&list).expect("json");
    std::fs::write(dir.join(MUTANTS_LIST), body).expect("write");
}

fn single(dir: &Path) -> Input {
    Input::Single {
        dir: dir.to_path_buf(),
        allow_missing: false,
    }
}

fn shards(dir: &Path, expected: Option<usize>) -> Input {
    Input::Shards {
        dir: dir.to_path_buf(),
        expected,
    }
}

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let t = tempfile::tempdir().expect("tempdir");
    let p = t.path().to_path_buf();
    (t, p)
}

#[test]
fn zero_mutants_passes() {
    let (_t, p) = tmp();
    write_out(&p.join("m"), 0, 0, 0, 0, false);
    let v = gate(&single(&p.join("m")), GOOD).expect("gate");
    assert!(v.pass);
    assert!(v.markdown.to_lowercase().contains("no mutants"));
    assert!(v.markdown.contains("PASS"));
}

#[test]
fn below_min_mutants_does_not_fail() {
    let (_t, p) = tmp();
    write_out(&p, 2, 3, 0, 0, false);
    let v = gate(&single(&p), GOOD).expect("gate");
    assert!(v.pass);
    assert!(v.markdown.contains("min_mutants"));
}

#[test]
fn score_exactly_equal_threshold_passes() {
    let (_t, p) = tmp();
    write_out(&p, 6, 4, 0, 0, false);
    let v = gate(&single(&p), GOOD).expect("gate");
    assert!(v.pass);
    assert!(v.markdown.contains("60.0"));
}

#[test]
fn score_below_threshold_fails_and_lists_missed() {
    let (_t, p) = tmp();
    write_out(&p, 5, 5, 0, 0, false);
    let v = gate(&single(&p), GOOD).expect("gate");
    assert!(!v.pass);
    assert!(v.markdown.contains("FAIL"));
    assert!(v.markdown.contains("thing_missed_0"));
}

#[test]
fn exact_threshold_pathological_float_ratio_passes() {
    // 29/50 is exactly 58%, but 29/50*100 is 57.99999999999999 in floats.
    let (_t, p) = tmp();
    write_out(&p, 29, 21, 0, 0, false);
    let v = gate(&single(&p), config(58.0)).expect("gate");
    assert!(v.pass, "{}", v.markdown);
    assert!(v.markdown.contains("58.00"));
}

#[test]
fn pathological_ratio_against_other_thresholds() {
    let (_t, p) = tmp();
    write_out(&p, 29, 21, 0, 0, false);
    for (threshold, pass) in [(57.0, true), (29.0, true), (58.5, false)] {
        assert_eq!(
            gate(&single(&p), config(threshold)).expect("gate").pass,
            pass,
            "threshold {threshold}"
        );
    }
}

#[test]
fn timeout_counts_toward_caught() {
    let (_t, p) = tmp();
    write_out(&p, 5, 3, 2, 0, false);
    let v = gate(&single(&p), GOOD).expect("gate");
    assert!(v.pass);
    assert!(v.markdown.contains("70.0"));
}

#[test]
fn unviable_excluded_from_denominator() {
    let (_t, p) = tmp();
    write_out(&p, 6, 4, 0, 100, false);
    let v = gate(&single(&p), GOOD).expect("gate");
    assert!(v.pass);
    assert!(v.markdown.contains("60.0"));
}

#[test]
fn missing_outcome_files_tolerated_if_dir_has_one() {
    let (_t, p) = tmp();
    write_out(&p, 12, 0, 0, 0, true);
    let v = gate(&single(&p), GOOD).expect("gate");
    assert!(v.pass);
    assert!(v.markdown.contains("100.0"));
}

#[test]
fn missing_dir_is_an_error_unless_allowed() {
    let (_t, p) = tmp();
    assert!(gate(&single(&p.join("nope")), GOOD).is_err());
    let allowed = Input::Single {
        dir: p.join("nope"),
        allow_missing: true,
    };
    let v = gate(&allowed, GOOD).expect("gate");
    assert!(v.pass);
    assert!(v.markdown.to_lowercase().contains("no mutants"));
}

#[test]
fn allow_missing_rejects_an_existing_non_directory() {
    let (_t, p) = tmp();
    let bogus = p.join("mutants.out");
    std::fs::write(&bogus, "i am not a directory\n").expect("write");
    let input = Input::Single {
        dir: bogus,
        allow_missing: true,
    };
    assert!(gate(&input, GOOD).is_err());
}

#[test]
fn missed_list_truncated_at_200_lines() {
    let (_t, p) = tmp();
    write_out(&p, 1, 250, 0, 0, false);
    let v = gate(&single(&p), config(99.0)).expect("gate");
    assert!(!v.pass);
    assert!(v.markdown.contains("thing_missed_199 "));
    assert!(!v.markdown.contains("thing_missed_200 "));
    assert!(v.markdown.contains("and 50 more"));
    assert!(v.markdown.contains("artifact"));
}

#[test]
fn config_rejects_unknown_keys_bad_toml_and_missing_values() {
    let path = Path::new("gate.toml");
    let err = Config::parse(
        "threshold = 60.0\nmin_mutants = 10\ntreshold = 90.0\n",
        path,
    )
    .expect_err("unknown key");
    assert!(err.to_string().contains("treshold"), "{err}");
    assert!(Config::parse("threshold = [not valid toml\n", path).is_err());
    assert!(Config::parse("min_mutants = 10\n", path).is_err());
    assert!(Config::parse("threshold = 60.0\n", path).is_err());
    assert!(Config::parse("threshold = 101\nmin_mutants = 1\n", path).is_err());
    assert!(Config::parse("threshold = 60\nmin_mutants = -1\n", path).is_err());
    assert!(Config::parse("threshold = true\nmin_mutants = 1\n", path).is_err());
    assert_eq!(
        Config::parse("threshold = 60\nmin_mutants = 10\n", path).expect("ok"),
        GOOD
    );
}

#[test]
fn the_committed_config_is_valid() {
    let path = crate::workspace_root().join(".github/mutants-gate.toml");
    Config::load(&path).expect("committed gate config");
}

#[test]
fn dir_without_any_outcome_files_is_an_error() {
    let (_t, p) = tmp();
    std::fs::write(p.join("unrelated.log"), "hello\n").expect("write");
    assert!(gate(&single(&p), GOOD).is_err());
}

fn make_weekly(root: &Path) -> PathBuf {
    let s = root.join("shards");
    write_out(&s.join("mutants-weekly-shard-0"), 10, 5, 0, 0, false);
    write_out(
        &s.join("mutants-weekly-shard-1/mutants.out"),
        20,
        5,
        5,
        3,
        false,
    );
    write_out(&s.join("mutants-weekly-shard-2"), 30, 10, 0, 0, true);
    write_planned(&s.join("mutants-weekly-shard-0"), 15);
    write_planned(&s.join("mutants-weekly-shard-1/mutants.out"), 33);
    write_planned(&s.join("mutants-weekly-shard-2"), 40);
    s
}

#[test]
fn summarize_aggregates_shards_and_writes_files() {
    let (_t, p) = tmp();
    let s = make_weekly(&p);
    let sum = summarize(&s, GOOD, None, None).expect("summarize");
    // caught 60, timeout 5, missed 20 -> 65/85 = 76.5%
    assert!(sum.markdown.contains("76.5"), "{}", sum.markdown);
    assert!(sum.markdown.contains("mutants-weekly-shard-2"));
    assert!(!sum.markdown.contains("PARTIAL"));
    write_summary_files(&s, &sum).expect("write");
    let data: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(s.join("score.json")).expect("read"))
            .expect("json");
    assert_eq!(data["caught"], 60);
    assert_eq!(data["timeout"], 5);
    assert_eq!(data["missed"], 20);
    assert_eq!(data["unviable"], 3);
    assert_eq!(data["viable"], 85);
    assert_eq!(data["shards"], 3);
    assert_eq!(data["week"], serde_json::Value::Null);
    let score = data["score"].as_f64().expect("score");
    assert!((score - 65.0 / 85.0 * 100.0).abs() < 0.01);
    let combined = std::fs::read_to_string(s.join("combined-missed.txt")).expect("read");
    assert_eq!(combined.lines().count(), 20);
}

#[test]
fn summarize_never_fails_on_a_low_score() {
    let (_t, p) = tmp();
    write_out(&p.join("s/s0"), 1, 99, 0, 0, false);
    let sum = summarize(&p.join("s"), GOOD, Some(2948), None).expect("summarize");
    assert!(sum.markdown.contains("below — informational"));
    assert_eq!(sum.score_json["week"], 2948);
}

#[test]
fn summarize_empty_dir_is_an_error() {
    let (_t, p) = tmp();
    std::fs::create_dir(p.join("s")).expect("mkdir");
    assert!(summarize(&p.join("s"), GOOD, None, None).is_err());
}

#[test]
fn summarize_marks_partial_and_skipped() {
    let (_t, p) = tmp();
    let s = make_weekly(&p);
    let sum = summarize(&s, GOOD, None, Some(12)).expect("summarize");
    assert!(sum.markdown.contains("PARTIAL"));
    assert_eq!(sum.score_json["partial"], true);
    assert_eq!(sum.score_json["expected_shards"], 12);

    let met = summarize(&s, GOOD, None, Some(3)).expect("summarize");
    assert_eq!(met.score_json["partial"], false);

    std::fs::create_dir(s.join("mutants-weekly-shard-3")).expect("mkdir");
    let skipped = summarize(&s, GOOD, None, Some(4)).expect("summarize");
    assert!(skipped.markdown.contains("PARTIAL"));
    assert!(skipped.markdown.contains("mutants-weekly-shard-3"));
    assert_eq!(
        skipped.score_json["skipped_shards"],
        serde_json::json!(["mutants-weekly-shard-3"])
    );
    assert_eq!(skipped.score_json["shards"], 3);
}

/// A job cancelled at its time limit still uploads outcome files.
#[test]
fn summarize_marks_a_shard_that_did_not_finish_as_partial() {
    let (_t, p) = tmp();
    let s = p.join("s");
    for (name, planned) in [("done", 10), ("stopped", 24)] {
        write_out(&s.join(name), 6, 2, 1, 1, false);
        write_planned(&s.join(name), planned);
    }
    let sum = summarize(&s, GOOD, None, Some(2)).expect("summarize");
    assert_eq!(sum.score_json["partial"], true);
    assert_eq!(
        sum.score_json["unfinished_shards"],
        serde_json::json!(["stopped"])
    );
    assert!(sum.markdown.contains("PARTIAL"), "{}", sum.markdown);
    assert!(sum.markdown.contains("stopped (10 of 24 mutants tested)"));
    assert!(!sum.markdown.contains("done ("));

    write_planned(&s.join("stopped"), 10);
    let sum = summarize(&s, GOOD, None, Some(2)).expect("summarize");
    assert_eq!(sum.score_json["partial"], false);
    assert_eq!(sum.score_json["unfinished_shards"], serde_json::json!([]));
    assert!(!sum.markdown.contains("PARTIAL"));
}

/// Without a readable list nothing shows that the shard finished.
#[test]
fn summarize_marks_a_shard_with_no_readable_list_as_partial() {
    let (_t, p) = tmp();
    let s = p.join("s");
    write_out(&s.join("s0"), 6, 2, 1, 1, false);
    for list in [None, Some("[{"), Some("{}")] {
        if let Some(text) = list {
            std::fs::write(s.join("s0").join(MUTANTS_LIST), text).expect("write");
        }
        let sum = summarize(&s, GOOD, None, Some(1)).expect("summarize");
        assert_eq!(sum.score_json["partial"], true, "{list:?}");
        assert!(sum.markdown.contains("s0 (10 of unknown mutants tested)"));
    }
}

fn make_pr(root: &Path) -> PathBuf {
    let s = root.join("pr-shards");
    write_out(&s.join("mutants-pr-shard-0"), 10, 5, 0, 0, false);
    write_out(
        &s.join("mutants-pr-shard-1/mutants.out"),
        20,
        5,
        5,
        3,
        false,
    );
    s
}

#[test]
fn shard_gate_sums_counts() {
    let (_t, p) = tmp();
    let v = gate(&shards(&make_pr(&p), Some(2)), GOOD).expect("gate");
    assert!(v.pass);
    assert!(v.markdown.contains("77.8"));
    assert!(v.markdown.contains("| Missed | 10 |"));
}

#[test]
fn shard_gate_fails_on_the_combined_score() {
    let (_t, p) = tmp();
    let s = p.join("pr-shards");
    write_out(&s.join("mutants-pr-shard-0"), 3, 4, 0, 0, false);
    write_out(&s.join("mutants-pr-shard-1"), 3, 4, 0, 0, false);
    let v = gate(&shards(&s, Some(2)), GOOD).expect("gate");
    assert!(!v.pass);
    assert!(v.markdown.contains("thing_missed_0"));
}

#[test]
fn a_missing_or_empty_shard_is_an_error() {
    let (_t, p) = tmp();
    let s = make_pr(&p);
    let err = gate(&shards(&s, Some(3)), GOOD).expect_err("missing shard");
    assert!(err.to_string().contains("expected 3"), "{err}");
    std::fs::create_dir(s.join("mutants-pr-shard-2")).expect("mkdir");
    let err = gate(&shards(&s, Some(3)), GOOD).expect_err("empty shard");
    assert!(err.to_string().contains("mutants-pr-shard-2"), "{err}");
}

#[test]
fn a_flattened_single_shard_download_is_one_shard() {
    let (_t, p) = tmp();
    let s = p.join("pr-shards");
    write_out(&s, 6, 0, 0, 2, false);
    std::fs::create_dir_all(s.join("log")).expect("mkdir");
    std::fs::write(s.join("log/baseline.log"), "ok\n").expect("write");
    std::fs::create_dir_all(s.join("diff")).expect("mkdir");
    let v = gate(&shards(&s, Some(1)), GOOD).expect("gate");
    assert!(v.pass);
    assert!(v.markdown.contains("| Caught | 6 |"));
    let err = gate(&shards(&s, Some(2)), GOOD).expect_err("one is not two");
    assert!(err.to_string().contains("expected 2"), "{err}");
}

#[test]
fn display_precision_near_the_threshold() {
    assert_eq!(fmt_score(None, None), "n/a");
    assert_eq!(fmt_score(Some(57.999_999), Some(58.0)), "58.00%");
    assert_eq!(fmt_score(Some(76.47), Some(60.0)), "76.5%");
    assert_eq!(fmt_threshold(58.0, Some(57.99)), "58.00%");
    assert_eq!(fmt_threshold(60.0, Some(70.0)), "60.0%");
    assert_eq!(missed_details(&[]), "");
}

#[test]
fn a_sample_is_named_in_the_report_and_does_not_change_the_verdict() {
    let (_t, p) = tmp();
    write_out(&p, 5, 5, 0, 0, false);
    let full = gate(&single(&p), GOOD).expect("gate");
    assert_eq!(full.clone().with_skipped(0), full);
    let sampled = full.clone().with_skipped(621);
    assert_eq!(sampled.pass, full.pass);
    assert!(sampled.markdown.starts_with(&full.markdown));
    assert!(sampled.markdown.contains("621 mutants were not tested"));
}
