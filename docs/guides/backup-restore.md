# Backup and Restore

AletheiaDB provides a portable backup/restore mechanism that captures the complete
bi-temporal state of a database — current nodes and edges, every version in the
hot/warm tiers, every version in the cold (Redb) tier, and the string interner —
into a single, self-contained artifact file (`*.albk`).

`.albk` artifacts also serve as the initial-sync mechanism for asynchronous
replication (Issue #3355): `AletheiaDB::bootstrap_replica` fetches a
primary's current snapshot over the network in exactly this format before
resuming streaming from its recorded `source_lsn`. See the
[Replication Guide](replication-guide.md#bootstrap--resume) for details.

## Quick Start

### Rust API

```rust
use aletheiadb::AletheiaDB;
use std::path::Path;

// --- Backup ---
let db = AletheiaDB::new()?;
// ... write data ...
let summary = db.backup(Path::new("/backups/snapshot.albk"))?;
println!("backed up {} node versions, {} edge versions ({} bytes)",
    summary.node_versions, summary.edge_versions, summary.bytes_written);

// --- Restore (ephemeral, in-memory) ---
let restored = AletheiaDB::restore(Path::new("/backups/snapshot.albk"))?;

// --- Restore (durable, into an empty data directory) ---
AletheiaDB::restore_to_data_dir(
    Path::new("/backups/snapshot.albk"),
    Path::new("/var/lib/myapp/db"),
)?;
```

### CLI

```bash
# Backup the database configured via ALETHEIADB_DATA_DIR
ALETHEIADB_DATA_DIR=/var/lib/myapp/db aletheia backup /backups/snapshot.albk

# Restore into a fresh, empty target directory
ALETHEIADB_DATA_DIR=/var/lib/myapp/db-restored aletheia restore /backups/snapshot.albk
```

## Encrypted backups

The backup of a database with encryption at rest is encrypted too, so a
copied or stolen `.albk` is no more readable than the data directory
([ADR-0028](../adr/0028-encryption-at-rest.md), "backup exposure"). The body
is sealed with the database's index key, in the same `AEIX` framing the index
files use, and the artifact records the KDF that key came from (format
version `9`).

A restore needs the same master key. The keyless `restore` and
`restore_to_data_dir` refuse an encrypted artifact with
`BackupError::EncryptedArtifact`; a different key fails with
`BackupError::DecryptionFailed`.

```rust
use aletheiadb::encryption::config::EncryptionConfig;

let key = EncryptionConfig::file_based("/etc/aletheiadb/mek.key");
let restored = AletheiaDB::restore_encrypted(Path::new("/backups/snapshot.albk"), &key)?;
AletheiaDB::restore_to_data_dir_encrypted(
    Path::new("/backups/snapshot.albk"),
    Path::new("/var/lib/myapp/db"),
    &key,
)?;
```

```bash
ALETHEIADB_DATA_DIR=/var/lib/myapp/db-restored \
  aletheia restore /backups/snapshot.albk --key-file /etc/aletheiadb/mek.key
# or --env-var NAME, or the [encryption] section of ALETHEIADB_CONFIG
```

Only the key provider of the config matters: the KDF and algorithm come from
the artifact. A restored database is encrypted at rest under the same key:
`restore_to_data_dir_encrypted` writes its index files encrypted and records
the key source (`encryption.state`) and KDF (`key_derivation.state`) in
`data_dir/indexes`, so `AletheiaDB::open(data_dir)` reopens it. After a key
rotation, a backup is sealed with the newest index key; keep the master key
an older backup was taken under for as long as you keep that backup.

Point-in-time restore reads plaintext artifacts and WAL archives only, so it
refuses an encrypted base backup. Replica bootstrap keeps the plaintext
snapshot form, because the replica holds no copy of the primary's key
(protect the replication channel with TLS).

## API Reference

### `AletheiaDB::backup(&self, path: &Path) -> Result<BackupSummary>`

Creates a portable backup artifact at `path`.

- The artifact is written **atomically** via a temp-file + rename pattern: an
  interrupted backup never leaves a partial file at `path`.
- A single Arc-COW snapshot is taken at the current WAL LSN so the artifact
  represents a **consistent point in time**. Concurrent writes are either fully
  included (committed before the snapshot) or fully excluded.
- Cold-tier versions are scanned outside the historical read-lock to avoid
  blocking live queries during disk I/O.

`BackupSummary` fields:

| Field | Type | Description |
|---|---|---|
| `node_versions` | `u64` | Total node versions captured (hot + cold) |
| `edge_versions` | `u64` | Total edge versions captured (hot + cold) |
| `current_node_count` | `u64` | Live nodes in the current-state store |
| `current_edge_count` | `u64` | Live edges in the current-state store |
| `bytes_written` | `u64` | Compressed artifact size in bytes |
| `source_lsn` | `u64` | WAL LSN at the time of the snapshot |

### `AletheiaDB::restore(path: &Path) -> Result<AletheiaDB>`

Restores into a fresh **ephemeral** (in-memory) instance. The returned database
behaves identically to one created with `AletheiaDB::new()`. The backing temp
directory is held alive for the lifetime of the returned instance.

### `AletheiaDB::restore_to_data_dir(path: &Path, data_dir: &Path) -> Result<AletheiaDB>`

Restores into a **durable** directory at `data_dir`.

- Returns `Error::Backup(BackupError::TargetNotEmpty)` if `data_dir` already
  contains index files — preventing accidental data overwrites.
- On success the database is persisted to `data_dir` and can be reopened later
  with a durable `AletheiaDBConfig` pointing at that directory.

## Artifact Format

| Offset | Size | Description |
|---|---|---|
| 0 | 4 B | Magic: `ALBK` |
| 4 | 2 B | Format version (little-endian `u16`), currently `8` |
| 6 | N B | Zstd-compressed bitcode payload |

Older format versions (1–7) still restore; `read_artifact` upgrades each frozen
legacy shape to the current one. See `BACKUP_FORMAT_VERSION`'s version history
in `src/storage/backup.rs`.

The payload is a `BackupPayload` struct containing:
- `StringInternerData` — the string interner table, holding only the strings
  this database's data references (every other position is an empty string, so
  a tenant's backup carries no other tenant's labels, keys or values)
- `GraphIndexData` — current-state nodes and edges
- `TemporalIndexData` — all node/edge versions with bi-temporal intervals
- `schema_constraints` — declared property-type / required-key constraints (#3378)
- `unique_constraints` — declared uniqueness constraints (#3218)
- `keyring_sidecar` — the crypto-shred subject keyring / designation registry
  (#3665): designations, wrapped per-subject DEKs, erased-state, `erased_at`,
  and attestations. Empty when crypto-shred is unused. **A v7 archive that
  carries a keyring is key-bearing** (the wrapped DEKs are MEK-encrypted) — see
  the security note below.
- `vector_indexes` — the vector and temporal vector index configs (#3890).
  See [Vector indexes](#vector-indexes).
- Metadata: `created_at_micros`, `source_lsn`, version counts

> **Security — a v7 `.albk` may be key-bearing.** When the source database used
> crypto-shred, the archive embeds the subject keyring: wrapped per-subject DEKs
> (encrypted under the MEK) plus the designation registry. The MEK itself is
> **never** in the archive, so the wrapped DEKs are useless without the separate
> key file — but you must still protect the archive like key material. An
> **erased** subject's wrapped DEK is `None` and thus physically absent from the
> archive, so erasure survives backup→restore. A backup taken **before** a
> subject was erased still contains that subject's (recoverable) wrapped DEK —
> the standard crypto-shred pre-erasure caveat (AC7): track and destroy stale
> pre-erasure archives.
>
> **Integrity is assumed out-of-band (the CRC is not a MAC).** The keyring
> sidecar carries a CRC-32 checksum that catches accidental corruption but does
> not authenticate the archive; an attacker able to rewrite the file at rest
> could delete an erasure's audit record undetected. Protect archive integrity
> and authenticity via the filesystem/transport layer. Whole-archive signing is
> a possible future slice.

## Vector indexes

The backup records the config of each vector index and each temporal vector
index (Issue #3890). It does not record the HNSW files: the vectors are in the
node properties.

Each restore path (`restore`, `restore_to_data_dir`, PITR, replica bootstrap,
`restore_tenant`) enables each index again after the data is complete:

- The restore fills a vector index from the current nodes. It skips a vector
  that the index does not accept (a wrong dimension, NaN, or infinity).
- A temporal vector index is rebuilt from history (see ADR-0063). PITR does
  this after the WAL replay, so the index includes the replayed writes.
- `restore_to_data_dir` writes the index files before it returns. A reopen
  enables the indexes again. If a step after the file copy fails,
  `restore_to_data_dir` removes `data_dir/indexes`, so you can try again.

Limits:

- The backup does not record a config with a custom metric, because it
  cannot store a closure. It also does not record a temporal index on that
  property. It logs a warning.
- The restore makes a memory-mapped config an in-memory index. The file path
  is on the source host.
- The restore reserves at most `max(1024, node count)` slots for each index.
  The index grows when necessary.
- A vector index property name must be one path part of 1 to 255 bytes, with
  no `/`, `\`, or NUL. The restore refuses other names from an archive.
- If the restore cannot enable an index, it logs a warning and continues. The
  data is complete. Enable the index again with `rebuild_vector_index` or
  `enable_temporal_vector_index`. If the index files cannot be written,
  `restore_to_data_dir` fails.
- Each index makes the restore slower, because the restore rebuilds it.
- After a reopen, a current-state index uses the default quantization and
  capacity. The index files (`meta.idx`) do not store them. This is also
  true for a reopen with no restore.
- A v1–v7 archive has no configs. It restores with no vector index.
- A build that reads only format 7 refuses a format 8 archive. Upgrade the
  replicas before the primary.

## Property indexes

The backup does not record [property indexes](property-indexes.md). Queries on
the restored database give the same rows, but slower. After a restore, enable
each index again:

- `restore` and `restore_to_data_dir`: from Rust, or with the
  `enable_property_index` MCP tool.
- A replica that bootstraps from the primary: see
  [Property indexes](replication-guide.md#limitations) in the replication guide.

## Error Types

| Variant | When |
|---|---|
| `BackupError::Io(String)` | File system or I/O failure |
| `BackupError::Serialization(String)` | Bitcode encode/decode failure |
| `BackupError::BadMagic` | File is not a valid `.albk` artifact |
| `BackupError::IncompatibleVersion { found, supported }` | Artifact was written by a newer AletheiaDB version |
| `BackupError::TargetNotEmpty` | `restore_to_data_dir` called on a non-empty directory |
| `BackupError::Corrupt(String)` | Data integrity check failed |
| `BackupError::EncryptedArtifact` | A keyless restore of the backup of an encrypted database |
| `BackupError::DecryptionFailed(String)` | The supplied master key does not open an encrypted backup, or the artifact was altered |

## Consistency and Atomicity Guarantees

- **Write atomicity**: artifact is written to a temp file, fsynced, then renamed.
  A crash mid-backup leaves no partial artifact at the target path.
- **Read consistency**: the backup captures one LSN-anchored snapshot. No
  concurrent write appears partially.
- **Restore atomicity**: data is materialized into a temp directory first; only
  once fully written is the DB opened from it. A crash mid-restore leaves `data_dir`
  untouched (for `restore_to_data_dir`). A point-in-time restore replays into
  `data_dir` itself. If it fails, it removes the `indexes/` and `wal/` it created;
  if the process is killed, remove them before you retry.

## Tier Independence

Cold-tier versions are folded into the hot set inside the artifact. After restore
the database starts with all versions in the hot tier and migrates them to cold
storage according to the target instance's own tiered-storage policy. This means
a backup taken from a database with cold storage enabled can be restored into an
instance without cold storage (and vice versa) with no version loss.

## Format Version Contract

- The current format version is `8` (see `BACKUP_FORMAT_VERSION` and its
  version history in `src/storage/backup.rs`).
- Older artifacts (versions `1`–`7`) still restore: `read_artifact` decodes each
  frozen legacy payload shape and upgrades it to the current one.
- Version `9` is an encrypted version-8 payload (see
  [Encrypted backups](#encrypted-backups)). A database without encryption
  still writes version `8`.
- Artifacts with an unknown (higher) `format_version` are rejected with
  `BackupError::IncompatibleVersion { found, supported: 9 }`.

## CLI Integration

```text
aletheia backup  <output_path>   # backup → prints JSON summary
aletheia restore <input_path>    # restore → ALETHEIADB_DATA_DIR must be set and empty
aletheia restore <input_path> --key-file <path>   # an encrypted backup (or --env-var NAME)

# Point-in-time restore (Issue #3374): replay an archived WAL over the base
# to a target transaction-time coordinate (see "Point-in-Time Restore" below).
# In-window target -> partial restore; no target / --latest -> full replay to
# the tail; an explicit target above the tail is an error.
aletheia restore <input_path> --wal-archive <dir> [--as-of <iso8601|micros> | --lsn <n> | --latest] [--dry-run]
```

JSON output from `aletheia backup`:

```json
{
  "ok": true,
  "bytes_written": 143827,
  "node_versions": 12500,
  "edge_versions": 48200,
  "current_node_count": 10000,
  "current_edge_count": 40000,
  "source_lsn": 98765
}
```

## Point-in-Time Restore (PITR)

Plain restore recovers a database to the moment a `.albk` backup was taken. **Point-in-time
restore** (Issue #3374) reaches *any* transaction-time coordinate between the backup and the
present, by replaying an **archived WAL chain** over the base backup and **stopping** at an
operator-chosen target. Use it when recorded history after a point is *unwanted* — a bad batch
job, a compromised credential, a runaway agent, a compliance-mandated rollback of a bad
ingestion — and you need a running database whose recorded state ends at the last known-good
moment, with bounded, known data loss (only the unwanted suffix).

> PITR targets **transaction time only**. Restoring "to a valid time" is a category error:
> valid time is a query dimension (`AS OF VALID_TIME`), not a physical recovery coordinate.
> When history itself is intact, use bi-temporal `AS OF` reads instead — PITR is for when the
> recorded tail is *unwanted*, not merely *old*.

### Prerequisite: an operator-managed WAL archive

PITR reaches only as far as the **base backup + archived WAL chain** allow. The WAL archive is a
directory of the WAL segment files (`*.log`) covering the window you want to restore into. In
v1 this archive is **operator-managed**: you must retain/copy WAL segments rather than letting
them be truncated after checkpoint or cold-tier migration.

Recommended retention runbook:

1. Take periodic base backups: `aletheia backup /backups/base-$(date +%s).albk`.
2. Continuously archive WAL segments to durable storage (e.g. `rsync`/object-store sync of the
   `wal/` directory). Keep segments for at least your target RPO window plus one backup interval.
   The database deletes old segments after each index save. Set `segments_to_retain` in the WAL
   configuration to more segments than can fill between two runs of the copy job. The default is 2
   segments of 64 MB (10 up to 0.6).
3. Do **not** delete archived segments that are newer than your oldest retained base backup —
   they are the replay chain PITR depends on.

RPO statement: with this configuration, the achievable RPO to any coordinate in the retention
window is **0 discarded good transactions** — the loss is exactly and only the operator-chosen
suffix.

### Inspecting the window (`--dry-run`)

Before restoring, inspect the achievable window and the blast radius of a target — without
materializing or opening anything:

```text
aletheia restore /backups/base.albk --wal-archive /archive/wal --dry-run
aletheia restore /backups/base.albk --wal-archive /archive/wal --as-of 2026-07-12T14:05:00Z --dry-run
```

The dry-run prints a `PitrPlan` as JSON:

```json
{
  "earliest": { "lsn": 98765, "timestamp_micros": 1783840000000000, "timestamp_rfc3339": "2026-07-12T13:59:00.000000Z" },
  "latest":   { "lsn": 120400, "timestamp_micros": 1783843200000000, "timestamp_rfc3339": "2026-07-12T14:40:00.000000Z" },
  "resolved_stop": { "lsn": 110230, "timestamp_micros": 1783840300000000, "timestamp_rfc3339": "2026-07-12T14:05:00.000000Z" },
  "transactions_applied": 842,
  "transactions_discarded": 205
}
```

`transactions_discarded` is the rollback blast radius: the count of committed transactions after
the target that this restore would drop.

### Performing the restore

```text
# Stop at a wall-clock coordinate (ISO 8601 / RFC 3339):
ALETHEIADB_DATA_DIR=/restore/side-by-side \
  aletheia restore /backups/base.albk --wal-archive /archive/wal --as-of 2026-07-12T14:05:00Z

# ...or at an exact WAL LSN (or microseconds-since-epoch for --as-of):
ALETHEIADB_DATA_DIR=/restore/side-by-side \
  aletheia restore /backups/base.albk --wal-archive /archive/wal --lsn 110230

# ...or replay the WHOLE archive to its tail (no target, or the --latest alias):
ALETHEIADB_DATA_DIR=/restore/side-by-side \
  aletheia restore /backups/base.albk --wal-archive /archive/wal --latest
```

`--as-of` and `--lsn` are **mutually exclusive**; pass exactly one (or neither).
Passing **no target** — a bare `--wal-archive`, or the explicit `--latest` alias —
performs a **full replay to the archived tail**; `--latest` is mutually exclusive
with `--as-of`/`--lsn`. The target directory (`ALETHEIADB_DATA_DIR`) must be empty,
matching plain restore's atomicity posture. If no transaction or constraint
change followed the backup, a full replay restores the base backup, and
`--dry-run` reports `latest` equal to `earliest` and a null `resolved_stop`.
The produced directory reopens through the canonical `AletheiaDB::open(data_dir)`
path with the target state intact.

Rust API:

```rust
use aletheiadb::{AletheiaDB, PitrTarget, Timestamp};

// Dry-run: inspect the window + blast radius.
let plan = AletheiaDB::inspect_pitr(&albk, &wal_archive, Some(PitrTarget::AsOf(target_ts)))?;

// Restore to a fresh, empty data dir.
let db = AletheiaDB::restore_to_data_dir_at(
    &albk, &wal_archive, PitrTarget::AsOf(target_ts), &data_dir,
)?;
```

### Band-boundary stop semantics

Every committed transaction is one atomic `[BeginTx .. CommitTx]` band in the WAL. PITR includes
the prefix of **whole bands** committed **at-or-before** the target and never a partial band. A
target that falls **between** two transactions lands on the earlier one (inclusive tie-break):
everything committed at-or-before the coordinate is present, everything after it is absent. An
incomplete trailing band (a crash-torn tail) is dropped. To replay *everything*, pass **no
target** / `--latest` (a full replay to the tail); an explicit target **above** the archived tail
is an error, and a target **below** the base backup fails (see next). Band selection parses whole
`[BeginTx .. CommitTx]` frames from the full WAL stream, so even if the base backup's `source_lsn`
lands *inside* a transaction frame, that frame is included or excluded whole — never split into
mis-timed singleton ops.

### Target outside the window

The achievable window is bounded **below** by the base backup — PITR cannot reconstruct a
coordinate before the backup from base + forward replay — and **above** by the archived WAL tail.
A target **outside** the window in either direction (below the base backup, or above the archived
tail) fails with a structured `BackupError::TargetOutsideWindow` naming the window
(`earliest`/`latest`); on the MCP surface this maps to `FAILED_PRECONDITION`. An above-tail target
is a deliberate error (not a silent full replay): to restore to the tail, pass **no target** or
`--latest`. Run `--dry-run` first to pick a reachable coordinate.

### Window crosses a vocabulary change

The WAL stores labels and property keys as raw interner ids, and the base `.albk` only carries the
interner as of `source_lsn`. If a transaction at-or-before the target introduced a **brand-new
label or property key** (an id the base interner does not define), PITR cannot resolve it — and
replaying it verbatim would **silently mislabel or drop data**, because the restored interner's
next id collides with the dangling one. PITR detects this before materializing anything and fails
with a structured `BackupError::WindowCrossesVocabularyChange { first_unresolved_id,
restored_interner_count }` (MCP `FAILED_PRECONDITION`). Take a fresh base backup that includes the
new vocabulary, or target a coordinate before the change.

### Side-by-side restore-then-switch flow

PITR always produces a **fresh** directory and never mutates the base backup, the WAL archive, or
your original (pre-incident) data directory. The recommended incident flow:

1. **Assess** — `--dry-run` against candidate targets to bound the blast radius.
2. **Restore side-by-side** — restore into a *new* empty directory (leave production untouched).
3. **Verify** — open the restored directory, run integrity/temporal spot checks, confirm the bad
   writes are gone and good writes are present.
4. **Switch** — cut traffic over to the restored instance (or promote its data directory).
5. **Retain** — keep the original directory until the switch is confirmed good.

### Constraints, provenance, and cold tier

- **Constraints (#3218)** declared before the target are re-established and enforced in the
  restored instance (including declarations that predate the base backup), and survive a reopen.
  A declaration or drop after the last transaction is part of the archived tail: `--latest`
  applies it, and `latest` in the `--dry-run` plan is its coordinate.
- **Provenance (#3224)** on replayed versions is preserved through PITR.
- **Cold tier (#3238)** coverage of the restored instance depends on what the base backup
  captured; the window bounds are stated in the same terms as `temporal_extent`.

## Performance Notes

- Backup throughput scales linearly with total version count. A 10K-node /
  50K-edge dataset with full history typically completes in under 5 seconds.
- The artifact is zstd-compressed (level 3 by default), reducing size 60–75%
  relative to uncompressed bitcode.
- Restore from a 10K/50K dataset: under 5 seconds (dominated by zstd
  decompression and index reconstruction).

## Limitations

### Shared string interner

The string interner is process-wide. Restore does not reset it: it interns the
artifact's labels and keys and translates the artifact's ids through them, so a restore
may run while other databases are open in the same process. A backup keeps only
the labels and keys its own data references, at their ids; the other positions of
its table are empty strings. The text of string properties comes after them.

> **Future work**: making the string interner instance-local will remove the
> empty positions from the table.

### Cold-tier memory usage

During backup, cold-tier historical versions (`scan_node_versions_cold` /
`scan_edge_versions_cold`) are loaded into memory in full before being serialised
into the artifact. For databases with millions of cold-tier versions, peak backup
memory equals the total in-memory size of those version objects. A streaming cold
scan API that avoids this peak is planned as follow-up work.

### No size limit

Restore has no limit on the size of a backup (ADR-0085). A crafted artifact can
make it use a lot of memory, so restore only backups that you trust.

### Point-in-time restore (v1)

- **WAL archive must be supplied.** PITR reaches only as far as the base backup + archived WAL
  chain allow; there is no PITR from a `.albk` alone.
- **Retention is operator-managed.** v1 has no built-in WAL retention/rotation policy — you must
  archive segments yourself (see the retention runbook above). An integrated policy is a
  follow-up.
- **Band-granularity stop.** The stop coordinate resolves to a whole transaction boundary
  (inclusive at-or-before); PITR never splits a transaction.
- **Interner vocabulary (guarded).** The WAL stores node/edge labels and property keys as interner
  ids (property *values* are self-contained). The base backup carries the interner as of
  `source_lsn`, so a post-backup transaction that introduces a **brand-new label or property key**
  cannot be resolved after replay — and replaying it verbatim would *silently mislabel or drop
  data*. PITR guards against this: it scans the window before materializing and fails cleanly with
  `WindowCrossesVocabularyChange` rather than corrupting. Keep the label/key vocabulary stable
  across the window (or take a fresh base backup); a durable interner archive is a follow-up.
- **Encrypted WAL archives** are not yet supported by the PITR reader (plaintext segments only).
