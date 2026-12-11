use super::*;

#[test]
fn bench_args_name_every_bench_with_the_ci_features() {
    assert_eq!(
        bench_args(PR_BENCHES).join(" "),
        "bench --features config-toml,observability,semantic-search,embeddings --bench performance_targets"
    );
    assert_eq!(
        bench_args(ALL_BENCHES)
            .iter()
            .filter(|a| *a == "--bench")
            .count(),
        ALL_BENCHES.len()
    );
}

/// Every bench the lists name is a `[[bench]]` in Cargo.toml.
#[test]
fn bench_lists_name_real_benches() {
    let manifest = std::fs::read_to_string(crate::workspace_root().join("Cargo.toml"))
        .expect("read Cargo.toml");
    let parsed: toml::Table = manifest.parse().expect("parse");
    let declared: Vec<&str> = parsed
        .get("bench")
        .and_then(toml::Value::as_array)
        .expect("[[bench]]")
        .iter()
        .filter_map(|b| b.get("name").and_then(toml::Value::as_str))
        .collect();
    for bench in ALL_BENCHES
        .iter()
        .chain(CURATED_BENCHES)
        .chain(&["mcp_round_trip"])
    {
        assert!(declared.contains(bench), "{bench} is not a [[bench]]");
    }
}

#[test]
fn suites_resolve() {
    assert_eq!(suite_benches("pr").expect("pr"), PR_BENCHES);
    assert_eq!(suite_benches("all").expect("all"), ALL_BENCHES);
    assert!(suite_benches("most").is_err());
}

#[test]
fn verify_criterion_needs_estimates() {
    let dir = tempfile::tempdir().expect("tempdir");
    let crit = dir.path().join("criterion");
    assert!(verify_criterion(&crit).is_err());
    std::fs::create_dir_all(crit.join("group/bench/new")).expect("mkdir");
    assert!(verify_criterion(&crit).is_err());
    std::fs::write(crit.join("group/bench/new/estimates.json"), "{}").expect("write");
    std::fs::create_dir_all(crit.join("g2/base")).expect("mkdir");
    std::fs::write(crit.join("g2/base/estimates.json"), "{}").expect("write");
    assert_eq!(verify_criterion(&crit).expect("verify"), 2);
}

#[test]
fn mcp_scales_set_their_gates() {
    let nightly = mcp_env("nightly").expect("nightly");
    assert!(nightly.contains(&("MCP_BENCH_ENFORCE_LATENCY", "1")));
    assert!(nightly.contains(&("MCP_BENCH_ENFORCE_RELATIVE", "1")));
    let smoke = mcp_env("smoke").expect("smoke");
    assert!(smoke.contains(&("MCP_BENCH_ENFORCE_LATENCY", "0")));
    assert!(
        !smoke
            .iter()
            .any(|(k, _)| *k == "MCP_BENCH_ENFORCE_RELATIVE")
    );
    assert!(mcp_env("huge").is_err());
}

#[test]
fn the_mcp_baseline_exists() {
    let nightly = mcp_env("nightly").expect("nightly");
    let (_, baseline) = nightly
        .iter()
        .find(|(k, _)| *k == "MCP_BENCH_BASELINE")
        .expect("baseline");
    assert!(crate::workspace_root().join(baseline).is_file());
}

#[test]
fn ldbc_args_skip_empty_options() {
    let opts = Ldbc {
        scale: "smoke".into(),
        iterations: 300,
        warmup: 30,
        out: "o.json".into(),
        vector_count: Some(String::new()),
        vector_dim: Some("64".into()),
        datagen_dir: None,
        gate_baseline: Some("b.json".into()),
    };
    assert_eq!(
        opts.args().join(" "),
        "run -p aletheia-bench-ldbc --release --bin ldbc-bench -- --scale smoke --iterations 300 --warmup 30 --out o.json --vector-dim 64 --check-gate --baseline b.json"
    );
}

#[test]
fn ldbc_summary_renders_the_table() {
    let results = serde_json::json!({
        "config": {"scale": "sf0.1", "source": "synthetic", "node_count": 10,
                   "edge_count": 20, "vector_count": 5, "vector_dim": 8,
                   "iterations": 200, "warmup": 20},
        "hardware": {"arch": "x86_64", "os": "linux", "logical_cpus": 4, "cpu_model": "Zen"},
        "disclaimer": "Not an LDBC result.",
        "operations": [{"key": "IS1", "description": "profile",
                        "stats": {"p50_us": 1.234, "p95_us": 2.0, "p99_us": 3.5}}]
    });
    let md = ldbc_summary(&results);
    assert!(md.starts_with("## LDBC-style results — sf0.1 (source: synthetic)"));
    assert!(md.contains("- hardware: x86_64 linux, 4 logical CPUs, Zen"));
    assert!(
        md.contains("| IS1 | profile | 1.23 | 2.00 | 3.50 | 5 |"),
        "{md}"
    );
    let empty = ldbc_summary(&serde_json::json!({}));
    assert!(empty.contains("— ? (source: ?)"));
}

#[test]
fn copy_tree_merges_and_excludes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let from = dir.path().join("from");
    std::fs::create_dir_all(from.join(".git")).expect("mkdir");
    std::fs::create_dir_all(from.join("sub")).expect("mkdir");
    std::fs::write(from.join(".git/HEAD"), "x").expect("write");
    std::fs::write(from.join("sub/a.txt"), "a").expect("write");
    std::fs::write(from.join("b.txt"), "b").expect("write");
    let to = dir.path().join("to");
    std::fs::create_dir_all(&to).expect("mkdir");
    std::fs::write(to.join("keep.txt"), "k").expect("write");
    copy_tree(&from, &to, &[".git"]).expect("copy");
    assert!(to.join("keep.txt").is_file());
    assert!(to.join("sub/a.txt").is_file());
    assert!(to.join("b.txt").is_file());
    assert!(!to.join(".git").exists());
}
