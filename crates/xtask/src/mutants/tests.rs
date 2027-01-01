use super::*;

#[test]
fn a_diff_that_fits_runs_every_shard() {
    for (mutants, shards) in [(0, 0), (1, 1), (7, 1), (8, 2), (175, 25)] {
        let plan = pr_shards(mutants);
        assert_eq!(plan.of, shards, "{mutants} mutants");
        assert_eq!(plan.run, (0..shards).collect::<Vec<_>>());
        assert_eq!(plan.skipped, 0);
    }
}

#[test]
fn a_large_diff_runs_an_even_sample() {
    for mutants in [176, 177, 350, 796, 5_000] {
        let plan = pr_shards(mutants);
        assert_eq!(plan.run.len(), PR_MAX_SHARDS, "{mutants} mutants");
        assert!(plan.run.iter().all(|i| *i < plan.of));
        // No two gaps differ by more than one, and no shard runs twice.
        let gaps: Vec<usize> = plan.run.windows(2).map(|w| w[1] - w[0]).collect();
        let (min, max) = (gaps.iter().min().unwrap(), gaps.iter().max().unwrap());
        assert!(*min >= 1 && max - min <= 1, "{gaps:?}");

        let sizes: Vec<usize> = plan
            .run
            .iter()
            .map(|shard| (0..mutants).filter(|m| m % plan.of == *shard).count())
            .collect();
        assert!(sizes.iter().all(|n| *n <= PR_MUTANTS_PER_SHARD));
        assert_eq!(plan.skipped, mutants - sizes.iter().sum::<usize>());
    }
    assert_eq!(pr_shards(796).of, 114);
}

#[test]
fn matrix_lists_every_shard() {
    assert_eq!(matrix(&[]), "[]");
    assert_eq!(matrix(&[0, 4, 9]), "[0,4,9]");
}

#[test]
fn weekly_rotation_walks_every_shard() {
    assert_eq!(epoch_week(0), 0);
    assert_eq!(epoch_week(604_799), 0);
    assert_eq!(epoch_week(604_800), 1);
    let mut seen = std::collections::BTreeSet::new();
    for week in 0..ROTATION_WEEKS {
        let start = start_shard(week);
        for idx in 0..JOBS_PER_WEEK {
            seen.insert(rotating_shard(start, idx));
        }
    }
    assert_eq!(seen.len() as u64, TOTAL_SHARDS);
    assert_eq!(seen.last(), Some(&(TOTAL_SHARDS - 1)));
    assert_eq!(start_shard(ROTATION_WEEKS), start_shard(0));
}

/// Neighbors in the mutant list are in one function. A week that ran adjacent
/// shards would test runs of `JOBS_PER_WEEK` neighbors in a few files.
#[test]
fn a_week_is_an_even_sample_of_the_mutant_list() {
    for week in [0, 1, 2_973, ROTATION_WEEKS - 1] {
        let start = start_shard(week);
        let mut picked: Vec<u64> = (0..JOBS_PER_WEEK)
            .map(|idx| rotating_shard(start, idx))
            .flat_map(|shard| (shard..5_000).step_by(usize::try_from(TOTAL_SHARDS).unwrap()))
            .collect();
        picked.sort_unstable();
        assert!(
            picked.windows(2).all(|w| w[1] - w[0] == ROTATION_WEEKS),
            "week {week}: {picked:?}"
        );
    }
}

/// The tree has 28,547 mutants (2026-12-28, Issue #4268), and the slowest runner
/// took 558 s for each after a baseline of 32 minutes with setup.
#[test]
fn a_weekly_shard_fits_the_job_limit() {
    let per_shard = 28_547_u64.div_ceil(TOTAL_SHARDS);
    let minutes = 32 + (per_shard * 558).div_ceil(60);
    assert!(minutes <= 350 - 60, "{per_shard} mutants: {minutes} min");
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
    assert!(summary.starts_with(&format!(
        "## Mutation sample shard 7 of {TOTAL_SHARDS} (job 1)"
    )));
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
