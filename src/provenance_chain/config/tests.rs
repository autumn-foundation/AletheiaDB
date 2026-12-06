use super::*;

#[test]
fn default_is_disabled_and_batched() {
    let c = ChainConfig::default();
    assert!(!c.enabled);
    assert_eq!(c.fsync, ChainFsyncMode::Batched);
    assert!(c.dir.is_none());
}

#[test]
fn resolve_dir_defaults_under_data_dir() {
    let c = ChainConfig::default();
    let resolved = c.resolve_dir(std::path::Path::new("/data"));
    assert_eq!(resolved, PathBuf::from("/data/chain"));
}

#[test]
fn resolve_dir_honors_override() {
    let c = ChainConfig {
        enabled: true,
        fsync: ChainFsyncMode::PerTransaction,
        dir: Some(PathBuf::from("/custom/place")),
    };
    assert_eq!(
        c.resolve_dir(std::path::Path::new("/data")),
        PathBuf::from("/custom/place")
    );
}
