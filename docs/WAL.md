# Write-Ahead Log (WAL) Format

This document describes the WAL format and architecture for AletheiaDB.

## Architecture Overview

AletheiaDB uses a **Concurrent WAL with Striped Lock-Free Ring Buffers** for high-throughput write operations while maintaining ACID compliance.

### Concurrent WAL Architecture

```
                    ┌─────────────────────┐
                    │    LSN Allocator    │
                    │  AtomicU64::fetch_add
                    └──────────┬──────────┘
                               │
       ┌───────────────────────┼───────────────────────┐
       ▼                       ▼                       ▼
┌─────────────┐         ┌─────────────┐         ┌─────────────┐
│   Stripe 0  │         │   Stripe 1  │         │  Stripe N   │
│ Ring Buffer │         │ Ring Buffer │         │ Ring Buffer │
│ (Lock-free) │         │ (Lock-free) │         │ (Lock-free) │
└──────┬──────┘         └──────┬──────┘         └──────┬──────┘
       └───────────────────────┼───────────────────────┘
                               ▼
                    ┌─────────────────────┐
                    │  Flush Coordinator  │
                    │ - Drains all stripes│
                    │ - Sorts by LSN      │
                    │ - Writes to segment │
                    │ - fsync per mode    │
                    └─────────────────────┘
```

**Key Design Principles:**
1. **Lock-free append path**: Multiple threads can append concurrently without mutex contention
2. **Global LSN ordering**: Single atomic counter ensures total ordering of all operations
3. **Sorted flush**: Entries are sorted by LSN before writing to disk
4. **Same segment format**: On-disk format is identical to sequential WAL

### Performance Characteristics

| Metric | Value | Notes |
|--------|-------|-------|
| Append latency (async) | <100ns | Lock-free path |
| Throughput (GroupCommit) | up to ~40K/sec | ACID-compliant; 64 writers, 4 vCPUs |
| Throughput (Async) | 500K+/sec | Eventual consistency |
| Concurrent writers | 64 | Linear scaling |

## ACID Compliance

The concurrent WAL maintains full ACID compliance for Synchronous and GroupCommit durability modes:

### Atomicity ✅
- All operations within a transaction are either fully persisted or not at all
- Flush coordinator writes entries atomically to segment files
- Recovery only replays complete transactions

### Consistency ✅
- LSN ordering ensures operations are applied in correct order
- Checksum verification detects any corruption
- Database invariants are preserved across crashes

### Isolation ✅
- Isolation handled by MVCC layer (not WAL)
- WAL only logs committed operations
- Snapshot isolation semantics unchanged

### Durability ✅ (Mode-Dependent)

| Mode | Durability | ACID Compliant |
|------|------------|----------------|
| **Synchronous** | Immediate (fsync on every commit) | ✅ Yes |
| **GroupCommit** | Epoch-based (transactions wait for flush) | ✅ Yes |
| **Async** | Eventual (background flush) | ❌ No |

**Why GroupCommit is ACID-Compliant:**
```
Transaction Flow (GroupCommit):
1. Append operation to stripe buffer (fast, lock-free)
2. Register with epoch N
3. WAIT for epoch N to be flushed ← Blocks here
4. Background thread: drain stripes → sort by LSN → write → fsync
5. Background thread: mark_flushed(epoch N) → wake all waiters
6. Return to caller (data is now durable)
```

The transaction does not return success until the fsync completes, guaranteeing durability.

## WAL Versioning

The WAL uses a versioned binary format to enable future evolution.

### Binary Format

**Segment Header (5 bytes):**
```
[magic: 4 bytes "GWAL"][version: 1 byte]
```

**Entry Format:**
```
[LSN: 8 bytes][timestamp: 8 bytes][checksum: 4 bytes][op_type: 1 byte][operation data...]
```

### Format (Version 1)

- Full serialization of properties (PropertyMap)
- Full serialization of bi-temporal intervals (32 bytes each)
- Labels serialized for all operation types
- CRC32 checksum verification

## WAL Recovery

This section describes the comprehensive recovery process for AletheiaDB, including checkpoint-based recovery, WAL replay, crash scenarios, and performance characteristics.

### Current Recovery Path (Important)

- Recovery is implemented in `src/storage/checkpoint.rs` via `CheckpointManager`.
- `StringInterner` is loaded from persisted indexes (`strings/interner.idx`) before WAL replay.
- WAL replay begins at `manifest.lsn + 1` when persisted state exists.
- Legacy mentions of `storage::persistence` / `PersistenceManager` are obsolete.

### Recovery Algorithm

The recovery process follows a **checkpoint-then-replay** strategy to minimize recovery time:

```
┌─────────────────────────────────────────────────────────────────┐
│                     Database Startup Flow                        │
└─────────────────────────────────────────────────────────────────┘
                              │
                              ▼
                   ┌──────────────────────┐
                   │ Find Latest          │
                   │ Checkpoint           │
                   └──────────┬───────────┘
                              │
                   ┌──────────▼───────────┐
                   │ Checkpoint Exists?   │
                   └──────────┬───────────┘
                              │
                ┌─────────────┼─────────────┐
                │ Yes                   No  │
                ▼                           ▼
    ┌─────────────────────┐     ┌──────────────────────┐
    │ Load Checkpoint     │     │ Start with           │
    │ Metadata            │     │ Empty Storage        │
    │ - LSN               │     │ - LSN = 1            │
    │ - Node/Edge counts  │     └──────────┬───────────┘
    │ - Vector config     │                │
    └─────────┬───────────┘                │
              │                            │
              └────────────┬───────────────┘
                           ▼
              ┌────────────────────────┐
              │ Restore Vector Index   │
              │ Configuration          │
              │ (if enabled)           │
              └────────────┬───────────┘
                           ▼
              ┌────────────────────────┐
              │ Read WAL Entries       │
              │ from (checkpoint LSN+1)│
              └────────────┬───────────┘
                           ▼
              ┌────────────────────────┐
              │ For each WAL entry:    │
              │ ─────────────────────  │
              │ 1. Verify checksum     │
              │ 2. Replay operation    │
              │ 3. Track max IDs       │
              │ 4. Update storage      │
              └────────────┬───────────┘
                           ▼
              ┌────────────────────────┐
              │ Initialize ID          │
              │ Generators             │
              │ - NodeId: max_id + 1   │
              │ - EdgeId: max_id + 1   │
              │ - VersionId: max_id+1  │
              └────────────┬───────────┘
                           ▼
              ┌────────────────────────┐
              │ Database Ready         │
              └────────────────────────┘
```

#### Phase 1: Checkpoint Loading

**File Location:** `src/storage/checkpoint.rs` (`recover`)

Recovery loads the persisted index manifest when available and uses its LSN
as the WAL replay starting point.

**Checkpoint Files (Current):**
```
indexes/
├── manifest.idx          # LSN and index registry
├── strings/interner.idx  # Interned string table
├── graph/adjacency.idx   # Current graph state
├── temporal/versions.idx # Historical versions
└── vector/*              # Vector index files
```

**Recovery Point:**
- `CheckpointManager::recover()` loads persisted indexes
- WAL replay starts at `manifest.lsn + 1`

#### Phase 2: Vector Index Restoration

**File Location:** `src/storage/checkpoint.rs`

**CRITICAL:** Vector index configuration MUST be restored BEFORE WAL replay. This ensures that vectors are automatically indexed during node creation, maintaining index consistency.

```rust
// Recovery loads indexes first, then replays WAL from manifest LSN + 1.
let (current, historical, lsn) = manager.recover(&wal)?;
```

**Why This Matters:**
- If vector index is enabled during recovery, all replayed `CreateNode` operations automatically add vectors to the HNSW index
- Without this, vectors would be stored but not indexed, breaking similarity queries
- Recovery fails if vector index restoration fails (maintains data integrity)

#### Phase 3: WAL Replay

**File Location:** `src/storage/checkpoint.rs` (`replay_wal`)

The recovery process replays all WAL entries since the checkpoint LSN:

```rust
let start_lsn = persisted_lsn.map_or(LSN::initial(), |lsn| lsn.next());

// Track max IDs seen in replayed WAL entries
let mut max_node_id: Option<u64> = None;
let mut max_edge_id: Option<u64> = None;
let mut next_version_id: u64 = 1;

// Replay WAL entries
let wal_entries = wal.read_from(start_lsn)?;
for entry in wal_entries {
    match entry.operation {
        WalOperation::CreateNode { node_id, .. } => {
            max_node_id = Some(max_node_id.map_or(node_id.as_u64(), |m| m.max(node_id.as_u64())));
            // ... apply operation to current + historical ...
        }
        // Similar handling for update/delete and edge operations...
    }
}
```

**Replay Semantics:**

1. **CreateNode/CreateEdge:**
   - Use the version ID that the entry logs (Issue #4143,
     [ADR-0078](adr/0078-log-the-version-id-of-a-create.md)). A segment before v17 logs none:
     replay then makes an ID that no other entry logs
   - Intern label strings into global interner
   - Insert into current storage (triggers vector indexing if enabled)
   - Add version to historical storage with bi-temporal interval
   - All operations use `TxId(0)` (recovery transaction ID)

2. **UpdateNode/UpdateEdge:**
   - Close previous version's transaction_time in historical storage
   - Create new version with update's version_id
   - Update current storage (triggers vector re-indexing if embedding changed)
   - Track version_id to ensure next operations don't conflict

3. **DeleteNode/DeleteEdge:**
   - Close current version's transaction_time
   - Create tombstone version with closed valid_time
   - Remove from current storage (triggers vector index removal)
   - Preserve label and properties in tombstone for historical queries

**Important:** Entries are already in LSN order on disk (sorted during flush), so replay happens in correct temporal order.

#### Phase 4: ID Generator Initialization

**File Location:** `src/storage/checkpoint.rs` (`replay_wal`)

After WAL replay completes, ID generators are initialized to prevent ID conflicts:

```rust
// Initialize ID generators with max_id + 1 (Issue #291)
// If no IDs were replayed for a type, keep existing generator state.
if let Some(max_node_id) = max_node_id {
    current.init_node_id_generator(max_node_id + 1);
}
if let Some(max_edge_id) = max_edge_id {
    current.init_edge_id_generator(max_edge_id + 1);
}
// `bump_next_version_id` strips the structural tag from each id first.
current.ensure_version_id_generator_at_least(next_version_id);
```

**Why This Matters:**
- Prevents new operations from generating IDs that conflict with recovered entities
- Example: If recovery replays NodeId(100), next new node will be NodeId(101)
- Without this, new nodes could overwrite recovered data

### Recovery Correctness with Concurrent WAL

The concurrent WAL writes entries to disk **sorted by LSN**, which is identical to the sequential WAL behavior:

```
Concurrent writes:         On-disk (after flush):
Thread 1: LSN 3           Entry 1: LSN 1
Thread 2: LSN 1           Entry 2: LSN 2  ← Sorted!
Thread 3: LSN 2           Entry 3: LSN 3
```

**Key Invariant:** Entries are always written to disk in LSN order, regardless of which stripe they originated from. This guarantees deterministic replay.

### Crash Scenarios and Recovery Behavior

The following table describes recovery behavior for different crash scenarios:

| Crash Scenario | Durability Mode | Recovery Behavior | Data Loss |
|----------------|-----------------|-------------------|-----------|
| **Crash during write** | Synchronous | Recover to last committed transaction | None - fsync completed |
| | GroupCommit | Recover to last flushed epoch | None - epoch fsync completed |
| | Async | Recover to last background flush | **Possible** - unflushed commits lost |
| **Crash during checkpoint** | Any | Load previous checkpoint + replay WAL | None - checkpoints are atomic |
| **WAL segment corruption** | Any | Partial recovery to last good entry | **All entries after corruption** |
| **Missing checkpoint file** | Any | Replay entire WAL from beginning | None (slower recovery) |
| **Checkpoint + WAL corruption** | Any | Recovery fails, manual intervention needed | **Depends on extent of corruption** |
| **Power failure mid-fsync** | Synchronous/GroupCommit | OS guarantees atomicity, last entry may be incomplete | None or last transaction only |
| **Disk full during WAL write** | Any | Recovery stops at last complete entry | Recent uncommitted writes |
| **Vector index config invalid** | Any | **Recovery fails** to maintain integrity | None - prevents inconsistent state |
| **Commit failed after the WAL append** | Any | Band dropped if its `AbortTx` record is durable (Issue #3799) | None: the caller got an error |

#### Durability Guarantees by Mode

**Synchronous Mode:**
- **Guarantee:** Every committed transaction is durable (survives any crash)
- **Mechanism:** `fsync()` completes before returning to caller
- **Trade-off:** ~1.5ms latency per commit

**GroupCommit Mode:**
- **Guarantee:** Committed transactions are durable (ACID-compliant)
- **Mechanism:** Caller blocks until epoch is flushed and fsynced
- **Trade-off:** latency of up to `max_delay_ms` (default 1 ms) plus the fsync. See [Choosing `max_delay_ms`](#choosing-max_delay_ms).

**Async Mode:**
- **Guarantee:** **NO durability guarantee** until background flush completes
- **Mechanism:** Background thread flushes every `flush_interval_ms`
- **Risk:** Crash before flush = **data loss** of unflushed commits
- **Trade-off:** <100ns latency, 500K+/sec throughput

**AsyncBatched Mode:**
- **Guarantee:** Same as Async (no durability until flush)
- **Mechanism:** Background batching + epoch tracking for metrics
- **Use Case:** High-throughput scenarios where some data loss is acceptable

#### Example: GroupCommit Recovery Guarantee

```rust
// Transaction timeline with GroupCommit:
1. tx1.commit() - appends to stripe, registers with epoch 5
2. tx2.commit() - appends to stripe, registers with epoch 5
3. Background thread: drains stripes, sorts by LSN, writes, fsync()
4. Background thread: mark_flushed(epoch 5)
5. tx1.commit() returns success ← Data is durable NOW
6. tx2.commit() returns success ← Data is durable NOW

// If crash happens:
- Before step 3: tx1 and tx2 NOT recovered (never fsynced)
- After step 3 but before step 4: tx1 and tx2 RECOVERED (fsync completed)
- After step 5: tx1 and tx2 RECOVERED (committed)
```

**Key Point:** GroupCommit blocks the caller until fsync completes, guaranteeing durability. This is why it's ACID-compliant despite batching.

### Commit-path abort record (Issue #3799)

A commit appends its frame `[BeginTx, ..ops.., CommitTx]` before it waits for
durability. If a later step fails, the frame can still reach disk. For two of
the three failure sites, the commit path then writes an
`AbortTx { tx_id, begin_lsn }` record. Recovery, PITR, and the replica
applier drop the band that the record names. See
[ADR-0062](adr/0062-commit-path-abort-record.md).

| Failed step | Live state | Abort record | Fence |
|-------------|------------|--------------|-------|
| Commit step in the append (register timeout, sync flush error) | Not applied | Yes | No |
| `apply_changes` | Partly applied | Yes | Yes |
| `wait_for_flush` | Applied and visible | No | No |

After a failed `wait_for_flush`, other transactions can already depend on the
writes. Thus the commit path does not abort them, and the outcome stays
UNKNOWN.

The commit path releases the commit clock, then writes the record and waits
for it with the mode rules. A `StorageError::WalError` then says one of these:

- **"Transaction aborted: the abort record is durable"**: recovery does not
  replay the transaction.
- **"The abort record is not confirmed durable ... The durability status is
  UNKNOWN"**: the write or the wait failed, or the mode (`Async`,
  `AsyncBatched`) does not wait for fsync. The transaction can still replay.

Other error types keep their type. Their outcome goes to the WAL diagnostic
log.

**Fence.** After a failed `apply_changes`, the live state holds part of the
frame. Commits, `persist_indexes`, `backup`, and encryption enable/disable then
refuse with `FailedPrecondition`. The background persistence worker skips its
cycles and the shutdown persist. Reopen the database to clear the fence.

A caller-made vector error (wrong dimension, NaN, infinity) does not reach
`apply_changes`. The commit path rejects it before the WAL append, so it
writes no frame and sets no fence.

**Windows that stay unknown:**

- A crash after the frame is durable and before the abort record is durable.
- A failed `wait_for_flush` (see above).
- A failed apply that occurs while an index file is written from live state
  (background worker cycles; the vector and temporal-adjacency files of
  `persist_indexes`). Both re-check the fence before each write and before the
  manifest.
- A replica that applied the band in an earlier batch than the abort record.
  The replica logs this but does not refuse promotion. Re-bootstrap it.

**Compatibility.** The record uses op tag 14 and needs no WAL version bump: a
healthy WAL never holds it. **Do not downgrade** after a WAL holds the record.
An older binary reads a final abort record as a torn tail, replays the aborted
band, and can allocate the record's LSN again.

### Handling Corrupted Segments

If a segment fails checksum verification during recovery:

```rust
match read_segment(path) {
    Ok(entries) => replay_entries(entries),
    Err(Error::ChecksumMismatch { lsn, expected, actual }) => {
        // Log corruption details
        eprintln!("Segment corrupted at LSN {}", lsn);
        eprintln!("Expected checksum: {}, Actual: {}", expected, actual);

        // Attempt partial recovery
        let recovered = recover_until_corruption(path, lsn)?;
        replay_entries(recovered);

        // Mark segment as corrupted for manual inspection
        mark_corrupted(path)?;

        // Recovery succeeds with partial data
        eprintln!("Recovered {} entries before corruption", recovered.len());
    }
    Err(e) => return Err(e),
}
```

**Partial Recovery Behavior:**
- Entries before corruption are replayed normally
- Corrupted entry and all following entries in segment are discarded
- Database state is consistent up to last good entry
- Application must re-apply lost transactions from other sources (if available)
- Subsequent segments (if any) are NOT processed to avoid inconsistent state

**Best Practice:** Enable GroupCommit or Synchronous mode for production to minimize corruption risk.

### API Reference

#### CheckpointManager::recover()

**File Location:** `src/storage/checkpoint.rs`

Recovers database state from persisted indexes plus WAL replay.

```rust
pub fn recover(
    &mut self,
    wal: &ConcurrentWalSystem,
) -> Result<(CurrentStorage, HistoricalStorage, LSN)>
```

**Example:**

```rust
use aletheiadb::storage::checkpoint::{CheckpointConfig, CheckpointManager};
use aletheiadb::storage::wal::concurrent_system::ConcurrentWalSystem;

let wal = ConcurrentWalSystem::new(wal_config)?;
let mut manager = CheckpointManager::new(CheckpointConfig::with_data_dir("data/mydb"))?;
let (current, historical, recovered_lsn) = manager.recover(&wal)?;
```

**Internal Behavior:**

1. Loads persisted string/graph/temporal/vector indexes (if present)
2. Reads checkpoint/manifest LSN
3. Replays WAL entries starting from `lsn + 1`
4. Returns recovered state and final LSN

### Performance Characteristics

Recovery performance depends on checkpoint frequency and WAL size:

```
Recovery Time = Checkpoint Load Time + WAL Replay Time
```

#### Recovery Time vs. Dataset Size

The following table shows typical recovery times for different dataset sizes with default checkpoint settings (checkpoint every 5 minutes or 1000 entries):

| Dataset Size | Checkpoint Load | WAL Replay (1K entries) | WAL Replay (10K entries) | WAL Replay (100K entries) | Total (worst case) |
|--------------|----------------|------------------------|-------------------------|--------------------------|-------------------|
| 1K nodes | ~1ms | ~5ms | ~50ms | ~500ms | ~500ms |
| 10K nodes | ~10ms | ~5ms | ~50ms | ~500ms | ~510ms |
| 100K nodes | ~100ms | ~5ms | ~50ms | ~500ms | ~600ms |
| 1M nodes | ~1s | ~5ms | ~50ms | ~500ms | ~1.5s |
| 10M nodes | ~10s | ~5ms | ~50ms | ~500ms | ~10.5s |

**Key Insights:**

1. **Checkpoint/index load** is typically much smaller than replay cost
2. **WAL replay time** scales with number of entries since last checkpoint (not total DB size)
3. **Worst case:** Crash immediately before checkpoint creation (max WAL replay)
4. **Best case:** Crash immediately after checkpoint (minimal WAL replay)

**Modern Full-State Path:**

For full-state persistence, prefer index-persistence checkpointing (`storage::checkpoint` +
`storage::index_persistence`) which persists string/graph/temporal/vector state to disk and
replays WAL from manifest LSN + 1.

#### Recovery Time Estimation

```rust
// Estimate recovery time for your workload:
fn estimate_recovery_time(
    node_count: usize,
    edge_count: usize,
    wal_entries_since_checkpoint: usize,
) -> Duration {
    // Checkpoint/index load (small, near-constant)
    let checkpoint_load_ms = (node_count + edge_count) as f64 * 0.00001;

    // WAL replay (~5µs per entry average)
    let wal_replay_ms = wal_entries_since_checkpoint as f64 * 0.005;

    Duration::from_millis((checkpoint_load_ms + wal_replay_ms) as u64)
}

// Example: 1M nodes, 100K WAL entries
let recovery_time = estimate_recovery_time(1_000_000, 2_000_000, 100_000);
println!("Estimated recovery time: {:?}", recovery_time); // ~1.5s
```

#### Memory Usage During Recovery

Recovery memory usage is bounded by:

```
Memory = Current Storage + Historical Storage + WAL Replay Buffer
```

**Component Breakdown:**

| Component | Memory Usage | Notes |
|-----------|-------------|-------|
| **Current Storage** | ~200 bytes/node, ~150 bytes/edge | Grows linearly during replay |
| **Historical Storage** | ~80 bytes/version | One version per create/update/delete |
| **WAL Replay Buffer** | ~1KB per entry | Temporary, released after replay |
| **Vector Index (if enabled)** | ~(4 * dimensions + 64) bytes/node | HNSW index overhead |
| **String Interner** | ~20 bytes/unique string | Shared across all entities |

**Example Memory Calculations:**

```rust
// Dataset: 1M nodes, 2M edges, 500K historical versions
// Vector index: 384 dimensions, enabled on 500K nodes

let node_memory = 1_000_000 * 200;                    // 200 MB
let edge_memory = 2_000_000 * 150;                    // 300 MB
let historical_memory = 500_000 * 80;                 // 40 MB
let vector_memory = 500_000 * (4 * 384 + 64);         // 775 MB
let total_memory_mb = (node_memory + edge_memory + historical_memory + vector_memory) / 1_000_000;

println!("Total recovery memory: {} MB", total_memory_mb); // ~1315 MB
```

**Memory Optimization Tips:**

1. **Frequent checkpoints** reduce WAL replay memory (fewer entries buffered)
2. **Disable vector indexing** during recovery if not immediately needed (can rebuild later)
3. **Streaming replay** (future enhancement) will reduce replay buffer memory
4. **Tiered storage** (Issue #XYZ) moves cold historical data to disk, reducing RAM usage

#### Benchmark Results

The following benchmarks were measured on a standard development machine (16-core CPU, NVMe SSD):

**Recovery Throughput:**

| Operation | Throughput | Notes |
|-----------|-----------|-------|
| Checkpoint load (metadata) | ~100K nodes/sec | Sequential read |
| WAL replay (nodes) | ~200K nodes/sec | CreateNode operations |
| WAL replay (edges) | ~300K edges/sec | CreateEdge operations |
| WAL replay (updates) | ~150K updates/sec | UpdateNode operations |
| Vector indexing during replay | ~50K vectors/sec | 384-dim HNSW insertion |

**Real-World Recovery Examples:**

```
Scenario 1: Small database, frequent checkpoints
- 10K nodes, 20K edges
- Checkpoint: 5 minutes old (200 WAL entries)
- Recovery time: ~15ms
- Memory usage: ~3 MB

Scenario 2: Medium database, standard checkpoints
- 100K nodes, 300K edges, vector index enabled
- Checkpoint: 5 minutes old (5K WAL entries)
- Recovery time: ~150ms
- Memory usage: ~85 MB

Scenario 3: Large database, worst-case scenario
- 1M nodes, 3M edges, vector index enabled
- No checkpoint (replay entire WAL: 1M entries)
- Recovery time: ~8 seconds
- Memory usage: ~1.5 GB

Scenario 4: Production database with optimal settings
- 5M nodes, 15M edges, vector index on 2M nodes
- Checkpoint: 2 minutes old (50K WAL entries)
- Recovery time: ~2.5 seconds
- Memory usage: ~4 GB
```

### Performance Tuning Recommendations

To optimize recovery performance:

1. **Checkpoint Frequency:**
   ```rust
   // More frequent checkpoints = faster recovery (but more I/O overhead)
   CheckpointConfig {
       checkpoint_interval: Duration::from_secs(120), // 2 minutes (vs default 5)
       min_wal_entries: 500, // Lower threshold (vs default 1000)
       ..Default::default()
   }
   ```

2. **Durability Mode:**
   ```rust
   // Use GroupCommit for production (balance of durability + throughput)
   DurabilityMode::GroupCommit {
       max_delay_ms: 1,
       max_batch_size: 200,
   }
   ```

3. **WAL Segment Size:**
   ```rust
   // Smaller segments = better parallelism during recovery (future enhancement)
   ConcurrentWalSystemConfig {
       segment_size: 32 * 1024 * 1024, // 32MB (vs default 64MB)
       ..Default::default()
   }
   ```

4. **Vector Index Configuration:**
   ```rust
   // Lower ef_construction during recovery for faster indexing
   // Rebuild with higher quality later if needed
   HnswConfig::new(384, DistanceMetric::Cosine)
       .with_ef_construction(100) // Lower quality, faster (vs default 200)
       .with_capacity(expected_node_count) // Pre-allocate to avoid resizing
   ```

### Known Limitations

1. **Transaction ID Loss:** Original transaction IDs are not preserved during recovery. All replayed operations use `TxId(0)`. This means temporal queries cannot distinguish which operations were part of the same transaction after a crash/restart. (Issue #86 tracks WAL format extension to preserve transaction IDs)

2. **No Incremental Checkpoints Yet:** The current checkpoint system persists full index snapshots rather than incremental diffs. For very large datasets, snapshot writes can take noticeable time.

3. **Single-Threaded Replay:** WAL replay is currently single-threaded. For databases with >100K WAL entries since checkpoint, this can be a bottleneck. Parallel replay (by partitioning entries) is planned for Phase 3.

4. **No Streaming Replay:** All WAL entries since checkpoint are loaded into memory before replay begins. For extremely large WAL files (>1M entries), this can consume significant memory. Streaming replay is planned for future enhancement.

See [docs/ARCHITECTURE.md](ARCHITECTURE.md) for long-term recovery optimization plans.

## Configuration

### ConcurrentWalSystem Configuration

```rust
use aletheiadb::storage::wal::concurrent_system::ConcurrentWalSystemConfig;
use aletheiadb::storage::wal::DurabilityMode;

let config = ConcurrentWalSystemConfig {
    /// Directory for WAL segments
    wal_dir: PathBuf::from("data/wal"),

    /// Number of stripes (should be power of 2, default: 16)
    num_stripes: 16,

    /// Ring buffer capacity per stripe (default: 1024)
    stripe_capacity: 1024,

    /// Maximum segment size before rotation (default: 64MB)
    segment_size: 64 * 1024 * 1024,

    /// The fewest sealed segments to keep (default: 2)
    segments_to_retain: 2,

    /// Background flush interval in ms (default: 10)
    flush_interval_ms: 10,

    /// Bound on how long a writer blocks on a full ring buffer, in ms
    /// (default: 30_000; `0` = unbounded/legacy). See "Stall Diagnosability".
    max_append_block_ms: 30_000,

    /// Bound on acquiring the group-commit coordinator's state mutex, in ms
    /// (default: 120_000; `0` = unbounded/legacy). See "Stall Diagnosability".
    acquire_timeout_ms: 120_000,

    /// Durability mode
    durability_mode: DurabilityMode::GroupCommit {
        max_batch_size: 200,
        max_delay_ms: 1,
    },

    /// Write buffer size for segment files (default: 64KB)
    write_buffer_size: 64 * 1024,
};

let wal = ConcurrentWalSystem::new(config)?;
```

### Durability Modes

```rust
pub enum DurabilityMode {
    /// fsync on every commit - maximum durability
    /// Latency: ~1.5ms, Throughput: ~600/sec
    Synchronous,

    /// Batched fsync with epoch-based waiting - ACID compliant
    /// Latency: up to max_delay_ms + fsync, Throughput: up to ~40K/sec
    GroupCommit {
        max_delay_ms: u64,      // default: 1
        max_batch_size: usize,  // default: 200
    },

    /// Background fsync, commits return immediately - NOT ACID
    /// Latency: <100ns, Throughput: ~500K/sec
    Async {
        flush_interval_ms: u64, // default: 10
    },

    /// Like Async but with epoch tracking (for metrics)
    AsyncBatched {
        max_delay_ms: u64,
        max_batch_size: usize,
    },
}
```

### Choosing `max_delay_ms`

A `GroupCommit` commit waits until the flusher wakes, every `max_delay_ms`, or
until `max_batch_size` commits wait. Every database that sets no durability mode
uses `DurabilityMode::group_commit_default()`: 1 ms and 200 commits. Up to
0.6.0, a database opened by path waited 10 ms.

Measured on 4 vCPUs, one small node per commit (Issue #4267):

| Writers | Disk | Commits/sec, 10 ms → 1 ms | Median latency | p99 latency |
|---|---|---|---|---|
| 1 | fast | 97 → 823 | 10.3 → 1.2 ms | 10.5 → 1.4 ms |
| 64 | fast | 6,107 → 40,309 | 10.4 → 1.5 ms | 11.8 → 3.6 ms |
| 256 | fast | 19,307 → 19,194 | 11.5 → 8.7 ms | 33.4 → 46.6 ms |
| 1 | +2 ms per fsync | 81 → 303 | 12.3 → 3.3 ms | 12.6 → 3.5 ms |
| 64 | +2 ms per fsync | 5,098 → 16,334 | 12.5 → 3.6 ms | 13.9 → 7.5 ms |

Windows was not measured. Its default timer can be coarser than 1 ms.

Set a longer wait when one of these matters more than latency:

- **Disk operations.** At 1 ms, a busy database does up to 8.5 times as many
  fsyncs per second. That counts on a disk with a low operations quota, or for
  flash wear.
- **Many idle databases in one process.** The flusher wakes every
  `max_delay_ms`, also with no work. 50 idle databases used 12.6% of a core at
  1 ms, and 4.1% at 10 ms.
- **p99 latency at about 256 writers or more**, which was up to 1.4 times higher
  at 1 ms on disks with a short fsync.

```toml
[wal.durability_mode.GroupCommit]
max_delay_ms = 10
max_batch_size = 200
```

### Production Recommendations

| Parameter | Recommendation | Rationale |
|-----------|---------------|-----------|
| `num_stripes` | 16-32 | Match expected concurrent writers |
| `stripe_capacity` | 1024 | Balance memory vs backpressure |
| `segment_size` | 64-128 MB | Balance rotation overhead vs recovery time |
| `segments_to_retain` | 2, or more with replicas or a log archive | The fewest sealed segments to keep. The log keeps more until an index save holds their data (see below) |
| `durability_mode` | `GroupCommit` | Best balance of ACID + performance |
| `max_append_block_ms` | 30_000 | Long enough that healthy backpressure never trips it |
| `acquire_timeout_ms` | 120_000 | Strictly above the flush-wait timeout, so a stuck flusher is reported first. Also bounds the foreground wait for the segment writer lock (Issue #3804) |

## Which Segments Are Deleted

The log deletes segments after each index save, and when it starts a new segment.
It deletes a segment only when all of these are true
([ADR-0090](adr/0090-the-log-keeps-what-no-snapshot-holds.md),
[ADR-0093](adr/0093-the-log-shrinks-after-each-save.md)):

- It is older than the last `segments_to_retain` segments.
- All of its entries are below the LSN of the saved index manifest.
- It does not hold the last record of a unique constraint. Index files do not
  hold the constraints.

With the defaults, about 190 MB of log or less is left after a save: two sealed
segments and the active one. Each segment with the last record of a constraint
comes on top of that.

**Keep more on a primary with replicas, or when a job archives the log.** A
replica that was disconnected continues only while the primary still has the
segments that it lacks. After that it needs a new bootstrap. A job that copies the
segments for point-in-time restore must run before they are deleted. Set
`segments_to_retain` to the number of segments that the longest outage, or the
time between two runs of the job, can fill.

So the log grows between two index saves. If saves fail, it grows until they work
again. **A database without index persistence** (`with_wal_config`, or
`persistence.enabled = false`) **keeps its whole log**, because the log is the
only copy.

## Stall Diagnosability (Issue #3798)

A WAL stall must be *diagnosable*, never a silent hang. Two failure modes used
to present as an indefinite, zero-CPU park with nothing to alarm on: a writer
blocking forever on a full ring buffer, and a background flush thread that died
without anything noticing. Both are now bounded and observable.

Everything in this section is **additive**. No public signature changed, the
defaults preserve existing behavior for a healthy system, and lock poisoning
still maps to `StorageError::LockPoisoned` exactly as before.

### Configuring the two bounds

Both bounds are reachable end-to-end from the user-facing configuration —
`WalConfig` fields, `WalConfigBuilder` setters, and TOML — not only from the
internal `ConcurrentWalSystemConfig` / `GroupCommitConfig`:

```rust
use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};

let config = AletheiaDBConfig::builder()
    .wal(
        WalConfigBuilder::new()
            .max_append_block_ms(30_000)  // 0 = unbounded (legacy)
            .acquire_timeout_ms(120_000)  // 0 = unbounded (legacy)
            .build(),
    )
    .build();
```

```toml
[wal]
max_append_block_ms = 30000
acquire_timeout_ms = 120000
```

Both TOML keys are `#[serde(default)]`, so omitting them keeps the defaults and
existing config files load unchanged. `acquire_timeout_ms` reaches the
coordinator through `GroupCommitCoordinator::with_config`, so it applies to the
`GroupCommit` and `AsyncBatched` modes — the ones that actually run a
coordinator. It also bounds the foreground wait for the segment writer lock
in every mode (see [Bounded segment writer lock](#bounded-segment-writer-lock-issue-3804)).

### A full stripe wakes the Async flusher

In `DurabilityMode::Async` only the background flusher drains the stripe ring
buffers, once per `flush_interval_ms`. A write transaction appends its frame
while it holds the `current_timestamp` commit lock. An append that finds its
stripe full calls the drain waker (`FlushNotifier::notify`) before each nap,
so the flusher drains now instead of at its next timer tick. Before this, the
writer slept until the tick with the commit lock held, and one writer thread
committed at most one stripe (`stripe_capacity` entries) per flush interval.

The waker takes only the notifier's own mutex, which the flusher never holds
while it drains, so it adds no lock-order edge. `ConcurrentWalSystem::
backpressure_naps()` counts the naps. The group-commit modes (`GroupCommit`,
`AsyncBatched`) already wake the flusher before a commit frame when the ring
has no room (Issue #3898). `tests/havoc_loom_wal_async_wake.rs` models the
wake-up with no flusher timer. Measurements:
[`docs/performance/ledger/async-wal-backpressure.md`](performance/ledger/async-wal-backpressure.md).

### Bounded blocking append

`ConcurrentWalSystemConfig::max_append_block_ms` (plumbed through to
`ConcurrentWalConfig::max_append_block_ms`; default 30_000) caps how long a
writer waits for space in a full stripe ring buffer. On expiry the append fails
instead of parking:

```rust
let config = ConcurrentWalSystemConfig::new(wal_dir)
    .with_max_append_block_ms(30_000); // 0 = unbounded (legacy behavior)
```

#### Per-call bound semantics: a stall detector, not a throughput SLA

The bound measures **time without progress**, not total call time. One
`AppendDeadline` is created per top-level append call and threaded through
every entry of a batch, so consecutive blocked entries with no room appearing
between them are **one** stall window rather than one each; each entry that is
actually placed **restarts** the window. The clock is only read if an entry has
to wait at all.

Two consequences worth stating plainly:

- A batch append that keeps getting room **completes**, however long it takes.
  A large bulk import against a healthy-but-slow flusher is not a stall, and
  there is deliberately **no cap on total batch time** — capping it failed such
  a batch mid-flight and blamed a flusher that was draining the whole time,
  which is both a false alarm and a regression against the legacy unbounded
  backpressure that completed.
- A single entry's semantics are unchanged: it can only ever arm one window.

##### The cost of that choice, stated plainly

Because the bound is never charged against the call as a whole, a
**degraded-but-alive** drainer — one freeing a slot just inside every window —
keeps an N-entry batch running for up to N times the bound. The commit clock is
held for that entire call, so every other writer serializes behind it, and
`is_healthy()` answers `true` throughout, because the flush thread genuinely is
alive. The bound will not fail such a batch, and that is the intended
behavior — but it is no longer silent: `append_batch` emits one
`log_wal_diagnostic` line each time the call's cumulative elapsed time crosses
another multiple of the stall bound, naming entries placed so far, total
entries, elapsed, the bound, and where to look next:

```text
WAL append_batch is progressing but slow: 84/200 entries placed after 3011ms,
which is past 2 stall window(s) of 1500ms. The drainer is alive (each window
saw progress, so the batch is NOT being failed), but it is freeing slots barely
fast enough, and this call holds the commit path for its whole duration.
Consider is_healthy(), the flush thread's stats, and disk throughput.
```

There is no new configuration: the reporting interval **is** the stall bound.
Entries that never had to wait read no clock, so the healthy path is unchanged.
The diagnostic is deliberately not wired into the handle-returning batch append,
whose only drainer is the calling thread — "alive but slow" is not a state that
path can be in.

The systemic cure is to stop holding the commit clock across a blocking append
at all, which is a write-path scope change rather than a WAL one. It is an
open follow-up with no issue yet (see also the commit-clock amplifier note in
the `api::transaction::write` module header). Issue #3804 is a different fix:
it bounds the segment writer lock.

The failure mode is a `StorageError::WalBackpressureTimeout` (Issue #3800). Its
text names what filled up, how long the writer waited *in that stall*, which
stripe, how much of the call was placed, and where to look next:

```text
WAL append gave up after waiting 30000 ms: stripe 7 ring buffer full and nothing
drained it within the 30000 ms bound (0/1 entries placed); the background
flusher may be dead or wedged: ConcurrentWalSystem::is_healthy is false
```

With a healthy flusher, the cause reads "the background flusher is slow or
stalled". On the group-commit commit path it can name the membership lock
(see below).

An absurd configured value (`u64::MAX` ms) can make the deadline instant
unrepresentable; that degrades to "unbounded" rather than panicking the writer.

The **synchronous and handle-based append paths are bounded too** — they were
the remaining unbounded entries into the same ring buffer. The attribution
follows the **durability mode**, not the append family: the write-transaction
path uses the async batch append in *every* mode, and `Synchronous` starts no
background flusher, so an async append there is caller-drained as well and says
so. (Blaming a flusher that mode never starts pointed operators at
`is_healthy()`, which it reports as `true` by construction.)

```text
WAL append gave up after waiting 30000 ms: stripe 7 ring buffer full and nothing
drained it within the 30000 ms bound (0/1 entries placed); no consumer is
draining the buffer (Synchronous mode drains on the calling thread, only after
the append returns)
```

**A batch larger than one stripe goes in whole (Issue #4106).** Some drainers
cannot drain while the append waits: the calling thread in `Synchronous` mode,
and the flusher on the group-commit commit path, which holds the membership
lock while it places the frame. For these, a batch with more entries than the
ring has slots cannot go through the ring. It goes whole into a separate slot
(`src/storage/wal/oversized.rs`), and the next drain takes it together with the
ring entries. A transaction writes its ops plus 2 markers (`BeginTx`,
`CommitTx`), so with the default `stripe_capacity` this starts at 1,023
operations. The number of operations in a transaction is limited only by the
write buffer (`DEFAULT_MAX_OPERATIONS`, 50,000).

The slot holds one batch. A second oversized batch waits until a drain takes
the first, bounded by `max_append_block_ms`. A timeout there places nothing
(`entries_placed` is 0). See
[ADR-0082](adr/0082-oversized-frames-bypass-the-ring.md).

**A group-commit commit waits for room without the lock (Issue #3898).** The
commit holds the membership lock while it places its frame and registers
(Issue #3805). The flusher needs the same lock to drain. So the commit:

1. Takes the lock and checks that the ring has room for the whole frame (or,
   for a frame larger than the ring, that the oversized slot is free).
2. If not, releases the lock, wakes the flusher, and waits for room.
3. Takes the lock again and checks again.
4. Places the whole frame and registers, under the lock.

The flusher thus never drains part of a frame. The frame stays in one epoch,
and recovery always sees it whole. The wait for room is bounded by
`max_append_block_ms`, measured as time without progress (more free slots
restart it). A timeout there places nothing, has drainer
`background_flusher`, and is retriable when the flusher is healthy. A raw
append can fill the ring between step 3 and step 4. Then the commit waits
under the lock, and a timeout has drainer `blocked_flusher`.

A **closed** buffer still takes precedence over the deadline, even once the
deadline has passed: "shut down" is a permanent, actionable answer, while
"timed out" only reports that waiting did not help — so an orderly shutdown
never surfaces as a spurious stall alarm. That path keeps its historical
`"WAL buffer closed"` wording verbatim.

Setting `max_append_block_ms: 0` restores the legacy unbounded block.

> **Retriability (Issue #3800).** The timed-out entry is not in the WAL. A
> transaction batch can leave a prefix, but the prefix has no `CommitTx`, so
> recovery discards it. A retry of a transaction is therefore safe.
>
> | Case | Error | MCP / HTTP |
> |------|-------|------------|
> | Ring full, flusher healthy | `WalBackpressureTimeout`, `is_transient()` true | `UNAVAILABLE` / 503 + `Retry-After`, `retriable: true` |
> | Ring full, `is_healthy()` false | `WalBackpressureTimeout`, `is_transient()` false | `INTERNAL` / 500, `retriable: false` |
>
> `details` carries `stripe`, `waited_ms`, `bound_ms`, `batch_len`,
> `entries_placed`, `ring_capacity`, `drainer` (`background_flusher`,
> `blocked_flusher`, or `calling_thread`), and `flusher_healthy`.
>
> Retry guidance:
>
> - On `retriable: true`, retry with backoff. Start with a short delay (for
>   example 1 s) and increase it.
> - If retries keep failing in an async mode, check `is_healthy()`.
> - A raw append (`append_batch`, `append_batch_async`) is not framed. Its
>   prefix of `entries_placed` entries stays in the WAL and replays. Do not
>   retry the full batch: append only the rest.
>
> In `Synchronous` mode no background thread drains the ring. After a timeout,
> `ConcurrentWalSystem` drains and flushes the ring itself, so the prefix does
> not block later appends. If that flush fails, the result is a `WalError`
> with durability status UNKNOWN (`INTERNAL`, not retriable).
>
> The closed-buffer case stays `StorageError::WalError` ("WAL buffer closed").
> Group-commit acquisition timeouts also stay `WalError` (`INTERNAL`, not
> retriable): their durability status can be UNKNOWN.
>
> **LSN holes.** A timed-out append leaves its unplaced LSNs unwritten. The
> WAL records them as holes in `{wal_dir}/lsn_holes.json`, and the
> replication feed skips them (Issue #3897, ADR-0067). An oversized entry
> fails before LSN allocation, so it leaves no hole.
>
> **Known limit.** On the group-commit commit path, a fitting batch on a full
> ring waits the full bound: see Issue #3898.

### Flush-thread liveness

The background flusher publishes a heartbeat once per **completed** cycle,
before it parks for the next interval — so a flusher wedged inside its wait
stops publishing while a healthy one advances every interval:

```rust
// Strictly increasing while the flush thread is alive and scheduling.
println!("Heartbeat: {}", wal.flush_heartbeat());

// Process-lifetime count of non-poison cycle errors survived (never resets).
println!("Cycle errors: {}", wal.flush_cycle_errors());
```

`is_healthy()` now reports `false` on a stale heartbeat as well as on
outstanding flush errors — a flusher that died or wedged raises no error at
all, it just stops draining, so error counters alone can never see it:

| Condition | `is_healthy()` |
|-----------|----------------|
| Flushing normally | `true` |
| Consecutive flush errors outstanding | `false` |
| Heartbeat stale | `false` |
| No flush thread (e.g. `Synchronous`) | `true` — never stale |
| Startup, before the first cycle | `true` — the heartbeat is seeded at construction, so the full staleness window is grace |

Staleness threshold is `max(10 × flush_interval, 5s)`. The **5s floor** matters
because `10 × flush_interval` alone is tiny at realistic intervals (100ms at the
default `flush_interval_ms = 10`), which would let an ordinary scheduling hiccup
on a loaded CI box read as a dead flusher. `Synchronous` mode runs no background
flusher (the write path flushes inline), so it has no heartbeat that *could*
advance and is never judged stale.

The heartbeat clock is **monotonic** — microseconds since a process-start
`Instant` baseline, not the wallclock — so a system clock step or a
suspend/resume can neither invent staleness nor hide it.

A transient, non-poison coordinator error no longer takes the flush thread
down: the cycle is counted (`flush_cycle_errors`), logged, and retried on the
next interval. Only a **poisoned** coordinator lock still fails fast. Flush-path
logging goes through a non-panicking writer rather than `eprintln!`, because
`eprintln!` panics when stderr is closed (EPIPE) — killing the flush thread is
precisely the failure this path exists to report.

A `finish_flush` that cannot acquire the state mutex is likewise retained — on
a FIFO queue of un-finished epochs — and re-driven at the top of every
subsequent cycle, oldest first, stopping at the first entry that still fails.
Without that retry, one refused acquisition would leave the group-commit epoch
chain — and therefore the durability frontier — permanently wedged, with every
waiter parked behind it.

A queue rather than a single slot, because **an outcome is never dropped**. A
single slot forced the flusher to refuse to open a *new* epoch while one was
outstanding, which discarded that cycle's outcome — including a **failed** disk
flush. The failure then reached nobody, and a later cycle published a clean
success for the very epoch whose entries never reached disk: an
acknowledged-but-lost commit. The flusher now always opens an epoch and always
delivers its outcome; a queued epoch defers *delivery*, never suppresses the
*outcome*. This is safe because `finish_flush` already tolerates late and
out-of-order completion (a `completed_epochs` set parks epoch 6 until 5 lands)
and records an error against *its own* epoch regardless of arrival order.
Symmetrically, a failure whose `start_flush` was refused is carried into the
next epoch that does open — `current_epoch` did not move, so that epoch covers
exactly the transactions whose data was lost.

`flush()` and key rotation use the same queues (Issue #3908). They open an
epoch when they drain entries and finish it after the write. A failed write
fails the epoch. A refused `finish_flush` goes to the queue, and the flusher
retries it. A refused `start_flush` carries the failure to the next epoch.

Should the coordinator lock stay unusable for ~1024 consecutive cycles, the
flusher fails fast the same way a poisoned lock does. Dropping the oldest entry
would silently destroy the durability outcome the queue exists to preserve, and
growing without bound would convert a wedged lock into an OOM; neither is
defensible.

### Bounded group-commit lock acquisition

`GroupCommitConfig::acquire_timeout_ms` (default 120_000) bounds acquisition of
the group-commit coordinator's state mutex, and every acquisition site first
performs a non-blocking **re-entrancy check**: a thread that already holds the
guard is refused immediately rather than blocking on a mutex it owns.

The default is deliberately **strictly greater** than the `timeout_max_ms`
default (60_000), so a stuck *flusher* is always reported by the
`wait_for_flush` deadlock detector first and this bound only fires for a
genuinely stuck *mutex*. It is **deadlock detection, not a performance SLA**;
`0` disables it and restores unbounded `Mutex::lock`.

Setting `ALETHEIADB_WAL_REENTRANCY_PANIC=1` escalates a detected re-entrant
acquisition from an error to a panic. It is intended for CI, where a latent
lock-order bug should be un-ignorable. The environment variable is read **once
per process**, but the resulting policy is stored **per coordinator**, captured
at construction — so a test can pin either behavior on its own coordinator
instance regardless of how the job's environment is configured.

Both refusals are `StorageError::WalError` carrying a forensic payload sampled
*without* the mutex (that is the point — the reporter could not take it), so
the values are a triage lead rather than an authoritative read:

| Field | Meaning |
|-------|---------|
| site | Coordinator method that could not acquire (e.g. `register_transaction`) |
| waited / `acquire_timeout_ms` | Time actually spent, against the configured bound |
| holder thread token, holder site | Which thread held the guard, and from which method |
| waiters | Threads currently blocked on the mutex — how big the pile-up is |
| state mirrors | `current_epoch`, `flushed_epoch`, `batch_count` |
| durability disclosure | Commit-path sites only (see below) |

Counters `GroupCommitCoordinator::reentrancy_detections()` and
`acquire_timeouts()` expose both classes for health checks and soak tests; a
non-zero `reentrancy_detections` is always a caller bug.

> **Durability disclosure.** An acquisition timeout at a *commit-path* site
> (`register_transaction`, `wait_for_flush`) says so in its message: the
> frame can already be appended, so it can still replay at recovery. The
> transaction commit path adds the final outcome to the error. See
> [Commit-path abort record](#commit-path-abort-record-issue-3799).
> Observation sites wrote nothing and make no durability claim.

#### Contended acquisition ladder (Issue #3803)

A contended acquisition does not park on a futex. It yields once, then
sleeps 50µs, 100µs, ... up to a **2ms cap**, and tries the lock after each
sleep. A waiter at the cap can sleep through a freed lock for up to one cap,
so the cap sets the maximum extra wait. The cap also limits the overshoot
past `acquire_timeout_ms` to one sleep. The semantics of `acquire_timeout_ms`
do not change.

`benches/durability_modes.rs` (`group_commit_lock_acquisition`) has 64-thread
variants. `register_transaction_contended` gives the time per call.
`register_transaction_tail` prints p50/p99/p99.9/max. Results of two runs on
a 4-core runner:

| Measurement | 25ms cap (before) | 2ms cap |
|-------------|-------------------|---------|
| `contended/64` time per call | 23.4-23.8ns | 19.9ns |
| `tail/64` p99 | 490-492µs | 521-529µs |
| `tail/64` max | 3.6-7.4ms | 3.7-4.6ms |
| `tail/8` max | 1.9-3.3ms | 1.6-2.1ms |

A standalone model with 64 threads and no work outside the lock gave max
waits of 77-200ms with the 25ms cap. In that model, throughput at the 25ms
cap was 2-4x lower than at the 2ms cap, and the 2ms cap made the max 3-6x
lower.

The p99 changes by less than 8%. The first sleeps (50µs, 100µs, 200µs) set
the p99. The cap does not. `std::sync::Mutex::lock` queues waiters but has no
timeout. `parking_lot::Mutex::try_lock_for` has a timeout but no lock
poisoning. This module returns `LockPoisoned` and uses `std::sync::Condvar`.
Today the commit path serializes on `current_timestamp`, so few threads
contend for this mutex. If Issue #3804 removes that serialization, measure
the p99 again.

For the full call-site audit behind this hardening — including why re-entrant
acquisition was *impossible* in the audited source, and which two mechanisms
the audit confirmed instead — see the module documentation on
`src/storage/wal/group_commit.rs`.

### Bounded segment writer lock (Issue #3804)

The flush coordinator holds its segment `writer` lock during all segment
I/O, fsync included. On a hung volume the holder can stay in fsync for ever.

Foreground callers wait at most `acquire_timeout_ms` (default 120_000, `0` =
no bound) for this lock:

- `ConcurrentWalSystem::flush`
- `append_sync`, and Synchronous `append_batch` and `commit`
- WAL key rotation (`seal_active_segment_for_rotation`)

The background flusher has no bound. Its heartbeat reports a stall.

A foreground caller takes the lock **before** it drains the ring buffer. A
timeout drains nothing, so buffered entries stay and a later flush can make
them durable. Key rotation does flush, seal, advance, and reopen in one
acquisition.

In GroupCommit mode, `flush()` and key rotation then take `commit_membership`
(order: writer, then membership). They drain the ring and open the epoch in
that one step. After the write, they give the outcome to that epoch (Issue
#3908).

The error is `StorageError::WalError`:

| Field | Meaning |
|-------|---------|
| site | Blocked caller (`flush`, `append_sync`, `append_batch`, `commit`, `key_rotation`) |
| waited / `acquire_timeout_ms` | Time spent, against the bound |
| holder site, thread token | Who holds the lock (`background_flush` or a foreground site) |
| phase, time in phase | `locked`, `open`, `write`, `fsync`, or `rotate`, and for how long |

Example `reason` text:

```text
timed out acquiring the WAL segment writer lock at site 'flush' after 120000 ms
(acquire_timeout_ms = 120000): possible hung disk or deadlock. Holder: site
'background_flush', thread token 7, phase 'fsync' for 121534 ms. This call
drained no entries. Entries that are still in the ring buffer can become
durable in a later flush. The durability status of this call's entries is
UNKNOWN.
```

A timed-out call returns `Err`, but its entries can still become durable. The
unique-constraint enable and disable paths therefore buffer a compensating
record after a failed flush. Recovery cancels the original record when both
reach disk. In Synchronous mode, `shutdown()` does one bounded final flush, so
buffered entries are not lost on a clean shutdown.

`ConcurrentWalSystem::writer_acquire_timeouts()` counts these timeouts. A
second acquisition on the holder thread returns an error, not a deadlock.
See [ADR-0064](adr/0064-bounded-wal-writer-lock.md).

## Component Details

### LSN Allocator

The LSN allocator provides globally unique, monotonically increasing sequence numbers:

```rust
pub struct LsnAllocator {
    next_lsn: AtomicU64,
}

impl LsnAllocator {
    /// Allocate a single LSN (atomic operation)
    pub fn allocate(&self) -> LSN {
        LSN(self.next_lsn.fetch_add(1, Ordering::SeqCst))
    }

    /// Set next LSN (for recovery)
    pub fn set_next_lsn(&self, lsn: LSN) {
        self.next_lsn.store(lsn.0, Ordering::SeqCst);
    }
}
```

### Flush Coordinator

The flush coordinator manages segment files and coordinates flushing:

```rust
impl FlushCoordinator {
    /// Flush entries to disk
    pub fn flush(&self, mut entries: Vec<PendingEntry>, sync: bool) -> Result<FlushStats> {
        // 1. Sort by LSN to restore global order
        entries.sort_by_key(|e| e.lsn);

        // 2. Write to segment file
        for entry in &entries {
            self.write_entry(entry)?;
        }

        // 3. fsync if required
        if sync {
            self.sync()?;
        }

        // 4. Notify completion handles
        for entry in entries {
            if let Some(notifier) = entry.completion {
                notifier.complete(Ok(()));
            }
        }

        Ok(stats)
    }
}
```

## Debugging Tools

### Inspecting WAL Contents

```rust
use aletheiadb::storage::wal_reader::read_wal_entries;

// Print all entries
let entries = read_wal_entries(Path::new("data/wal"), LSN(1))?;
for entry in entries {
    println!("LSN {}: {:?}", entry.lsn.0, entry.operation);
}
```

### Checking WAL Metrics

```rust
let wal = ConcurrentWalSystem::new(config)?;

// After some operations...
println!("Total appends: {}", wal.total_appends());
println!("Total flushed: {}", wal.total_flushed());
println!("Current LSN: {:?}", wal.current_lsn());
```

## Adding New WAL Versions

The version is a byte in the segment header. It applies to every entry of the
segment. All of this is in `src/storage/wal/segment_reader.rs`:

| Version (plaintext / encrypted) | Adds |
|---|---|
| 1 / 2 | First format |
| 3 / 4 | Provenance on creates and updates |
| 5 / 6 | `principal` in the provenance |
| 7 / 8 | Transaction frames |
| 9 / 10 | Version ID of a delete or retraction |
| 11 / 12 | Provenance on deletes and retractions |
| 13 / 14 | Labels as strings |
| - / 16 | 9-byte header with the WAL key version |
| 17 / 18 | Version ID of a create |
| 19 / 20 | Nothing in the entries. It makes 0.6.0 refuse a directory with index files that it cannot read ([ADR-0095](adr/0095-older-builds-refuse-newer-index-files.md)) |

A build reads every older version and writes only the newest. It refuses a
newer one with `Unsupported WAL version`, so a new version ends the downgrade
path for a directory once the new build has written to it.

To add one:

1. Add a plaintext (odd) and an encrypted (even) constant. Extend
   `is_supported_segment_version`, `is_keyversioned`, `payload_version` and
   `WAL_VERSION_NEWEST`.
2. Write the new field in `serialization.rs` and gate its parse on the version.
3. Use the new constants in `FlushCoordinator::current_write_format`.
4. Raise `PROTOCOL_VERSION` in `src/storage/replication/tcp.rs`, and keep the old
   layout for peers that speak the old version.
5. Test that a segment of the previous version still replays.
   `tests/integration/release_compat.rs` does this with a data directory from
   each release.

## References

- [ADR-0007: Write-Ahead Log for Durability](adr/0007-wal-durability.md)
- [ADR-0012: Configurable Durability Modes](adr/0012-configurable-durability-modes.md)
- [ADR-0020: Concurrent WAL Architecture](adr/0020-concurrent-wal-architecture.md)
- [Write-Ahead Logging on Wikipedia](https://en.wikipedia.org/wiki/Write-ahead_logging)
- [PostgreSQL WAL Documentation](https://www.postgresql.org/docs/current/wal-intro.html)
- [LMAX Disruptor](https://lmax-exchange.github.io/disruptor/) - Lock-free ring buffer design
