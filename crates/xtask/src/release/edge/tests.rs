use super::*;

const SHA: &str = "331f08e5a6b7c8d9e0f1a2b3c4d5e6f708192a3b";

#[test]
fn a_stable_base_is_followed_by_its_next_patch() {
    let v = edge_version("0.5.0", "20261214181723", SHA).expect("version");
    assert_eq!(v.cargo, "0.5.1-edge.20261214181723+g331f08e");
    assert_eq!(v.python, "0.5.1.dev20261214181723");
}

#[test]
fn a_prerelease_base_keeps_its_core() {
    let v = edge_version("0.6.0-rc.1", "20261214181723", SHA).expect("version");
    assert_eq!(v.cargo, "0.6.0-edge.20261214181723+g331f08e");
    assert_eq!(v.python, "0.6.0.dev20261214181723");
    let v = edge_version("1.2.3+meta", "20261214181723", SHA).expect("build metadata");
    assert_eq!(v.python, "1.2.4.dev20261214181723");
}

#[test]
fn a_sha_of_digits_with_a_leading_zero_is_still_valid_semver() {
    // Build metadata may start with 0; a numeric prerelease identifier may
    // not. The sha goes after `+`, so this stays valid.
    let v = edge_version("0.5.0", "20261214181723", "0123456789").expect("version");
    assert_eq!(v.cargo, "0.5.1-edge.20261214181723+g0123456");
}

#[test]
fn bad_inputs_are_rejected() {
    assert!(edge_version("0.5", "20261214181723", SHA).is_err());
    assert!(edge_version("x.y.z", "20261214181723", SHA).is_err());
    assert!(edge_version("0.5.0", "2026121418", SHA).is_err());
    assert!(edge_version("0.5.0", "0026121418172a", SHA).is_err());
    assert!(edge_version("0.5.0", "20261214181723", "abc").is_err());
    assert!(edge_version("0.5.0", "20261214181723", "zzzzzzzz").is_err());
}

#[test]
fn publishes_only_a_new_commit_unless_forced() {
    assert!(should_publish("a", None, false), "first build");
    assert!(should_publish("a", Some("b"), false), "trunk moved");
    assert!(!should_publish("a", Some("a"), false), "nothing new");
    assert!(should_publish("a", Some("a"), true), "forced");
}

#[test]
fn reads_the_edge_tag_from_ls_remote() {
    assert_eq!(remote_tag_commit(""), None);
    let lightweight = "aaa\trefs/tags/edge\nbbb\trefs/tags/edge-old\n";
    assert_eq!(remote_tag_commit(lightweight).as_deref(), Some("aaa"));
    let annotated = "tagobj\trefs/tags/edge\ncommit\trefs/tags/edge^{}\n";
    assert_eq!(remote_tag_commit(annotated).as_deref(), Some("commit"));
    assert_eq!(remote_tag_commit("ccc\trefs/tags/edgeways\n"), None);
}

const MANIFEST: &str = "[package]\nname = \"aletheiadb\"\nversion = \"0.5.0\"\n\n[dependencies]\nfoo = { version = \"1\" }\nversion = \"9\"\n\n[workspace.package]\nversion = \"7.0.0\"\n";

#[test]
fn stamps_only_the_named_tables_version() {
    let out = set_table_version(MANIFEST, "package", "0.5.1-edge.1+g1").expect("stamp");
    assert!(out.contains("[package]\nname = \"aletheiadb\"\nversion = \"0.5.1-edge.1+g1\"\n"));
    assert!(out.contains("version = \"9\""), "dependency untouched");
    assert!(out.contains("version = \"7.0.0\""), "other table untouched");
    assert!(out.ends_with('\n'));
    assert_eq!(out.lines().count(), MANIFEST.lines().count());
    assert_eq!(
        package_version(&out).expect("still TOML"),
        "0.5.1-edge.1+g1"
    );
}

#[test]
fn stamping_a_table_with_no_version_fails() {
    assert!(set_table_version(MANIFEST, "project", "1").is_err());
    assert!(set_table_version("[package]\nname = \"x\"\n", "package", "1").is_err());
}

#[test]
fn stamps_the_manifests_and_lockfiles_in_a_tree() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir(root.join("python")).expect("mkdir");
    std::fs::write(root.join("Cargo.toml"), MANIFEST).expect("write");
    std::fs::write(
        root.join("python/Cargo.toml"),
        "[package]\nname = \"aletheiadb-py\"\nversion = \"0.5.0\"\n",
    )
    .expect("write");
    std::fs::write(
        root.join("python/pyproject.toml"),
        "[build-system]\nrequires = [\"maturin\"]\n\n[project]\nname = \"aletheiadatabase\"\nversion = \"0.5.0\"\n",
    )
    .expect("write");
    let package = |name: &str| format!("[[package]]\nname = \"{name}\"\nversion = \"0.5.0\"\n\n");
    let engine = package("aletheiadb") + &package("aes");
    std::fs::write(root.join("Cargo.lock"), &engine).expect("write");
    std::fs::write(
        root.join("python/Cargo.lock"),
        engine + &package("aletheiadb-py"),
    )
    .expect("write");
    let v = edge_version("0.5.0", "20261214181723", SHA).expect("version");
    stamp(root, &v).expect("stamp");
    let read = |f: &str| std::fs::read_to_string(root.join(f)).expect("read");
    assert!(read("Cargo.toml").contains(&format!("version = \"{}\"", v.cargo)));
    assert!(read("python/Cargo.toml").contains("version = \"0.5.1-dev20261214181723\""));
    assert!(read("python/pyproject.toml").contains(&format!("version = \"{}\"", v.python)));
    let locked =
        |name: &str, version: &str| format!("name = \"{name}\"\nversion = \"{version}\"\n");
    for lock in ["Cargo.lock", "python/Cargo.lock"] {
        assert!(read(lock).contains(&locked("aletheiadb", &v.cargo)));
        assert!(read(lock).contains(&locked("aes", "0.5.0")), "{lock}");
    }
    let python_crate = v.python_crate().expect("python crate");
    assert!(read("python/Cargo.lock").contains(&locked("aletheiadb-py", &python_crate)));
}

#[test]
fn a_lockfile_needs_the_package_one_time() {
    let entry = "name = \"aletheiadb\"\nversion = \"0.5.0\"\n";
    assert!(set_lock_version("", "aletheiadb", "1").is_err());
    assert!(set_lock_version(&entry.repeat(2), "aletheiadb", "1").is_err());
}

#[test]
fn a_lockfile_keeps_its_line_endings() {
    for eol in ["\n", "\r\n"] {
        let lock =
            |version: &str| ["name = \"aletheiadb\"", version, "", "name = \"b\"", ""].join(eol);
        assert_eq!(
            set_lock_version(&lock("version = \"0.5.0\""), "aletheiadb", "1").expect("stamp"),
            lock("version = \"1\"")
        );
    }
}

#[test]
fn the_real_manifests_can_be_stamped() {
    let root = crate::workspace_root();
    for (file, section, _) in STAMPED {
        let text = std::fs::read_to_string(root.join(file)).expect("read");
        set_table_version(&text, section, "9.9.9").unwrap_or_else(|e| panic!("{file}: {e}"));
    }
    for (file, package, _) in STAMPED_LOCKS {
        let text = std::fs::read_to_string(root.join(file)).expect("read");
        set_lock_version(&text, package, "9.9.9").unwrap_or_else(|e| panic!("{file}: {e}"));
    }
}

#[test]
fn notes_say_what_the_build_is() {
    let v = edge_version("0.5.0", "20261214181723", SHA).expect("version");
    let notes = release_notes(SHA, &v, "owner/repo");
    assert!(notes.contains(SHA));
    assert!(notes.contains(&v.cargo));
    assert!(notes.contains(&v.python));
    assert!(notes.contains("not a stable release"));
    assert!(notes.contains("never published to crates.io or PyPI"));
    assert!(notes.contains("https://github.com/owner/repo/releases/download/edge/"));
}

#[test]
fn assets_are_the_files_of_the_directory_sorted() {
    let dir = tempfile::tempdir().expect("tempdir");
    assert!(assets(dir.path()).is_err(), "empty");
    std::fs::write(dir.path().join("b.whl"), "").expect("write");
    std::fs::write(dir.path().join("a.tar.gz"), "").expect("write");
    std::fs::create_dir(dir.path().join("sub")).expect("mkdir");
    let names: Vec<String> = assets(dir.path())
        .expect("assets")
        .iter()
        .map(|p| {
            p.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(names, ["a.tar.gz", "b.whl"]);
    assert!(assets(&dir.path().join("missing")).is_err());
}

#[test]
fn the_edge_tag_matches_no_release_trigger() {
    // release.yml runs on `v*.*.*`, python-wheels.yml publishes on `python-v*`.
    assert!(!EDGE_TAG.starts_with('v'));
    assert!(!EDGE_TAG.starts_with("python-v"));
}

#[test]
fn the_python_crate_version_is_semver_and_pep440() {
    // maturin reads python/Cargo.toml's version as PEP 440 and rejected
    // `0.5.1-edge.<stamp>+g<sha>` in the first edge run.
    let v = edge_version("0.5.0", "20261214181723", SHA).expect("version");
    let crate_version = v.python_crate().expect("python crate");
    assert_eq!(crate_version, "0.5.1-dev20261214181723");
    assert!(core_version(&crate_version).is_ok(), "SemVer core");
    // PEP 440 normalizes `-dev` to `.dev`, the pyproject.toml version.
    assert_eq!(crate_version.replace("-dev", ".dev"), v.python);
    let bad = EdgeVersion {
        cargo: v.cargo,
        python: "0.5.1".to_owned(),
    };
    assert!(bad.python_crate().is_err());
}
