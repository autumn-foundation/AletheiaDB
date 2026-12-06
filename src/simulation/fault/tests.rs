use super::*;

#[test]
fn zero_rate_never_corrupts() {
    let fi = FaultInjector::new(FaultConfig::default(), 0);
    let mut data = vec![0xAB_u8; 32];
    let original = data.clone();
    for _ in 0..100 {
        fi.try_corrupt(&mut data);
    }
    assert_eq!(data, original);
}

#[test]
fn full_rate_always_corrupts() {
    let cfg = FaultConfig::default().with_corruption_rate(1.0);
    let fi = FaultInjector::new(cfg, 1);
    let mut data = vec![0x00_u8; 8];
    fi.try_corrupt(&mut data);
    assert!(data.iter().any(|&b| b != 0));
}

#[test]
fn crash_threshold_triggers_at_offset() {
    let cfg = FaultConfig::default().with_crash_at_offset(100);
    let fi = FaultInjector::new(cfg, 0);
    assert!(!fi.should_crash_at(99));
    assert!(fi.should_crash_at(100));
    assert!(fi.should_crash_at(101));
}

#[test]
fn same_seed_same_output() {
    let cfg = FaultConfig::default().with_corruption_rate(0.5);
    let fi_a = FaultInjector::new(cfg.clone(), 42);
    let fi_b = FaultInjector::new(cfg, 42);
    let mut da = vec![0xFF_u8; 16];
    let mut db = da.clone();
    fi_a.try_corrupt(&mut da);
    fi_b.try_corrupt(&mut db);
    assert_eq!(da, db);
}
