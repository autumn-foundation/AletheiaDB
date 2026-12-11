use super::*;

#[test]
fn targets_are_fuzz_crate_binaries() {
    let manifest =
        std::fs::read_to_string(crate::workspace_root().join("fuzz/Cargo.toml")).expect("read");
    let parsed: toml::Table = manifest.parse().expect("parse");
    let bins: Vec<&str> = parsed
        .get("bin")
        .and_then(toml::Value::as_array)
        .expect("[[bin]]")
        .iter()
        .filter_map(|b| b.get("name").and_then(toml::Value::as_str))
        .collect();
    for target in TARGETS {
        assert!(bins.contains(target), "{target} is not a fuzz [[bin]]");
    }
}

#[test]
fn summary_names_corpus_and_artifacts() {
    let s = summary("wal_replay", 60);
    assert!(s.starts_with("## Fuzz target: wal_replay\n"));
    assert!(s.contains("- Duration: 60s"));
    assert!(s.contains("fuzz/artifacts/wal_replay"));
}

#[test]
fn unknown_targets_are_rejected_before_anything_runs() {
    let err = run(std::path::Path::new("."), "nope", 1).expect_err("unknown");
    assert!(err.to_string().contains("unknown fuzz target"));
}
