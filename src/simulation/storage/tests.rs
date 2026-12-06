use super::*;

#[test]
fn write_read_roundtrip() {
    let mut s = SimulatedStorage::new();
    s.write("k", b"hello").unwrap();
    assert_eq!(s.read("k").unwrap(), b"hello");
}

#[test]
fn bytes_written_accumulates() {
    let mut s = SimulatedStorage::new();
    s.write("a", &[1, 2]).unwrap();
    s.write("b", &[3]).unwrap();
    assert_eq!(s.bytes_written(), 3);
}

#[test]
fn crash_at_offset_blocks_write() {
    let cfg = FaultConfig::default().with_crash_at_offset(4);
    let mut s = SimulatedStorage::with_faults(cfg, 0);
    s.write("x", &[0; 3]).unwrap(); // 3 bytes → ok
    let err = s.write("y", &[0; 3]).unwrap_err(); // would reach 6 → crash
    assert!(matches!(err, SimStorageError::SimulatedCrash { .. }));
}
