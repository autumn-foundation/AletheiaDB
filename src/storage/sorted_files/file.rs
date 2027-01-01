//! The format of one sorted file.
//!
//! ```text
//! header | block of records ... | block index | bloom filter | footer
//! ```
//!
//! A block holds about 4 KB of records before compression, and at least one
//! record, so a value can have any size. The index names the last key of each
//! block. The footer has a fixed size and says where the index and filter are.

use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::bloom::Bloom;
use super::cache::BlockCache;
use super::disk::{Disk, Sink, Source};
use super::frame::{HEAD_LEN, Place, Sealer, Section, key_version, unseal};
use super::record::{Key, Record, Value};
use crate::storage::index_persistence::common::IndexKeyring;
use crate::storage::index_persistence::{IndexPersistenceError, Result};

pub(crate) const MAGIC: [u8; 4] = *b"ASRT";
/// Raise it for any change that an older build would misread.
const VERSION: u16 = 1;
const HEADER_LEN: usize = 6;
const FOOTER_LEN: usize = 42;
const BLOCK_SIZE: usize = 4096;
/// Key, value-or-deletion flag and length.
const RECORD_HEAD: usize = Key::LEN + 5;
const INDEX_ENTRY: usize = Key::LEN + 12;

const DELETED: u8 = 0;
const PRESENT: u8 = 1;

/// The name of file `number`.
pub(crate) fn file_name(number: u64) -> String {
    format!("{number:016x}.sorted")
}

/// The number in a name that [`file_name`] made.
pub(crate) fn file_number(name: &str) -> Option<u64> {
    let digits = name.strip_suffix(".sorted")?;
    let number = u64::from_str_radix(digits, 16).ok()?;
    (file_name(number) == name).then_some(number)
}

/// Where one block is, and the last key in it.
#[derive(Clone, Copy, Debug)]
struct Block {
    last: Key,
    offset: u64,
    len: u32,
}

/// Counts the bytes that went into the sink.
struct Output {
    sink: BufWriter<Box<dyn Sink>>,
    offset: u64,
}

impl Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.sink.write_all(bytes)?;
        self.offset += bytes.len() as u64;
        Ok(())
    }
}

/// Writes one file. Records must come in key order, one for each key.
pub(crate) struct FileWriter<'a> {
    out: Output,
    sealer: Sealer<'a>,
    number: u64,
    block: Vec<u8>,
    last: Option<Key>,
    index: Vec<Block>,
    hashes: Vec<u64>,
}

impl<'a> FileWriter<'a> {
    pub(crate) fn create(
        disk: &dyn Disk,
        number: u64,
        keyring: Option<&'a IndexKeyring>,
    ) -> Result<Self> {
        let mut out = Output {
            sink: BufWriter::with_capacity(1 << 16, disk.create(&file_name(number))?),
            offset: 0,
        };
        out.write(&MAGIC)?;
        out.write(&VERSION.to_le_bytes())?;
        Ok(Self {
            out,
            sealer: Sealer::new(keyring)?,
            number,
            block: Vec::with_capacity(BLOCK_SIZE * 2),
            last: None,
            index: Vec::new(),
            hashes: Vec::new(),
        })
    }

    pub(crate) fn push(&mut self, record: &Record) -> Result<()> {
        if self.last.is_some_and(|last| last >= record.key) {
            return Err(IndexPersistenceError::Serialization(format!(
                "records out of order: {:?} after {:?}",
                record.key, self.last
            )));
        }
        let value = record.value.as_deref().unwrap_or_default();
        let len =
            u32::try_from(value.len()).map_err(|_| IndexPersistenceError::SizeLimitExceeded {
                message: format!("{:?} has a value over 4 GB", record.key),
            })?;
        let size = RECORD_HEAD + value.len();
        if !self.block.is_empty() && self.block.len() + size > BLOCK_SIZE {
            self.end_block()?;
        }
        self.block.extend_from_slice(&record.key.to_bytes());
        self.block.push(if record.value.is_some() {
            PRESENT
        } else {
            DELETED
        });
        self.block.extend_from_slice(&len.to_le_bytes());
        self.block.extend_from_slice(value);
        self.last = Some(record.key);
        self.hashes.push(Bloom::hash(&record.key));
        Ok(())
    }

    fn end_block(&mut self) -> Result<()> {
        let Some(last) = self.last.filter(|_| !self.block.is_empty()) else {
            return Ok(());
        };
        let block = std::mem::take(&mut self.block);
        let (offset, len) = self.write_section(Section::Records, &block)?;
        self.block = block;
        self.block.clear();
        self.index.push(Block { last, offset, len });
        Ok(())
    }

    fn write_section(&mut self, section: Section, plain: &[u8]) -> Result<(u64, u32)> {
        let offset = self.out.offset;
        let place = Place {
            section,
            file: self.number,
            offset,
        };
        let sealed = self.sealer.seal(plain, place)?;
        let len =
            u32::try_from(sealed.len()).map_err(|_| IndexPersistenceError::SizeLimitExceeded {
                message: "a block is over 4 GB".into(),
            })?;
        self.out.write(&sealed)?;
        Ok((offset, len))
    }

    /// Write the index, filter and footer, and sync the file. Returns the
    /// number of records and the size of the file.
    pub(crate) fn finish(mut self) -> Result<(u64, u64)> {
        self.end_block()?;
        let mut index = Vec::with_capacity(self.index.len() * INDEX_ENTRY);
        for block in &self.index {
            index.extend_from_slice(&block.last.to_bytes());
            index.extend_from_slice(&block.offset.to_le_bytes());
            index.extend_from_slice(&block.len.to_le_bytes());
        }
        let (index_at, index_len) = self.write_section(Section::Index, &index)?;
        let bloom = Bloom::build(&self.hashes).to_bytes();
        let (bloom_at, bloom_len) = self.write_section(Section::Bloom, &bloom)?;
        let records = self.hashes.len() as u64;

        let mut footer = Vec::with_capacity(FOOTER_LEN);
        footer.extend_from_slice(&index_at.to_le_bytes());
        footer.extend_from_slice(&index_len.to_le_bytes());
        footer.extend_from_slice(&bloom_at.to_le_bytes());
        footer.extend_from_slice(&bloom_len.to_le_bytes());
        footer.extend_from_slice(&records.to_le_bytes());
        footer.extend_from_slice(&crc32fast::hash(&footer).to_le_bytes());
        footer.extend_from_slice(&VERSION.to_le_bytes());
        footer.extend_from_slice(&MAGIC);
        debug_assert_eq!(footer.len(), FOOTER_LEN);
        self.out.write(&footer)?;

        let size = self.out.offset;
        let mut sink = self
            .out
            .sink
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?;
        sink.sync()?;
        Ok((records, size))
    }
}

/// An open file. The index and filter are in memory; records are not.
pub(crate) struct FileReader {
    source: Arc<dyn Source>,
    path: PathBuf,
    number: u64,
    size: u64,
    records: u64,
    index: Vec<Block>,
    bloom: Bloom,
    keyring: Option<IndexKeyring>,
    key_version: Option<u32>,
}

impl std::fmt::Debug for FileReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileReader")
            .field("path", &self.path)
            .field("records", &self.records)
            .finish_non_exhaustive()
    }
}

fn corrupted(path: &Path, what: &str) -> IndexPersistenceError {
    IndexPersistenceError::Corrupted {
        path: path.to_path_buf(),
        source: what.into(),
    }
}

impl FileReader {
    pub(crate) fn open(
        disk: &dyn Disk,
        number: u64,
        keyring: Option<IndexKeyring>,
    ) -> Result<Self> {
        let name = file_name(number);
        let path = disk.path().join(&name);
        let source = disk.open(&name)?;
        let size = source.len()?;
        if size < (HEADER_LEN + FOOTER_LEN) as u64 {
            return Err(corrupted(&path, "the file is too short"));
        }
        let mut footer = [0; FOOTER_LEN];
        source.read_exact_at(&mut footer, size - FOOTER_LEN as u64)?;
        let (rest, magic) = footer.split_at(FOOTER_LEN - 4);
        if magic != MAGIC {
            return Err(corrupted(&path, "this is not a sorted file"));
        }
        let version = u16::from_le_bytes([rest[36], rest[37]]);
        if version > VERSION {
            return Err(IndexPersistenceError::UnsupportedVersion {
                found: version,
                supported: VERSION,
            });
        }
        let (fields, crc) = rest.split_at(32);
        if crc32fast::hash(fields).to_le_bytes() != crc[..4] {
            return Err(corrupted(&path, "the footer checksum does not match"));
        }
        let word = |at: usize| {
            let mut word = [0; 8];
            word.copy_from_slice(&fields[at..at + 8]);
            u64::from_le_bytes(word)
        };
        let half = |at: usize| {
            u32::from_le_bytes([fields[at], fields[at + 1], fields[at + 2], fields[at + 3]])
        };

        let mut reader = Self {
            source,
            path,
            number,
            size,
            records: word(24),
            index: Vec::new(),
            bloom: Bloom::build(&[]),
            keyring,
            key_version: None,
        };
        let index = reader.section(Section::Index, word(0), half(8))?;
        let mut head = [0; HEAD_LEN];
        reader.source.read_exact_at(&mut head, word(0))?;
        reader.key_version = key_version(&head);
        let (entries, rest) = index.as_chunks::<INDEX_ENTRY>();
        if !rest.is_empty() {
            return Err(corrupted(&reader.path, "the block index is cut off"));
        }
        for entry in entries {
            let block = parse_block(entry)
                .ok_or_else(|| corrupted(&reader.path, "the index has an unknown record kind"))?;
            reader.index.push(block);
        }
        let bloom = reader.section(Section::Bloom, word(12), half(20))?;
        reader.bloom = Bloom::from_bytes(&bloom)
            .ok_or_else(|| corrupted(&reader.path, "the bloom filter is cut off"))?;
        Ok(reader)
    }

    fn section(&self, section: Section, offset: u64, len: u32) -> Result<Vec<u8>> {
        // Check before the allocation: a bad length must not take 4 GB.
        if offset
            .checked_add(u64::from(len))
            .is_none_or(|end| end > self.size)
        {
            return Err(corrupted(&self.path, "a block ends after the file"));
        }
        let mut bytes = vec![0; len as usize];
        self.source.read_exact_at(&mut bytes, offset)?;
        let place = Place {
            section,
            file: self.number,
            offset,
        };
        unseal(&bytes, place, self.keyring.as_ref(), &self.path)
    }

    pub(crate) fn number(&self) -> u64 {
        self.number
    }

    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    /// The version of the key that sealed the file, or `None` for plaintext.
    pub(crate) fn key_version(&self) -> Option<u32> {
        self.key_version
    }

    #[cfg(test)]
    pub(crate) fn records(&self) -> u64 {
        self.records
    }

    /// The record of `key` in this file: `Some(None)` is a deletion marker.
    pub(crate) fn get(&self, key: Key, cache: &BlockCache) -> Result<Option<Value>> {
        if !self.bloom.may_hold(&key) {
            return Ok(None);
        }
        let at = self.index.partition_point(|block| block.last < key);
        let Some(block) = self.index.get(at) else {
            return Ok(None);
        };
        let mut bytes = Cursor::new(self.block(block, cache)?);
        while let Some(head) = bytes.next_head(&self.path)? {
            if head.key == key {
                return Ok(Some(bytes.value(&head)));
            }
            if head.key > key {
                break;
            }
        }
        Ok(None)
    }

    /// The records of `block`, from `cache` if it has them.
    fn block(&self, block: &Block, cache: &BlockCache) -> Result<Arc<Vec<u8>>> {
        if let Some(bytes) = cache.get(self.number, block.offset) {
            return Ok(bytes);
        }
        let bytes = Arc::new(self.section(Section::Records, block.offset, block.len)?);
        cache.insert(self.number, block.offset, Arc::clone(&bytes));
        Ok(bytes)
    }

    /// The records from `from` on, in key order. Does not use the cache: a scan
    /// opens each block one time, and would push out the blocks that reads use.
    pub(crate) fn scan(self: &Arc<Self>, from: Key) -> FileScan {
        FileScan {
            next_block: self.index.partition_point(|block| block.last < from),
            file: Arc::clone(self),
            from,
            block: Cursor::new(Vec::new()),
        }
    }
}

fn parse_block(entry: &[u8; INDEX_ENTRY]) -> Option<Block> {
    let (key, rest) = entry.split_first_chunk::<{ Key::LEN }>()?;
    let (offset, rest) = rest.split_first_chunk::<8>()?;
    let len = rest.first_chunk::<4>()?;
    Some(Block {
        last: Key::from_bytes(key)?,
        offset: u64::from_le_bytes(*offset),
        len: u32::from_le_bytes(*len),
    })
}

/// Reads the records of one opened block.
struct Cursor {
    bytes: Arc<Vec<u8>>,
    at: usize,
}

struct Head {
    key: Key,
    present: bool,
    value: std::ops::Range<usize>,
}

impl Cursor {
    fn new(bytes: impl Into<Arc<Vec<u8>>>) -> Self {
        Self {
            bytes: bytes.into(),
            at: 0,
        }
    }

    fn next_head(&mut self, path: &Path) -> Result<Option<Head>> {
        if self.at == self.bytes.len() {
            return Ok(None);
        }
        let head = self
            .parse()
            .ok_or_else(|| corrupted(path, "a record is cut off or has an unknown kind"))?;
        self.at = head.value.end;
        Ok(Some(head))
    }

    fn parse(&self) -> Option<Head> {
        let (key, rest) = self
            .bytes
            .get(self.at..)?
            .split_first_chunk::<{ Key::LEN }>()?;
        let (flag, rest) = rest.split_first()?;
        let len = u32::from_le_bytes(*rest.first_chunk::<4>()?) as usize;
        let start = self.at + RECORD_HEAD;
        let end = start.checked_add(len)?;
        if end > self.bytes.len() {
            return None;
        }
        Some(Head {
            key: Key::from_bytes(key)?,
            present: match *flag {
                PRESENT => true,
                DELETED => false,
                _ => return None,
            },
            value: start..end,
        })
    }

    fn value(&self, head: &Head) -> Value {
        head.present
            .then(|| self.bytes[head.value.clone()].to_vec())
    }
}

/// Reads a file from start to end, one block at a time.
pub(crate) struct FileScan {
    file: Arc<FileReader>,
    from: Key,
    next_block: usize,
    block: Cursor,
}

impl FileScan {
    fn step(&mut self) -> Result<Option<Record>> {
        loop {
            while let Some(head) = self.block.next_head(&self.file.path)? {
                if head.key >= self.from {
                    let value = self.block.value(&head);
                    return Ok(Some(Record {
                        key: head.key,
                        value,
                    }));
                }
            }
            let Some(block) = self.file.index.get(self.next_block) else {
                return Ok(None);
            };
            self.next_block += 1;
            let bytes = self
                .file
                .section(Section::Records, block.offset, block.len)?;
            self.block = Cursor::new(bytes);
        }
    }
}

impl Iterator for FileScan {
    type Item = Result<Record>;

    fn next(&mut self) -> Option<Self::Item> {
        let step = self.step().transpose();
        if matches!(step, Some(Err(_))) {
            // End after an error: the rest of the file cannot be trusted.
            self.next_block = self.file.index.len();
            self.block = Cursor::new(Vec::new());
        }
        step
    }
}

#[cfg(test)]
mod tests;
