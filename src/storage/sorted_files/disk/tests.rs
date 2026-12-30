use super::*;

#[test]
fn the_real_disk_reads_back_what_it_wrote() {
    let dir = tempfile::tempdir().unwrap();
    let disk = RealDisk::new(dir.path().join("new")).unwrap();
    let mut sink = disk.create("a").unwrap();
    sink.write_all(b"0123456789").unwrap();
    sink.sync().unwrap();
    disk.rename("a", "b").unwrap();
    disk.sync_dir().unwrap();
    assert_eq!(disk.list().unwrap(), ["b"]);

    let source = disk.open("b").unwrap();
    assert_eq!(source.len().unwrap(), 10);
    let mut buf = [0; 4];
    source.read_exact_at(&mut buf, 3).unwrap();
    assert_eq!(&buf, b"3456");
    assert!(source.read_exact_at(&mut buf, 8).is_err());

    disk.remove("b").unwrap();
    assert!(disk.open("b").is_err());
}
