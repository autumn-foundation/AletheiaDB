use std::sync::atomic::{AtomicUsize, Ordering};

use super::super::record::Kind;
use super::super::sim_disk::SimDisk;
use super::*;

fn record(entity: u64, value: Value) -> Record {
    Record {
        key: Key::current(Kind::Node, entity),
        value,
    }
}

fn write(disk: &SimDisk, records: &[Record]) -> Result<(u64, u64)> {
    let mut writer = FileWriter::create(disk, 1, None)?;
    for record in records {
        writer.push(record)?;
    }
    writer.finish()
}

fn open(disk: &SimDisk) -> Result<Arc<FileReader>> {
    FileReader::open(disk, 1, None).map(Arc::new)
}

/// Even entities, with values from empty to larger than a block.
fn sample() -> Vec<Record> {
    (0..2000)
        .map(|n| match n % 100 {
            7 => record(n * 2, None),
            8 => record(n * 2, Some(Vec::new())),
            9 => record(n * 2, Some(vec![n as u8; 10_000])),
            _ => record(n * 2, Some(n.to_le_bytes().repeat(5))),
        })
        .collect()
}

#[test]
fn a_file_gives_back_its_records() {
    let disk = SimDisk::default();
    let records = sample();
    let (count, size) = write(&disk, &records).unwrap();
    let file = open(&disk).unwrap();
    assert_eq!((count, size), (2000, disk.read(&file_name(1)).len() as u64));
    assert_eq!(
        (file.records(), file.size(), file.number()),
        (count, size, 1)
    );
    assert!(file.index.len() > 20);

    let all: Result<Vec<_>> = file.scan(Key::current(Kind::Node, 0)).collect();
    assert_eq!(all.unwrap(), records);
    let cache = BlockCache::new();
    for record in &records {
        let found = file.get(record.key, &cache).unwrap();
        assert_eq!(found.as_ref(), Some(&record.value));
        let absent = Key::current(Kind::Node, record.key.entity + 1);
        assert_eq!(file.get(absent, &cache).unwrap(), None);
    }
}

#[test]
fn a_scan_can_start_between_keys() {
    let disk = SimDisk::default();
    let records = sample();
    write(&disk, &records).unwrap();
    let file = open(&disk).unwrap();
    for start in [0, 1, 999, 1500, 3998, 3999] {
        let found: Result<Vec<_>> = file.scan(Key::current(Kind::Node, start)).collect();
        let expected: Vec<_> = records
            .iter()
            .filter(|r| r.key.entity >= start)
            .cloned()
            .collect();
        assert_eq!(found.unwrap(), expected, "from {start}");
    }
}

#[test]
fn records_out_of_order_are_refused() {
    let disk = SimDisk::default();
    assert!(write(&disk, &[record(2, None), record(1, None)]).is_err());
    assert!(write(&disk, &[record(2, None), record(2, None)]).is_err());
}

#[test]
fn damage_is_an_error_and_never_a_wrong_answer() {
    let records = &sample()[..300];
    let size = {
        let disk = SimDisk::default();
        write(&disk, records).unwrap().1 as usize
    };
    for at in (0..size).step_by(37).chain(size - FOOTER_LEN..size) {
        let disk = SimDisk::default();
        write(&disk, records).unwrap();
        disk.damage(&file_name(1), |bytes| bytes[at] ^= 0x10);
        let Ok(file) = open(&disk) else { continue };
        let read: Result<Vec<_>> = file.scan(Key::current(Kind::Node, 0)).collect();
        if let Ok(read) = read {
            assert_eq!(read, records, "byte {at}");
            // The header is for people and tools: no read depends on it.
            assert!(at < HEADER_LEN, "nothing noticed the damage at byte {at}");
        }
    }
}

#[test]
fn a_file_that_is_cut_off_does_not_open() {
    let disk = SimDisk::default();
    let size = write(&disk, &sample()[..50]).unwrap().1 as usize;
    for len in (0..size).rev().step_by(11) {
        disk.damage(&file_name(1), |bytes| bytes.truncate(len));
        assert!(open(&disk).is_err(), "{len} of {size} bytes");
    }
}

#[test]
fn a_newer_version_is_refused() {
    let disk = SimDisk::default();
    write(&disk, &sample()[..5]).unwrap();
    disk.damage(&file_name(1), |bytes| {
        let at = bytes.len() - 6;
        bytes[at..at + 2].copy_from_slice(&(VERSION + 1).to_le_bytes());
    });
    assert!(matches!(
        open(&disk),
        Err(IndexPersistenceError::UnsupportedVersion {
            found: 2,
            supported: 1
        })
    ));
}

#[test]
fn only_our_own_names_are_files() {
    assert_eq!(file_number(&file_name(255)), Some(255));
    for name in ["MANIFEST", "ff.sorted", "00000000000000FF.sorted", "x"] {
        assert_eq!(file_number(name), None, "{name}");
    }
}

/// Counts the reads of a source.
struct Counted {
    source: Arc<dyn Source>,
    reads: AtomicUsize,
}

impl Source for Counted {
    fn len(&self) -> io::Result<u64> {
        self.source.len()
    }

    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.source.read_exact_at(buf, offset)
    }
}

#[test]
fn reads_of_neighbours_open_each_block_once() {
    let disk = SimDisk::default();
    let records = sample();
    write(&disk, &records).unwrap();
    let mut file = FileReader::open(&disk, 1, None).unwrap();
    let counted = Arc::new(Counted {
        source: Arc::clone(&file.source),
        reads: AtomicUsize::new(0),
    });
    file.source = Arc::clone(&counted) as Arc<dyn Source>;

    let cache = BlockCache::new();
    for record in &records {
        assert_eq!(
            file.get(record.key, &cache).unwrap().as_ref(),
            Some(&record.value)
        );
    }
    assert_eq!(counted.reads.load(Ordering::Relaxed), file.index.len());
}

#[test]
fn a_damaged_block_fails_each_read() {
    let disk = SimDisk::default();
    let records = sample();
    write(&disk, &records).unwrap();
    disk.damage(&file_name(1), |bytes| bytes[HEADER_LEN + HEAD_LEN] ^= 1);
    let file = open(&disk).unwrap();
    let cache = BlockCache::new();
    for _ in 0..2 {
        let read = file.get(records[0].key, &cache);
        assert!(matches!(read, Err(IndexPersistenceError::Corrupted { .. })));
    }
    assert!(cache.is_empty());
}
