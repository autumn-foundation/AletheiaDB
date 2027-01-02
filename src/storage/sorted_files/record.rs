//! Keys, records and batches.

/// What a record holds. The number is on disk and is the first part of the
/// sort order, so never change or reuse one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub(crate) enum Kind {
    /// The current state of a node.
    Node = 1,
    /// The current state of an edge.
    Edge = 2,
    /// One version of a node.
    NodeVersion = 3,
    /// One version of an edge.
    EdgeVersion = 4,
    /// The key of a version, found by its version ID.
    VersionKey = 5,
    /// A label or property key. Records name it by its number.
    Name = 6,
    /// A node version of the cold tier. These four are found by version ID:
    /// `entity` is the version ID.
    ColdNode = 7,
    /// An edge version of the cold tier.
    ColdEdge = 8,
    /// The link of a [`Self::ColdNode`]: the version without its content.
    ColdNodeLink = 9,
    /// The link of a [`Self::ColdEdge`].
    ColdEdgeLink = 10,
    /// The totals of the cold tier. There is one.
    ColdTotals = 11,
}

impl Kind {
    fn from_byte(byte: u8) -> Option<Self> {
        Some(match byte {
            1 => Self::Node,
            2 => Self::Edge,
            3 => Self::NodeVersion,
            4 => Self::EdgeVersion,
            5 => Self::VersionKey,
            6 => Self::Name,
            7 => Self::ColdNode,
            8 => Self::ColdEdge,
            9 => Self::ColdNodeLink,
            10 => Self::ColdEdgeLink,
            11 => Self::ColdTotals,
            _ => return None,
        })
    }
}

/// The key of a record. Records sort by kind, then entity, then version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Key {
    pub(crate) kind: Kind,
    pub(crate) entity: u64,
    pub(crate) version: u64,
}

impl Key {
    /// Bytes a key takes in a file.
    pub(crate) const LEN: usize = 17;

    /// The key of a node or edge in its current state.
    pub(crate) const fn current(kind: Kind, entity: u64) -> Self {
        Self {
            kind,
            entity,
            version: 0,
        }
    }

    pub(crate) fn to_bytes(self) -> [u8; Self::LEN] {
        let mut out = [0; Self::LEN];
        out[0] = self.kind as u8;
        out[1..9].copy_from_slice(&self.entity.to_be_bytes());
        out[9..].copy_from_slice(&self.version.to_be_bytes());
        out
    }

    /// `None` for a kind that this build does not know.
    pub(crate) fn from_bytes(bytes: &[u8; Self::LEN]) -> Option<Self> {
        let word = |at: usize| {
            let mut word = [0; 8];
            word.copy_from_slice(&bytes[at..at + 8]);
            u64::from_be_bytes(word)
        };
        Some(Self {
            kind: Kind::from_byte(bytes[0])?,
            entity: word(1),
            version: word(9),
        })
    }
}

/// A value, or `None` for a deletion marker.
pub(crate) type Value = Option<Vec<u8>>;

/// One record of a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Record {
    pub(crate) key: Key,
    pub(crate) value: Value,
}

/// The changes that one save writes.
#[derive(Default)]
pub(crate) struct Batch {
    records: Vec<Record>,
}

impl Batch {
    /// Write the current state of a node or edge.
    pub(crate) fn put_current(&mut self, kind: Kind, entity: u64, value: Vec<u8>) {
        debug_assert!(matches!(kind, Kind::Node | Kind::Edge));
        self.push(Key::current(kind, entity), Some(value));
    }

    /// Mark a node or edge as gone from the current state.
    pub(crate) fn delete_current(&mut self, kind: Kind, entity: u64) {
        debug_assert!(matches!(kind, Kind::Node | Kind::Edge));
        self.push(Key::current(kind, entity), None);
    }

    /// Write one version, and the record that finds it by its version ID.
    pub(crate) fn put_version(&mut self, kind: Kind, entity: u64, version: u64, value: Vec<u8>) {
        debug_assert!(matches!(kind, Kind::NodeVersion | Kind::EdgeVersion));
        let key = Key {
            kind,
            entity,
            version,
        };
        self.push(
            Key::current(Kind::VersionKey, version),
            Some(key.to_bytes().to_vec()),
        );
        self.push(key, Some(value));
    }

    /// Take out one version that moved to another store.
    pub(crate) fn delete_version(&mut self, key: Key) {
        debug_assert!(matches!(key.kind, Kind::NodeVersion | Kind::EdgeVersion));
        self.push(Key::current(Kind::VersionKey, key.version), None);
        self.push(key, None);
    }

    /// Write the text of a name.
    pub(crate) fn put_name(&mut self, number: u32, text: &str) {
        self.push(
            Key::current(Kind::Name, u64::from(number)),
            Some(text.as_bytes().to_vec()),
        );
    }

    /// Write a record that has no rule of its own above.
    pub(crate) fn put(&mut self, key: Key, value: Vec<u8>) {
        self.push(key, Some(value));
    }

    /// Mark any record as gone.
    #[cfg(test)]
    pub(crate) fn delete(&mut self, key: Key) {
        self.push(key, None);
    }

    fn push(&mut self, key: Key, value: Value) {
        self.records.push(Record { key, value });
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// The records in key order, one for each key: the last one written.
    pub(crate) fn into_sorted(mut self) -> Vec<Record> {
        self.records.reverse();
        self.records.sort_by_key(|record| record.key);
        self.records.dedup_by_key(|record| record.key);
        self.records
    }
}

#[cfg(test)]
mod tests;
