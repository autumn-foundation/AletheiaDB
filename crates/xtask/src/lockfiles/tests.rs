use super::*;

const LOCKS: &[&str] = &["Cargo.lock", "sub/Cargo.lock"];

fn git(root: &Path, args: &[&str]) {
    let mut cmd = std::process::Command::new("git");
    for var in GIT_LOCATION_ENV {
        cmd.env_remove(var);
    }
    let ok = cmd
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .current_dir(root)
        .status()
        .expect("run git")
        .success();
    assert!(ok, "git {args:?}");
}

fn write(root: &Path, file: &str, text: &str) {
    std::fs::write(root.join(file), text).expect("write fixture");
}

fn manifest(name: &str, version: &str) -> String {
    format!(
        "[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n[workspace]\n"
    )
}

fn lock(name: &str, version: &str) -> String {
    format!("version = 4\n\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n")
}

/// Two crates with no dependencies, so cargo needs no registry. Commits
/// lockfiles that name the given versions; both manifests say `1.0.0`.
fn repo(top_locked: &str, sub_locked: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    for (prefix, name, locked) in [("", "top", top_locked), ("sub/", "sub", sub_locked)] {
        std::fs::create_dir_all(root.join(prefix).join("src")).expect("mkdir");
        write(root, &format!("{prefix}src/lib.rs"), "");
        write(
            root,
            &format!("{prefix}Cargo.toml"),
            &manifest(name, "1.0.0"),
        );
        write(root, &format!("{prefix}Cargo.lock"), &lock(name, locked));
    }
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "fixture"]);
    dir
}

#[test]
fn the_manifest_is_beside_the_lockfile() {
    assert_eq!(manifest_of("Cargo.lock"), "Cargo.toml");
    assert_eq!(manifest_of("python/Cargo.lock"), "python/Cargo.toml");
}

#[test]
fn current_lockfiles_pass() {
    let dir = repo("1.0.0", "1.0.0");
    check(dir.path(), LOCKS).expect("both lockfiles are current");
}

/// `fuzz/Cargo.lock` still named aletheiadb 0.5.0 after the 0.6.0 release.
#[test]
fn a_lockfile_behind_its_manifest_fails_and_is_not_rewritten() {
    let dir = repo("1.0.0", "0.9.0");
    let err = check(dir.path(), LOCKS)
        .expect_err("sub is stale")
        .to_string();
    assert!(err.contains("\nsub/Cargo.lock: "), "{err}");
    assert!(err.contains("--manifest-path sub/Cargo.toml"), "{err}");
    assert!(!err.contains("\nCargo.lock: "), "{err}");
    let on_disk = std::fs::read_to_string(dir.path().join("sub/Cargo.lock")).expect("read");
    assert_eq!(on_disk, lock("sub", "0.9.0"));
}

/// The CI case of #3931 and #3932: `cargo xtask` rewrites the root lockfile
/// while it builds, so the file on disk is right and the commit is wrong.
#[test]
fn a_lockfile_that_cargo_already_repaired_on_disk_fails() {
    let dir = repo("0.9.0", "1.0.0");
    write(dir.path(), "Cargo.lock", &lock("top", "1.0.0"));
    let err = check(dir.path(), LOCKS)
        .expect_err("the commit is stale")
        .to_string();
    assert!(
        err.contains("\nCargo.lock: differs from the committed file"),
        "{err}"
    );
}

#[test]
fn every_stale_lockfile_is_reported() {
    let dir = repo("0.9.0", "0.9.0");
    let err = check(dir.path(), LOCKS)
        .expect_err("both are stale")
        .to_string();
    assert!(
        err.contains("\nCargo.lock: ") && err.contains("\nsub/Cargo.lock: "),
        "{err}"
    );
}
