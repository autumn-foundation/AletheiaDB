//! On-chain records: a per-transaction record and a head checkpoint (Issue #3351).
//!
//! Each type has a self-describing, length-framed binary codec used by
//! [`super::store`], and (behind the `serde` feature) a JSON representation with
//! digests rendered as lowercase hex for external export / anchoring.

use super::canonical::{ChainDigest, ChainHashAlgorithm, EntityKind};
use super::error::{ChainError, ChainResult};

/// A sealed record for one committed transaction.
///
/// `digest` is `chain_step(prev_digest, tx_digest(commit_ts, tx_id, leaves))`,
/// where `prev_digest` is the previous record's digest (or the genesis digest
/// for `seq == 1`). The record is self-contained: it carries the leaves and the
/// entity refs that produced them so a verifier can recompute everything.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChainTxRecord {
    /// Monotonic sequence number (genesis is `0`; first real tx is `1`).
    pub seq: u64,
    /// Commit timestamp (micros since epoch) — the primary ordering key.
    pub commit_ts: i64,
    /// Logical counter of the HLC commit timestamp — the tie-breaker so two
    /// transactions sharing a wallclock microsecond stay distinct and ordered
    /// (Issue #3351 finding 4). Bound into `tx_digest` alongside `commit_ts`.
    pub commit_ts_logical: u32,
    /// The committing transaction's id. Record metadata only — NOT bound into
    /// `tx_digest` (a post-crash rebuild cannot recover it; see
    /// [`tx_digest`](super::canonical::tx_digest)).
    pub tx_id: u64,
    /// The WAL LSN this record is anchored at (for truncation/recovery).
    pub anchor_lsn: u64,
    /// Per-version leaf hashes, in the same order as `entity_refs`.
    #[cfg_attr(feature = "serde", serde(with = "hex_vec"))]
    pub leaves: Vec<ChainDigest>,
    /// `(kind, entity_id, version_id)` for each leaf, in leaf order.
    pub entity_refs: Vec<(EntityKind, u64, u64)>,
    /// This record's chained digest.
    #[cfg_attr(feature = "serde", serde(with = "hex_digest"))]
    pub digest: ChainDigest,
}

/// An exported/checkpointed head of the chain — the external anchor used to
/// prove append-only extension (rollback/fork detection).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChainHead {
    /// Sequence number of the head record (`0` for a bare genesis).
    pub seq: u64,
    /// The head record's chained digest.
    #[cfg_attr(feature = "serde", serde(with = "hex_digest"))]
    pub digest: ChainDigest,
    /// Commit timestamp of the head record (micros).
    pub commit_ts: i64,
    /// WAL LSN the head is anchored at.
    pub anchor_lsn: u64,
    /// The genesis digest this chain was seeded with.
    #[cfg_attr(feature = "serde", serde(with = "hex_digest"))]
    pub genesis_digest: ChainDigest,
}

impl ChainHead {
    /// Construct the genesis head (seq 0) for a chain enabled at
    /// `(enable_lsn, enable_ts)` that hashes with `digest`. Its `digest` equals
    /// its `genesis_digest`, so it seeds `chain_step` for the first real
    /// transaction.
    #[must_use]
    pub fn genesis(digest: ChainHashAlgorithm, enable_lsn: u64, enable_ts: i64) -> Self {
        let g = super::canonical::genesis_digest(digest, enable_lsn, enable_ts);
        ChainHead {
            seq: 0,
            digest: g,
            commit_ts: enable_ts,
            anchor_lsn: enable_lsn,
            genesis_digest: g,
        }
    }

    /// The hash this head's chain uses, from its genesis digest.
    #[must_use]
    pub fn hash_algorithm(&self) -> ChainHashAlgorithm {
        self.genesis_digest.algorithm()
    }
}

// ---------------------------------------------------------------------------
// Binary codecs (used by the append-only store; independent of serde).
// ---------------------------------------------------------------------------

/// A minimal big-endian byte reader with bounds checks.
pub(super) struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub(super) fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> ChainResult<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| ChainError::BadFraming("length overflow".into()))?;
        if end > self.buf.len() {
            return Err(ChainError::BadFraming(format!(
                "unexpected end of buffer: need {n} bytes at offset {}",
                self.pos
            )));
        }
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn u64(&mut self) -> ChainResult<u64> {
        let b = self.take(8)?;
        let mut arr = [0u8; 8];
        arr.copy_from_slice(b);
        Ok(u64::from_be_bytes(arr))
    }

    fn u32(&mut self) -> ChainResult<u32> {
        let b = self.take(4)?;
        let mut arr = [0u8; 4];
        arr.copy_from_slice(b);
        Ok(u32::from_be_bytes(arr))
    }

    fn i64(&mut self) -> ChainResult<i64> {
        Ok(self.u64()? as i64)
    }

    fn u8(&mut self) -> ChainResult<u8> {
        Ok(self.take(1)?[0])
    }

    fn digest(&mut self, hash: ChainHashAlgorithm) -> ChainResult<ChainDigest> {
        let b = self.take(hash.output_len())?;
        ChainDigest::from_slice(b)
            .ok_or_else(|| ChainError::BadFraming(format!("invalid {hash} digest length")))
    }

    /// A `u64`-prefixed count, guarded against absurd values so a corrupt length
    /// cannot trigger a huge pre-allocation.
    fn count(&mut self, remaining_min_per_item: usize) -> ChainResult<usize> {
        let n = self.u64()? as usize;
        // Each item consumes at least `remaining_min_per_item` bytes; reject a
        // count that cannot possibly fit in the remaining buffer.
        let remaining = self.buf.len().saturating_sub(self.pos);
        if remaining_min_per_item > 0 && n > remaining / remaining_min_per_item + 1 {
            return Err(ChainError::BadFraming(format!(
                "declared count {n} exceeds buffer capacity"
            )));
        }
        Ok(n)
    }
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}

impl ChainTxRecord {
    /// Encode the record to its self-contained binary payload (no outer frame).
    pub(super) fn encode(&self) -> Vec<u8> {
        let digest_len = self.digest.as_bytes().len();
        let mut out = Vec::with_capacity(
            32 + (self.leaves.len() + 1) * digest_len + self.entity_refs.len() * 17,
        );
        put_u64(&mut out, self.seq);
        put_u64(&mut out, self.commit_ts as u64);
        put_u32(&mut out, self.commit_ts_logical);
        put_u64(&mut out, self.tx_id);
        put_u64(&mut out, self.anchor_lsn);
        put_u64(&mut out, self.leaves.len() as u64);
        for leaf in &self.leaves {
            out.extend_from_slice(leaf.as_bytes());
        }
        put_u64(&mut out, self.entity_refs.len() as u64);
        for (kind, id, vid) in &self.entity_refs {
            out.push(kind.tag());
            put_u64(&mut out, *id);
            put_u64(&mut out, *vid);
        }
        out.extend_from_slice(self.digest.as_bytes());
        out
    }

    /// Decode a record of a chain that hashes with `hash` from a binary
    /// payload (exactly one record; trailing bytes are an error).
    pub(super) fn decode(bytes: &[u8], hash: ChainHashAlgorithm) -> ChainResult<Self> {
        let mut r = Reader::new(bytes);
        let rec = Self::read_from(&mut r, hash)?;
        if r.pos != bytes.len() {
            return Err(ChainError::BadFraming(
                "trailing bytes after record payload".into(),
            ));
        }
        Ok(rec)
    }

    fn read_from(r: &mut Reader<'_>, hash: ChainHashAlgorithm) -> ChainResult<Self> {
        let seq = r.u64()?;
        let commit_ts = r.i64()?;
        let commit_ts_logical = r.u32()?;
        let tx_id = r.u64()?;
        let anchor_lsn = r.u64()?;
        let n_leaves = r.count(hash.output_len())?;
        let mut leaves = Vec::with_capacity(n_leaves);
        for _ in 0..n_leaves {
            leaves.push(r.digest(hash)?);
        }
        let n_refs = r.count(17)?;
        let mut entity_refs = Vec::with_capacity(n_refs);
        for _ in 0..n_refs {
            let tag = r.u8()?;
            let kind = EntityKind::from_tag(tag)
                .ok_or_else(|| ChainError::Corrupt(format!("invalid entity-kind tag {tag}")))?;
            let id = r.u64()?;
            let vid = r.u64()?;
            entity_refs.push((kind, id, vid));
        }
        let digest = r.digest(hash)?;
        Ok(ChainTxRecord {
            seq,
            commit_ts,
            commit_ts_logical,
            tx_id,
            anchor_lsn,
            leaves,
            entity_refs,
            digest,
        })
    }
}

impl ChainHead {
    /// Encode the head to its self-contained binary payload (no outer frame).
    pub(super) fn encode(&self) -> Vec<u8> {
        let digest_len = self.digest.as_bytes().len();
        let mut out = Vec::with_capacity(24 + 2 * digest_len);
        put_u64(&mut out, self.seq);
        out.extend_from_slice(self.digest.as_bytes());
        put_u64(&mut out, self.commit_ts as u64);
        put_u64(&mut out, self.anchor_lsn);
        out.extend_from_slice(self.genesis_digest.as_bytes());
        out
    }

    /// Decode the head of a chain that hashes with `hash` from a binary
    /// payload.
    pub(super) fn decode(bytes: &[u8], hash: ChainHashAlgorithm) -> ChainResult<Self> {
        let mut r = Reader::new(bytes);
        let seq = r.u64()?;
        let digest = r.digest(hash)?;
        let commit_ts = r.i64()?;
        let anchor_lsn = r.u64()?;
        let genesis_digest = r.digest(hash)?;
        Ok(ChainHead {
            seq,
            digest,
            commit_ts,
            anchor_lsn,
            genesis_digest,
        })
    }
}

// ---------------------------------------------------------------------------
// serde hex helpers.
// ---------------------------------------------------------------------------

#[cfg(feature = "serde")]
mod hex_digest {
    use super::ChainDigest;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(d: &ChainDigest, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::super::canonical::to_hex(d))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<ChainDigest, D::Error> {
        let s = String::deserialize(d)?;
        super::super::canonical::from_hex(&s)
            .ok_or_else(|| serde::de::Error::custom("invalid hex digest (expected 32 or 48 bytes)"))
    }
}

#[cfg(feature = "serde")]
mod hex_vec {
    use super::ChainDigest;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(v: &[ChainDigest], s: S) -> Result<S::Ok, S::Error> {
        let hexed: Vec<String> = v.iter().map(super::super::canonical::to_hex).collect();
        hexed.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<ChainDigest>, D::Error> {
        let hexed = Vec::<String>::deserialize(d)?;
        hexed
            .iter()
            .map(|s| {
                super::super::canonical::from_hex(s).ok_or_else(|| {
                    serde::de::Error::custom("invalid hex digest (expected 32 or 48 bytes)")
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
