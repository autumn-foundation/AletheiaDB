use super::*;

const MANIFEST: &str =
    "[package]\nname = \"aletheiadb\"\nversion = \"0.4.0\"\n\n[dependencies]\nversion = \"9\"\n";

const CHANGELOG: &str = "# Changelog\n\n## [Unreleased]\n\n- next\n\n## [0.4.0] - 2026-12-06\n\n### Added\n- thing\n\n## [0.3.0] - 2026-12-01\n\n- old\n\n## [0.2.0] - 2026-11-01\n\n";

#[test]
fn reads_the_package_version_not_a_dependency() {
    assert_eq!(package_version(MANIFEST).expect("version"), "0.4.0");
    assert!(package_version("[workspace]\n").is_err());
}

#[test]
fn tag_must_match_the_crate_version() {
    check_tag("v0.4.0", MANIFEST).expect("match");
    check_tag("refs/tags/v0.4.0", MANIFEST).expect("full ref");
    let err = check_tag("v0.4.1", MANIFEST).expect_err("mismatch");
    assert!(
        err.to_string().contains("Cargo.toml declares 0.4.0"),
        "{err}"
    );
}

#[test]
fn notes_are_the_versions_section_only() {
    let notes = release_notes("v0.4.0", CHANGELOG).expect("notes");
    assert_eq!(notes, "\n### Added\n- thing\n\n");
    assert!(!notes.contains("old"));
}

#[test]
fn missing_or_empty_section_fails() {
    let err = release_notes("v9.9.9", CHANGELOG).expect_err("missing");
    assert!(err.to_string().contains("no '## [9.9.9]' section"), "{err}");
    let err = release_notes("v0.2.0", CHANGELOG).expect_err("empty");
    assert!(err.to_string().contains("is empty"), "{err}");
}

#[test]
fn a_heading_prefix_does_not_match_a_longer_version() {
    // The closing bracket is part of the heading, so 0.4.0 never matches
    // a 0.4.0-rc1 section.
    let log = "## [0.4.0-rc1] - x\n\n- rc\n";
    assert!(changelog_section(log, "0.4.0").is_none());
}

#[test]
fn archive_names_and_commands_package_the_cli() {
    let (zip, cmd) = archive_plan("x86_64-pc-windows-msvc", "aletheiadb-windows-x86_64");
    assert_eq!(zip, "aletheiadb-windows-x86_64.zip");
    assert_eq!(
        cmd.join(" "),
        "7z a aletheiadb-windows-x86_64.zip ./target/x86_64-pc-windows-msvc/release/aletheia.exe"
    );
    let (tgz, cmd) = archive_plan("aarch64-apple-darwin", "aletheiadb-macos-arm64");
    assert_eq!(tgz, "aletheiadb-macos-arm64.tar.gz");
    assert_eq!(
        cmd.join(" "),
        "tar czf aletheiadb-macos-arm64.tar.gz -C target/aarch64-apple-darwin/release aletheia"
    );
}

#[test]
fn a_missing_trusted_publishing_token_fails_before_upload() {
    for token in [None, Some(""), Some("  ")] {
        let err = check_token(token).expect_err("empty");
        assert!(err.to_string().contains("CARGO_REGISTRY_TOKEN"));
        assert!(err.to_string().contains("Trusted Publishing"));
    }
    check_token(Some("abc")).expect("present");
}

#[test]
fn bump_rules() {
    assert_eq!(decide_bump("patch", Some("v1"), true, true), "patch");
    assert_eq!(decide_bump("auto", None, true, true), "minor");
    assert_eq!(decide_bump("auto", Some("v1"), true, false), "major");
    assert_eq!(decide_bump("auto", Some("v1"), false, true), "minor");
    assert_eq!(decide_bump("auto", Some("v1"), false, false), "patch");
}

/// The committed changelog has a section for the committed version, so a
/// tag of it would pass the preflight.
#[test]
fn the_tree_passes_its_own_preflight() {
    let root = crate::workspace_root();
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("read");
    let version = package_version(&manifest).expect("version");
    preflight(&root, &format!("v{version}")).expect("preflight");
}

#[test]
fn only_the_listed_targets_ship() {
    for (target, name) in RELEASE_TARGETS {
        check_release_target(target, name).expect("listed");
    }
    let err = check_release_target("x86_64-unknown-linux-gnu", "aletheiadb-linux")
        .expect_err("wrong name");
    assert!(err.to_string().contains("RELEASE_TARGETS"), "{err}");
    assert!(check_release_target("riscv64gc-unknown-linux-gnu", "x").is_err());
}

#[test]
fn the_last_release_skips_the_edge_and_python_tags() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .current_dir(root)
            .status()
            .expect("git")
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "first"]);
    assert_eq!(last_stable_tag(root).expect("describe"), None, "no tags");
    git(&["tag", "v0.5.0"]);
    git(&["commit", "-q", "--allow-empty", "-m", "second"]);
    git(&["tag", "python-v0.5.0"]);
    git(&["tag", edge::EDGE_TAG]);
    assert_eq!(
        last_stable_tag(root).expect("describe").as_deref(),
        Some("v0.5.0")
    );
}

#[test]
fn a_binary_may_not_need_a_newer_glibc() {
    let symbols = |newest: &str| {
        format!(
            "0000 DF *UND* 0000 (GLIBC_2.2.5) read\n\
             0000 DF *UND* 0000 (GLIBC_{newest}) asinf\n\
             0000 DF *UND* 0000 (GLIBC_2.9) pipe2\n"
        )
    };
    check_glibc(&symbols("2.39")).expect("the newest allowed");
    check_glibc(&symbols("2.4")).expect("2.4 is older than 2.39");
    let err = check_glibc(&symbols("2.43")).expect_err("too new");
    assert!(err.to_string().contains("needs glibc 2.43"), "{err}");
    assert!(check_glibc("not a dynamic object").is_err());
}
