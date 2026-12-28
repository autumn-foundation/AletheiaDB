//! This build opens what every release since 0.2.0 wrote, and loses nothing.
//!
//! `tests/fixtures/compat/aletheiadb-<version>/{plain,encrypted}` was written by
//! the published crate of that version: an index snapshot, then a WAL tail that
//! only replay can recover, and a backup. `expected.txt` is the state that the
//! release itself read before it stopped. `tests/fixtures/compat/README.md` says
//! how to add a release. 0.1.1 has its own rules, in
//! `tests/compat_0_1_1_datadir.rs`.

mod state;

use aletheiadb::AletheiaDB;
use aletheiadb::encryption::config::EncryptionConfig;
use aletheiadb::encryption::factory::Algorithm;
use std::path::{Path, PathBuf};

fn compat_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/compat")
}

fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let mut parts = v.split('.').map(|p| p.parse().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

/// The releases in the changelog that must have a fixture: 0.2.0 and later,
/// without `current`, which is not published while its release PR is open.
fn releases_needing_a_fixture(changelog: &str, current: &str) -> Vec<String> {
    changelog
        .lines()
        .filter_map(|l| l.strip_prefix("## [")?.split_once(']'))
        .map(|(version, _)| version)
        .filter(|v| *v != current && parse_version(v).is_some_and(|p| p >= (0, 2, 0)))
        .map(str::to_owned)
        .collect()
}

/// The fixtures are AES-256-GCM. The default, `Auto`, picks the cipher from the
/// CPU of the reader, and picks ChaCha20-Poly1305 on ARM.
fn encryption(setup: &str) -> EncryptionConfig {
    match setup {
        "encrypted" => EncryptionConfig {
            algorithm: Algorithm::Aes256Gcm,
            ..EncryptionConfig::file_based(compat_dir().join("test-key.hex"))
        },
        _ => EncryptionConfig::disabled(),
    }
}

fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let to = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// The lines that differ, or `None` when the states are equal.
fn difference(expected: &str, actual: &str) -> Option<String> {
    let (want, got): (Vec<_>, Vec<_>) = (expected.lines().collect(), actual.lines().collect());
    let lines: Vec<String> = (0..want.len().max(got.len()))
        .filter(|&i| want.get(i) != got.get(i))
        .take(5)
        .map(|i| {
            format!(
                "    line {}: wrote {:?}, reads {:?}",
                i + 1,
                want.get(i),
                got.get(i)
            )
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Read one fixture through `read` and add what went wrong to `problems`.
fn check(
    what: &str,
    expected: &str,
    problems: &mut Vec<String>,
    read: impl FnOnce() -> aletheiadb::Result<AletheiaDB>,
) {
    match read() {
        Ok(db) => {
            if let Some(diff) = difference(expected, &state::dump(&db)) {
                problems.push(format!("{what}: state differs\n{diff}"));
            }
        }
        Err(e) => problems.push(format!("{what}: {e}")),
    }
}

/// Every `(release, setup)` fixture directory.
fn fixtures() -> Vec<(String, &'static str, PathBuf)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(compat_dir()).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        let Some(version) = name.strip_prefix("aletheiadb-") else {
            continue;
        };
        if parse_version(version).is_some_and(|p| p >= (0, 2, 0)) {
            for setup in ["plain", "encrypted"] {
                out.push((
                    version.to_owned(),
                    setup,
                    compat_dir().join(&name).join(setup),
                ));
            }
        }
    }
    out.sort();
    assert!(!out.is_empty(), "no fixtures in {}", compat_dir().display());
    out
}

#[test]
fn opens_the_data_directory_of_every_release() {
    let mut problems = Vec::new();
    for (version, setup, fixture) in fixtures() {
        let expected = std::fs::read_to_string(fixture.join("expected.txt")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        copy_dir(&fixture, dir.path());
        let what = format!("{version} {setup}");
        check(
            &format!("{what}, first open"),
            &expected,
            &mut problems,
            || state::open(dir.path(), encryption(setup)),
        );
        // The first open closed cleanly, so this reads the indexes that this
        // build saved from the old state.
        check(
            &format!("{what}, second open"),
            &expected,
            &mut problems,
            || state::open(dir.path(), encryption(setup)),
        );
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn restores_the_backup_of_every_release() {
    let mut problems = Vec::new();
    for (version, setup, fixture) in fixtures() {
        let mut expected = std::fs::read_to_string(fixture.join("expected.txt")).unwrap();
        let artifact = fixture.join("backup.albk");
        // The 0.2.0 artifact does not hold the vector index configuration
        // (Issue #3890): the vectors come back, the index must be enabled again.
        if version == "0.2.0" {
            let knn = expected
                .lines()
                .position(|l| l.starts_with("knn "))
                .unwrap();
            let mut lines: Vec<&str> = expected.lines().collect();
            lines[knn] = "knn ERR Vector error: Vector index error: \
                          Vector index not found for property 'embedding'";
            expected = lines.join("\n");
        }
        // Before 0.5.0 the backup of an encrypted database was not encrypted.
        let encrypted = setup == "encrypted" && parse_version(&version) >= Some((0, 5, 0));
        check(
            &format!("{version} {setup} backup"),
            &expected,
            &mut problems,
            || {
                if encrypted {
                    AletheiaDB::restore_encrypted(&artifact, &encryption(setup))
                } else {
                    AletheiaDB::restore(&artifact)
                }
            },
        );
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// The release PR of the next version fails here until the release before it
/// has a fixture, so the promise "opens in place" is never untested.
#[test]
fn every_release_has_a_fixture() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let changelog = std::fs::read_to_string(root.join("CHANGELOG.md")).unwrap();
    let missing: Vec<String> = releases_needing_a_fixture(&changelog, env!("CARGO_PKG_VERSION"))
        .into_iter()
        .filter(|v| {
            ["plain", "encrypted"].iter().any(|setup| {
                let dir = compat_dir().join(format!("aletheiadb-{v}")).join(setup);
                !["wal/000001.log", "indexes", "backup.albk", "expected.txt"]
                    .iter()
                    .all(|f| dir.join(f).exists())
            })
        })
        .collect();
    assert!(
        missing.is_empty(),
        "no data directory from these releases in tests/fixtures/compat: {missing:?}. \
         For each, run `cargo xtask release compat-fixture <version>` and commit the result"
    );
}

#[test]
fn the_current_version_and_0_1_need_no_fixture() {
    let changelog =
        "## [Unreleased]\n## [0.7.0] - x\n## [0.6.1] - x\n## [0.2.0] - x\n## [0.1.1] - x\n";
    assert_eq!(
        releases_needing_a_fixture(changelog, "0.7.0"),
        ["0.6.1", "0.2.0"]
    );
    assert_eq!(
        releases_needing_a_fixture(changelog, "0.8.0"),
        ["0.7.0", "0.6.1", "0.2.0"]
    );
}

#[test]
fn difference_reports_changed_and_missing_lines() {
    assert_eq!(difference("a\nb\n", "a\r\nb"), None);
    let diff = difference("a\nb", "a").unwrap();
    assert!(
        diff.contains("line 2: wrote Some(\"b\"), reads None"),
        "{diff}"
    );
}
