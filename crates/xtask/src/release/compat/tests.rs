use super::*;

#[test]
fn the_generator_pins_the_exact_release() {
    let manifest: toml::Table = generator_manifest("0.6.0")
        .expect("version")
        .parse()
        .expect("TOML");
    assert_eq!(
        manifest["dependencies"]["aletheiadb"].as_str(),
        Some("=0.6.0")
    );
    assert!(manifest.contains_key("workspace"));
}

#[test]
fn only_a_release_version_is_accepted() {
    for bad in ["", "0.6", "v0.6.0", "0.6.0-edge.1", "0.6.0\"\nx = \"1"] {
        assert!(generator_manifest(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn a_fixture_that_exists_is_kept() {
    let root = tempfile::tempdir().expect("tempdir");
    let out = root.path().join(FIXTURES).join("aletheiadb-0.6.0");
    std::fs::create_dir_all(&out).expect("dir");
    std::fs::write(out.join("marker"), "x").expect("write");
    write_fixture(root.path(), "0.6.0").expect("no-op");
    assert!(out.join("marker").exists());
    assert!(!root.path().join("target").exists());
}
