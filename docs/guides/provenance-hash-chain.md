# Tamper-Evident Provenance Hash Chain (Issue #3351)

AletheiaDB records bi-temporal history that is append-only *by convention*. The
**provenance hash chain** upgrades that to a **cryptographic, tamper-evident**
guarantee: an opt-in sidecar that binds every committed transaction into a
domain-separated hash chain (SHA-256, or SHA-384 under the `cnsa2` crypto
profile; see [Hash algorithm](#hash-algorithm)) over recorded history, so that any post-hoc
alteration — editing a byte of a stored version, deleting/reordering/inserting a
transaction, truncating the tail — is **detectable**, and (against an
externally held anchor) rollback and fork are **provable**.

It is **disabled by default**. A database that does not enable it keeps
byte-identical behavior and on-disk layout, and pays nothing on the write path.

> **Scope.** This complements — it does not replace — the single-entity
> [signed audit export](../guides/mcp-query-tool.md) (Issue #3358). The audit
> export proves *one entity's* history offline with a signature; the hash chain
> gives a *database-wide* tamper-evidence guarantee over all recorded history.
> See [ADR-0057](../adr/0057-provenance-hash-chain.md) for the design rationale.

## Enabling the chain

### Programmatically

```rust
use aletheiadb::{AletheiaDB, AletheiaDBConfig};
use aletheiadb::config::WalConfigBuilder;
use aletheiadb::provenance_chain::{ChainConfig, ChainFsyncMode};

let config = AletheiaDBConfig::builder()
    .wal(WalConfigBuilder::new().wal_dir("data/wal").build())
    .chain(ChainConfig {
        enabled: true,
        fsync: ChainFsyncMode::Batched, // default; see durability below
        dir: None,                       // default: <data_dir>/chain
    })
    .build();

let db = AletheiaDB::with_unified_config(config)?;
```

The chain lives under `<data_dir>/chain` by default (the parent of the WAL
directory), or an explicit `dir` override.

### Via TOML (`config-toml`)

The chain round-trips through the unified config file, so the same database can
be opened with the chain enabled by every binary (CLI, MCP server, HTTP server)
that honours `ALETHEIADB_CONFIG`:

```toml
[wal]
wal_dir = "data/wal"

[chain]
enabled = true
fsync = "per_transaction"   # per_transaction | batched | never
# dir = "data/chain"        # optional; defaults to <data_dir>/chain
```

Omitting the `[chain]` section keeps the chain disabled (byte-identical to a
config that predates this feature).

## `aletheia verify` (CLI)

The CLI opens the database via `ALETHEIADB_CONFIG` (TOML) or
`ALETHEIADB_DATA_DIR`, then verifies the chain.

> **The chain must be enabled for the opened data dir.** Opening a data dir
> alone (`ALETHEIADB_DATA_DIR`) does **not** enable the chain. Point
> `ALETHEIADB_CONFIG` at a TOML config whose `[chain]` section has
> `enabled = true`. If the chain is disabled, `aletheia verify` prints a clear
> message and exits non-zero.

```
aletheia verify [--entity <node|edge>:<id>] [--export-head PATH] [--against PATH] [--json]
```

### Full-chain verify (default)

```console
$ ALETHEIADB_CONFIG=aletheia.toml aletheia verify
Provenance chain verification: PASS (scope: full)
  head seq:             128
  head digest:          9f2c…a1
  transactions checked: 128
```

On tamper the earliest broken position is reported and the process exits
non-zero:

```console
$ aletheia verify
Provenance chain verification: FAIL (scope: full)
  head seq:             128
  head digest:          9f2c…a1
  transactions checked: 63
  earliest broken seq:  64
  reason:               recomputed leaf(s) differ from sealed leaves
error: provenance chain verification FAILED (full) at seq 64
```

### Entity-scoped verify

Recompute only one entity's contribution (no full scan):

```console
$ aletheia verify --entity node:42
Provenance chain verification: PASS (scope: entity)
  ...
```

### Export the head anchor

Write the current chain head to a JSON file for offsite storage:

```console
$ aletheia verify --export-head head-2026-07-12.json
Exported chain head anchor to head-2026-07-12.json
  seq:    128
  digest: 9f2c…a1
```

### Verify against a stored anchor (fork/rollback detection)

Prove the current chain append-only-extends a previously exported head:

```console
$ aletheia verify --against head-2026-07-12.json
Provenance chain verification: PASS (scope: anchor)
  ...
```

A missing record at the anchor's sequence is reported as a **rollback**
(truncation); a mismatching digest as a **fork** (divergence). Both exit
non-zero.

Add `--json` to any mode for machine-readable output:

```console
$ aletheia verify --json
{
  "scope": "full",
  "passed": true,
  "head_seq": 128,
  "head_digest": "9f2c...a1",
  "earliest_broken_seq": null,
  "reason": null,
  "transactions_checked": 128
}
```

## Attesting one conclusion's premises (experimental)

With `semantic-reasoning`, `AletheiaDB::attest_premises` scopes verification
to the evidence behind one conclusion: the conclusion version plus its upstream
derivation lineage (see [derivation-lineage.md](derivation-lineage.md)). For
each fact version it reports whether that exact version is sealed (`sealed`,
`pending`, or `predates_chain`) and whether its entity's sealed history still
recomputes, then gives one verdict:

- `tampered`: some premise or the conclusion no longer matches what was
  sealed; `tampered()` names it.
- `intact`: every fact is sealed and verified, and the closure was not
  truncated by its depth or entry bound.
- `incomplete`: nothing was found altered, but the chain cannot vouch for
  everything (a fact is unsealed, or the closure was truncated).

A forged fact outside the closure does not taint it, unlike `verify_chain`.
The returned `chain_head` is read after every check; export it as an anchor and
call `verify_chain_against` later to prove the attested state was not rolled
back. Code: `src/experimental/reasoning/premise_attestation.rs`.

## MCP tools

Two read-class (`reader` role) tools expose the chain to an LLM/agent:

### `verify_chain`

Three modes, resolved in precedence order:

| Arguments | Mode |
|-----------|------|
| `against` (an exported head object) | **Anchor extension** — prove append-only extension; detect rollback/fork. |
| `entity_kind` (`"node"`/`"edge"`) + `id` | **Entity-scoped** — recompute only that entity's contribution. |
| *(none)* | **Full** — walk the whole chain from genesis; localize `earliest_broken_seq` on tamper. |

Returns `{scope, passed, head_seq, head_digest, earliest_broken_seq, reason,
transactions_checked}`.

### `export_chain_head`

No arguments. Returns the current chain head checkpoint
`{seq, digest, commit_ts, anchor_lsn, genesis_digest}` (digests as lowercase
hex) — store it offsite and pass it back as `verify_chain`'s `against`.

### Errors

Both tools use the [structured error codes](../guides/mcp-query-tool.md)
(Issue #3234). When the chain is not enabled for the database the response is a
non-retriable `FAILED_PRECONDITION` — never a silent empty "pass". A malformed
`against` anchor or a bad `entity_kind` is `INVALID_ARGUMENT`.

## `database_stats` chain block

The `database_stats` tool (and the Rust `AletheiaDB::stats()` snapshot) carries
a `chain` block — an O(1) read of the in-memory head, safe to call frequently:

```json
{
  "chain": {
    "enabled": true,
    "head_seq": 128,
    "head_digest": "9f2c...a1",
    "genesis_digest": "0000...",
    "hash_algorithm": "sha256",
    "last_verified": { "passed": true, "at_micros": 1752307200000000 }
  }
}
```

When the chain is disabled, every optional field is `null` and `enabled` is
`false` — never a misleading zero.

## Hash algorithm

A chain hashes with one algorithm for its whole life (ADR-0073 Phase 3):

| Chain | Hash | Digest size | Store format version | Same, last written by 0.6.0 or older |
|-------|------|-------------|----------------------|--------------------------------------|
| Created under the `default` profile, or before Phase 3 | SHA-256 | 32 bytes | 3 | 1 |
| Created under `cnsa2` | SHA-384 | 48 bytes | 4 | 2 |

A chain of an older release opens as it is, and gets the new version when this
release seals its first transaction in it. **The older release then refuses to
open the database** ("unsupported chain log version"), because it can't check
the new leaves ([ADR-0092](../adr/0092-the-chain-does-not-bind-structural-ids.md)).
To go back to it, move the chain directory aside.

The store records the hash in its `ALCHAIN1` / `ALCHEAD1` headers, so open
reads an existing chain under any profile and keeps its hash. The genesis
digest's length fixes the hash for `verify`, `export_chain_head` anchors and
`database_stats`, which reports it as `hash_algorithm`.

`cnsa2` refuses to open a SHA-256 chain. Move the chain directory aside (or
set a new `chain.dir`) to start a SHA-384 chain; keep the old one and its
anchors to verify the old history. Releases before Phase 3 can't read a
SHA-384 chain.

## Durability semantics per WAL mode

Sealing runs on a **background sealer thread**, off the commit critical path:
the hot path only captures the version refs a transaction produced and enqueues
them. This keeps enabled-path write throughput within budget (the acceptance
target is ≥ 90% of the chain-disabled GroupCommit baseline; see the
`provenance_chain` benchmark).

The `ChainFsyncMode` flush policy controls how the sidecar log reaches disk,
independently of the WAL durability mode:

| `ChainFsyncMode` | Behavior |
|------------------|----------|
| `PerTransaction` | fsync after every appended chain record (strongest). |
| `Batched` (default) | rely on explicit flush / OS writeback (keeps hashing off the commit path). |
| `Never` | durability is entirely the OS's decision (fastest, weakest). |

The key invariant: **the WAL is the source of truth; the chain is derived.**
The chain is a pure function of recorded history, so it is **re-derivable on
recovery**. At startup, after WAL replay restores history, the unsealed tail is
rebuilt by grouping every restored version by its exact commit timestamp and
sealing each transaction beyond the loaded head. A chain record therefore can
never be *more* durable than the WAL transaction it describes, and never needs
to be: if a crash loses chain records for already-committed WAL transactions,
recovery re-derives them. No WAL durability mode can produce a chain that
disagrees with recovered history.

This needs replay to give each version the id that the chain sealed. The WAL
logs the id of every write for this. It does not log the ids of structural
versions, so no leaf binds those (Issue #4292). **WAL segments from 0.4.0 and older do not
log the id of a create**, so a create that such a build wrote can still get
another id at replay, and `aletheia verify` then reports a mismatch on data that
nobody changed (Issue #4143). If the old build runs with `[persistence]`
enabled, close it cleanly before the upgrade: the stored index keeps the ids,
and nothing is replayed. A database without index persistence has no stored ids,
so its older creates stay affected.

### What is guaranteed per WAL mode × flush mode

Two independent questions:

1. **Did the transaction survive the crash?** — the WAL mode decides.
   `Synchronous` and `GroupCommit` are ACID (the transaction is durable before,
   or as, commit returns). `Async` is eventual: a crash may lose the most recent
   commits — but anything the WAL loses was never committed, so the chain
   correctly never sealed it.
2. **Was its chain record on disk, or re-derived on recovery?** — the
   `ChainFsyncMode` decides, and the answer never changes correctness, only
   whether the record is read from `chain.log` or re-folded from history:

| WAL mode | `ChainFsyncMode` | Sealed-and-durable on the sidecar | Re-derived on recovery |
|----------|------------------|-----------------------------------|------------------------|
| `Synchronous` / `GroupCommit` | `PerTransaction` | Every record whose async-sealer `append` fsynced before the crash. | Committed transactions the sealer had not yet processed. |
| `Synchronous` / `GroupCommit` | `Batched` (default) | Records flushed by an explicit `flush()`, the shutdown checkpoint, or OS writeback. | Everything since the last sidecar flush. |
| `Synchronous` / `GroupCommit` | `Never` | Nothing guaranteed by the chain layer. | The whole unflushed tail. |
| `Async` | any | As above, **bounded by** what the WAL retained. | The tail the WAL kept but the sealer had not durably sealed. |

In every cell the re-derived tail reproduces the exact digests a live seal
would have produced (the fold is deterministic over commit-ordered records), so
a **pre-crash exported anchor still verifies** after recovery — proven by the
`finding4_partial_tail_rebuild_matches_precrash_anchor` integration test (a
genuine mid-workload crash: a sealed prefix on disk plus an unsealed tail
rebuilt from history).

### Backpressure (tail-latency tradeoff)

Sealing runs off the commit path through a bounded channel. When that channel is
**full**, the committing thread **inline-seals** the transaction itself rather
than blocking or dropping it (drop-to-sync-seal). This keeps the "every
committed transaction is sealed exactly once" guarantee, at the cost of a
tail-latency spike on commits during sustained bursts that outrun the sealer —
a deliberate correctness-over-latency choice.

## External anchoring workflow

Tamper-*evidence* within the log detects mutation, deletion, reordering, and
truncation. Detecting **rollback** and **fork** against an adversary who can
rewrite the *entire* sidecar log requires an external anchor:

1. **Export** the head periodically: `aletheia verify --export-head head.json`
   (or the `export_chain_head` MCP tool).
2. **Store it offsite** — an append-only external system, a signed commit, a
   witness service, etc. (The v1 anchor is unsigned; establishing authorship is
   the operator's responsibility.)
3. **Verify-against** later: `aletheia verify --against head.json` (or
   `verify_chain` with `against`). A truncated chain (rollback) or a diverged
   digest (fork) is reported and exits non-zero.

The security boundary is exactly the last externalized anchor: everything after
it is tamper-evident within the log, but only tamper-*proof* against a full-log
rewrite up to the anchor point.

## Threat boundary (summary)

| Threat | Guarantee |
|--------|-----------|
| Edit a stored version's properties, **label**, **edge source/target**, provenance, or creation coordinates | Detected by full/entity verify (earliest seq localized). The per-version leaf binds all of these. |
| Un-delete a version (re-open a delete tombstone), re-validate a retraction (extend or remove its `valid_to`, also a future-dated one), or end a live fact (give it a `valid_to`) | Detected: the leaf binds the tombstone flag and every version's `valid_to`. |
| Open a gap or an overlap in an entity's transaction time (move a version's `transaction_to`) | Detected by full/entity verify: a version's `transaction_to` must be the commit of the write that superseded it, or open if none did. |
| Edit, move, remove or forge a carry-forward or re-asserted version (the ones an update or a backfill writes to keep earlier values) | Detected by full verify, and by entity verify for the versions linked from the entity's latest one. |
| Edit the current state (`get_node`, listings, traversals, queries): a node's or edge's label, endpoints or properties, a removed, restored or forged entity, an edge listed under the wrong node | Detected by full verify. Entity verify checks that entity's own record. |
| Edit, remove or replace the link of a version on disk (`cold.redb.sorted`), which decides what an `AS OF` read finds | Detected by full verify and by entity verify. A link stored under another version's id stops the open. |
| Forge an entry in the file of the temporal adjacency index | Has no effect: each open builds that index from the versions. |
| Delete / reorder / insert a transaction | Detected by full verify. An inserted transaction dated more than one second before the head is found when the database opens; see [below](#the-unsealed-tail--offline-tamper-boundary) for a later one. |
| Truncate the tail | Detected by verify-against an exported anchor (rollback). |
| Fork to an alternate history | Detected by verify-against an exported anchor (fork). The anchor check **re-folds the log from genesis** up to the anchor sequence and requires the chain's genesis digest to match the anchor's, so a fabricated log that merely parrots the anchor digest at that sequence is rejected. |
| Rewrite the entire sidecar log | Detectable only against an externally held anchor (re-folded, per above). |

### What the digest binds (determinism)

The per-transaction digest binds the **full HLC commit timestamp** (wallclock
micros + logical counter) and the transaction's sorted leaves — **not** the
transaction id. The chain digest is a deterministic function of the record set
**sorted by commit timestamp**, so a chain rebuilt from replayed history after a
crash reproduces the exact pre-crash head digest (a pre-crash anchor still
verifies), regardless of the order in which commits were originally enqueued.

### Exact leaf coverage

A byte-edit of a stored version is caught if it changes any of: entity id +
kind, version id, the link to the previous version, node **label**, edge **source/target**,
`valid_from`, `valid_to`, `transaction_from`, provenance, the **sorted**
property set, and the `is_tombstone` flag. A version's `valid_to` is fixed when
the version is written (a later update leaves the prior valid interval open), so
it is bound directly.

When the previous version is a [structural one](#state-that-no-leaf-binds), the
leaf binds the id of the last write behind it, and whether the structural version
is a carry-forward or a re-asserted one. The structural id itself can change at
replay.

### State that no leaf binds

Some of what a reader sees is derived from the sealed versions and is not
sealed itself. Verification derives it again and compares:

- **`transaction_to`** is written later, by the commit that supersedes the
  version.
- **Structural versions** ([ADR-0061](../adr/0061-append-only-valid-time-supersession.md))
  restate an earlier value after an update or a backfill. The log does not
  record their ids.
- **Current state** and its adjacency lists are a second copy of each entity's
  latest version.
- **The links of the cold tier** ([ADR-0089](../adr/0089-history-flush-to-cold-tier.md))
  repeat the ids, label, endpoints and times of each version on disk. An open
  fills the temporal indexes from them, so each link must match its version.

For the first two, verification repeats the entity's writes in order. A write
decides which versions it closes and which structural versions it adds, so
every stored version and end must match the outcome. A failure outside a leaf
is reported at the first transaction sealed at or after the version at fault,
or at the head for current state.

Vector index files are not checked: an edit to one can change which neighbours
a search returns, but not the content of a node or edge.

### The unsealed-tail / offline-tamper boundary

Tamper-evidence covers the **sealed prefix**. A version is bound into the chain
by its *first seal*; content altered **before** that seal (or altered offline,
before the startup rebuild re-folds the tail) is re-blessed on rebuild — the
rebuild seals whatever bytes history holds. Sealing is near-immediate after
commit, so the window is small, but the guarantee is precisely "no **post-seal**
mutation goes undetected," not "no mutation is ever possible."

A write in history that the chain does not hold is part of that tail only if it
is newer than the head, or at most one second older: a crash can catch a commit
unsealed while a later one is sealed. An older one was added after its time was
sealed, so the startup rebuild leaves it unsealed and verification fails. A
version forged inside the tail window is sealed like a real one; only an anchor
exported before the edit shows it.

### v1 limitations

- The exported anchor is **unsigned** (authorship is the operator's
  responsibility; signing is a follow-up).
- Entity-scoped verification is **layered**, not a Merkle-inclusion proof.
- **Unbounded in-memory growth.** The chain keeps its full record vector and
  entity index resident in RAM (linear in transaction count — no spill/eviction
  in v1), and full/anchor verification and export snapshot-**clone** that vector
  under lock (entity verify borrows in place and does not clone). Resident
  memory grows with history and a full-verify transiently doubles the record
  footprint; bounding/spilling and a clone-free verify are tracked follow-ups.
- The chain is **lineage-style**: it is not woven into the WAL format; chain
  state is re-derived on recovery rather than loaded from a durable
  chain-specific WAL payload (durable rehydration is a tracked follow-up that
  will not change the verification contract).
- A chain sealed before every `valid_to` was bound (0.4.0 and earlier) holds
  leaves without the `valid_to` of a **future-dated** retraction (one whose
  end is later than its write). Verifying such a chain reports the first of
  those versions as broken. Check that the retraction is genuine, then start a
  new chain: move the chain directory aside, reopen to rebuild it from history,
  and export a new anchor.
- Chains from 0.5.0 and earlier can report a genuine version as **never
  sealed**. Those releases did not seal a transaction committed with
  `WriteTransaction::commit` (the closure form, `AletheiaDB::write`, was
  sealed), and a chain rebuilt after a crash could seal structural versions.
  Check the version named in the failure, then start a new chain as above.
- Leaves sealed by 0.6.0 and older bind the id of a structural version, which
  replay can change. Verification finds the sealed id again if it is one of the
  1024 ids after the write that made the version. It does not find it for an
  update in a transaction of more than about 1024 operations, and then reports a
  mismatch on data that nobody changed. Start a new chain as above.
- Cold tier: verification reads versions through the tiered (hot **and** cold)
  path, so it does not false-fail after a sealed version migrates to the
  cold tier. The startup **tail rebuild** scans hot history only; a version
  migrated to cold before its transaction was ever sealed would be omitted from a
  from-scratch rebuild (migration normally happens well after sealing, so this is
  a narrow edge and a tracked follow-up). A version forged directly in the cold
  tier that no version chain links is not looked for.

## See also

- [ADR-0057](../adr/0057-provenance-hash-chain.md) — design rationale and
  alternatives.
- [Access control matrix](../guides/access-control-matrix.md) — `verify_chain`
  / `export_chain_head` are `reader`-class.
- Issue #3358 signed audit export — single-entity, offline-verifiable evidence.
