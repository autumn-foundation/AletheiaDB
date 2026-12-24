use super::*;

#[test]
fn shard_count_rounds_up_and_caps() {
    assert_eq!(shard_count(0), (0, false));
    assert_eq!(shard_count(1), (1, false));
    assert_eq!(shard_count(10), (1, false));
    assert_eq!(shard_count(11), (2, false));
    assert_eq!(shard_count(200), (20, false));
    assert_eq!(shard_count(201), (20, true));
}

#[test]
fn matrix_lists_every_shard() {
    assert_eq!(matrix(0), "[]");
    assert_eq!(matrix(3), "[0,1,2]");
}

#[test]
fn weekly_rotation_walks_every_shard() {
    assert_eq!(epoch_week(0), 0);
    assert_eq!(epoch_week(604_799), 0);
    assert_eq!(epoch_week(604_800), 1);
    let mut seen = std::collections::BTreeSet::new();
    for week in 0..(TOTAL_SHARDS / JOBS_PER_WEEK) {
        let start = start_shard(week);
        for idx in 0..JOBS_PER_WEEK {
            seen.insert(rotating_shard(start, idx));
        }
    }
    assert_eq!(seen.len() as u64, TOTAL_SHARDS);
    assert_eq!(rotating_shard(90, 11), 5);
}

#[test]
fn only_result_codes_count_as_results() {
    for code in [0, 2, 3] {
        assert!(is_result_exit(code));
    }
    for code in [1, 4, 5, 6, 70, -1] {
        assert!(!is_result_exit(code));
    }
}

#[test]
fn check_jobs_requires_plan_and_shards() {
    assert!(check_jobs("success", "0", "skipped").is_ok());
    assert!(check_jobs("success", "2", "success").is_ok());
    assert!(check_jobs("failure", "0", "skipped").is_err());
    let err = check_jobs("success", "2", "cancelled").expect_err("shards");
    assert!(err.to_string().contains("every shard must finish"));
}

#[test]
fn touch_outcomes_creates_empty_files_and_keeps_existing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path().join("mutants.out");
    std::fs::create_dir_all(&out).expect("mkdir");
    std::fs::write(out.join("caught.txt"), "a\n").expect("write");
    touch_outcomes(&out).expect("touch");
    for name in OUTCOME_FILES {
        assert!(out.join(name).is_file(), "{name}");
    }
    assert_eq!(
        std::fs::read_to_string(out.join("caught.txt")).expect("read"),
        "a\n"
    );
    let summary = shard_summary(&out, 7, 1);
    assert!(summary.starts_with("## Mutation sample shard 7 of 96 (job 1)"));
    assert!(summary.contains("- caught: **1**"));
    assert!(summary.contains("- missed: **0**"));
}

#[test]
fn base_ref_prefers_explicit_then_trunk() {
    assert_eq!(base_ref(Some("dev")), "dev");
}

#[test]
fn features_name_real_features_and_compile_the_embedding_tools() {
    let manifest = std::fs::read_to_string(crate::workspace_root().join("Cargo.toml"))
        .expect("root Cargo.toml");
    // Line by line, so CRLF checkouts parse too.
    let features: Vec<&str> = manifest
        .lines()
        .map(str::trim_end)
        .skip_while(|line| *line != "[features]")
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .collect();
    assert!(!features.is_empty(), "[features] table");
    for feature in FEATURES.split(',') {
        assert!(
            features
                .iter()
                .any(|line| line.starts_with(&format!("{feature} ="))),
            "{feature} is not a feature of the root package"
        );
    }
    // The MCP embedding tools, fused `find_similar` and the semantic-search
    // tools are gated on these; without them every mutant in that code survives.
    for gated in ["embeddings", "semantic-retrieval-fusion", "semantic-search"] {
        assert!(FEATURES.split(',').any(|f| f == gated), "{gated}");
    }
}
