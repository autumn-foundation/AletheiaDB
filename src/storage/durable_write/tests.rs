#[cfg(feature = "serde")]
use super::write_sidecar;

#[cfg(feature = "serde")]
#[test]
fn write_sidecar_creates_missing_parent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a").join("b").join("reg.json");
    write_sidecar(&path, b"{\"v\":1}").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"{\"v\":1}");
}

#[cfg(feature = "serde")]
#[test]
fn write_sidecar_replaces_stale_tmp_and_leaves_none() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reg.json");
    let tmp = dir.path().join("reg.tmp");
    std::fs::write(
        &tmp,
        b"stale bytes from a crashed save, longer than the body",
    )
    .unwrap();
    write_sidecar(&path, b"new").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"new");
    assert!(!tmp.exists());
}

#[cfg(feature = "serde")]
#[test]
fn write_sidecar_overwrites_previous_contents() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reg.json");
    write_sidecar(&path, b"first, the longer body").unwrap();
    write_sidecar(&path, b"second").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"second");
}

#[cfg(feature = "serde")]
#[test]
fn write_sidecar_fails_when_parent_is_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("not_a_dir");
    std::fs::write(&blocker, b"x").unwrap();
    let path = blocker.join("reg.json");
    assert!(write_sidecar(&path, b"{}").is_err());
    assert_eq!(std::fs::read(&blocker).unwrap(), b"x");
}
