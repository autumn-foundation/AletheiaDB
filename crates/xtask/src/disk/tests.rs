use super::*;

#[test]
fn targets_add_aggressive_paths_and_the_tool_cache() {
    let plain = targets(false, None);
    assert_eq!(plain.len(), PATHS.len());
    assert!(!plain.iter().any(|p| p.contains("CodeQL")));
    let all = targets(true, Some("/opt/hostedtoolcache"));
    assert!(all.iter().any(|p| p.contains("CodeQL")));
    assert_eq!(all.last().map(String::as_str), Some("/opt/hostedtoolcache"));
    assert_eq!(targets(false, Some("")).len(), PATHS.len());
}

#[test]
fn never_deletes_the_toolchains_or_the_workspace() {
    for p in targets(true, None) {
        assert!(
            !p.contains("cargo") && !p.contains("rustup") && !p.starts_with("/home"),
            "{p}"
        );
    }
}
