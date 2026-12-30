# Architecture Decision Records (ADRs)

This directory contains Architecture Decision Records (ADRs) for AletheiaDB.

## What is an ADR?

An Architecture Decision Record captures an important architectural decision made along with its context and consequences. ADRs help teams document why certain decisions were made, making it easier for future team members to understand the rationale behind the architecture.

## ADR Format

We use a modified [MADR (Markdown Any Decision Records)](https://adr.github.io/madr/) format:

```markdown
# ADR-XXXX: Title

**Status:** Proposed | Accepted | Deprecated | Superseded by [ADR-YYYY]
**Date:** YYYY-MM-DD
**Deciders:** [list of people involved]
**Categories:** [storage, index, api, transaction, performance, etc.]

## Context

What is the issue that we're seeing that is motivating this decision or change?

## Decision

What is the change that we're proposing and/or doing?

## Consequences

### Positive
- What becomes easier or possible as a result of this change?

### Negative
- What becomes more difficult or requires additional work?

### Neutral
- What side effects or trade-offs should be noted?

## Alternatives Considered

What other options were evaluated?

## References

- Links to related issues, PRs, documentation, or research
```

## ADR Index

### Accepted

| ID | Title | Date | Categories |
|----|-------|------|------------|
| [ADR-0001](0001-hybrid-storage-architecture.md) | Hybrid Storage Architecture | 2024-12-31 | storage, performance |
| [ADR-0002](0002-bitemporal-data-model.md) | Bi-Temporal Data Model | 2024-12-31 | core, temporal |
| [ADR-0003](0003-mvcc-snapshot-isolation.md) | MVCC with Snapshot Isolation | 2024-12-31 | transaction, concurrency |
| [ADR-0004](0004-anchor-delta-compression.md) | Anchor+Delta Compression | 2024-12-31 | storage, performance |
| [ADR-0005](0005-csr-adjacency-format.md) | CSR Adjacency Format | 2024-12-31 | index, performance |
| [ADR-0006](0006-string-interning.md) | String Interning for Labels | 2024-12-31 | core, memory |
| [ADR-0007](0007-wal-durability.md) | Write-Ahead Log for Durability | 2024-12-31 | storage, durability |
| [ADR-0008](0008-property-value-types.md) | Property Value Type System | 2024-12-31 | core, api |
| [ADR-0009](0009-strong-id-types.md) | Strong ID Types | 2024-12-31 | core, type-safety |
| [ADR-0010](0010-dashmap-current-indexes.md) | DashMap for Current Indexes | 2024-12-31 | index, concurrency |
| [ADR-0011](0011-vector-search-integration.md) | Vector Search Integration (SUPERRAG) | 2024-12-31 | index, vector |
| [ADR-0015](0015-cicd-automation-workflow.md) | CI/CD Automation Workflow | 2026-01-03 | devops, automation |
| [ADR-0016](0016-embedding-providers.md) | Delegate Embedding Generation to embed_anything | 2026-05-04 | embeddings, api |
| [ADR-0017](0017-temporal-vector-strategy.md) | Temporal Vector Strategy | 2026-01-05 | vector, temporal |
| [ADR-0018](0018-temporal-vector-historical-integration.md) | Temporal Vector-Historical Integration | 2026-01-08 | vector, temporal, storage |
| [ADR-0019](0019-hybrid-query-planner.md) | Hybrid Query Planner | 2026-01-09 | query-engine, performance |
| [ADR-0020](0020-concurrent-wal-architecture.md) | Concurrent WAL Architecture | 2026-01-10 | storage, concurrency, durability |
| [ADR-0021](0021-hybrid-query-execution.md) | Hybrid Query Execution Engine | 2026-01-14 | query-engine, performance |
| [ADR-0022](0022-multi-property-vector-index.md) | Multi-Property Vector Index | 2026-01-15 | vector, index |
| [ADR-0023](0023-index-persistence-layer.md) | Index Persistence Layer | 2026-01-16 | storage, performance |
| [ADR-0024](0024-hybrid-logical-clock-timestamps.md) | Hybrid Logical Clock Timestamps | 2026-01-20 | core, temporal, distributed |
| [ADR-0061](0061-append-only-valid-time-supersession.md) | Append-Only Valid-Time Supersession on Update | 2026-10-01 | temporal, storage, core |
| [ADR-0062](0062-commit-path-abort-record.md) | Commit-Path Abort Record | 2026-11-28 | wal, recovery, durability |
| [ADR-0063](0063-temporal-vector-index-rebuild-from-history.md) | Rebuild the Temporal Vector Index from History | 2026-11-28 | vector, temporal, durability |
| [ADR-0064](0064-bounded-wal-writer-lock.md) | Bounded WAL Writer Lock for Foreground Callers | 2026-11-28 | wal, concurrency, diagnosability |
| [ADR-0065](0065-release-membership-on-full-ring.md) | Wait for WAL Ring Room Without the Membership Lock | 2026-11-29 | wal, concurrency, durability |
| [ADR-0066](0066-autumn-web-0-11-on-both-http-servers.md) | autumn-web 0.11 on Both HTTP Servers, with Shared Framework Hardening | 2026-11-29 | http, security, durability |
| [ADR-0067](0067-replication-feed-skips-recorded-lsn-holes.md) | Replication Feed Skips Recorded LSN Holes | 2026-11-29 | wal, distributed, durability |
| [ADR-0068](0068-buffer-reuse-adjacency-reads.md) | Buffer-Reuse Adjacency Reads | 2026-11-29 | index, performance, api |
| [ADR-0069](0069-framework-errors-and-native-rate-limiting.md) | Framework Errors in the #3234 Envelope, and Native Per-Principal Rate Limiting | 2026-11-30 | http, security, errors |
| [ADR-0070](0070-mcp-gate-rate-limiting.md) | Rate Limiting at the `/mcp` Gate | 2026-11-30 | http, security |
| [ADR-0071](0071-workspace-and-module-organization.md) | Workspace and Module Organization | 2026-12-01 | build, tooling, testing, architecture |
| [ADR-0072](0072-temporal-vector-snapshot-tiers.md) | Snapshot Tiers for the Temporal Vector Index | 2026-12-01 | vector, temporal, performance, memory |
| [ADR-0073](0073-post-quantum-crypto-profile.md) | Crypto Profile and the Post-Quantum Migration | 2026-12-04 | security, crypto, configuration |
| [ADR-0074](0074-ci-on-xtask.md) | CI Commands in a `cargo xtask` Crate on smop | 2026-12-11 | devops, build, testing |
| [ADR-0075](0075-edge-releases.md) | Rolling Edge Prerelease of Trunk | 2026-12-14 | devops, build |
| [ADR-0077](0077-single-writer-lock.md) | Every Open Takes a Single-Writer File Lock | 2026-12-22 | durability, wal, persistence |
| [ADR-0078](0078-log-the-version-id-of-a-create.md) | Log the Version Id of a Create in the WAL | 2026-12-23 | wal, durability, distributed |
| [ADR-0079](0079-between-is-the-union-of-as-of.md) | `BETWEEN` Is the Union of `AS OF` Over the Range | 2026-12-24 | query-engine, temporal |
| [ADR-0081](0081-mcp-read-worker-pool.md) | Timed MCP Reads Run on a Per-Server Worker Pool | 2026-12-24 | performance, concurrency, api |
| [ADR-0082](0082-oversized-frames-bypass-the-ring.md) | A Frame Larger Than One Stripe Bypasses the Ring | 2026-12-24 | wal, concurrency, durability |
| [ADR-0084](0084-cursors-seek-by-id-and-page-queries.md) | Cursor Pages Seek by Id, and `query` Pages Unsorted Results | 2026-12-25 | api, query, performance |
| [ADR-0085](0085-a-load-takes-what-a-save-wrote.md) | A Load Takes What a Save Wrote | 2026-12-26 | storage, durability |
| [ADR-0086](0086-parallel-cursors-split-the-id-range.md) | Parallel Cursors Split the Id Range | 2026-12-26 | api, query, performance |
| [ADR-0087](0087-one-query-uses-several-cores.md) | One Query Uses Several Cores | 2026-12-26 | query, performance |
| [ADR-0083](0083-replica-records-its-constraints.md) | A Replica Records Its Unique Constraints With the Index Snapshot | 2026-12-25 | replication, persistence, durability |
| [ADR-0088](0088-ordered-property-indexes.md) | Ordered Property Indexes, and Index Definitions That Survive a Restart | 2026-12-26 | index, query-engine, performance, api |
| [ADR-0089](0089-history-flush-to-cold-tier.md) | Old History Moves From Memory to the Cold Tier | 2026-12-28 | storage, memory, durability, api |
| [ADR-0090](0090-the-log-keeps-what-no-snapshot-holds.md) | The Log Keeps What No Snapshot Holds | 2026-12-29 | storage, durability, wal |
| [ADR-0091](0091-saves-write-what-changed.md) | Saves Write What Changed to Sorted Files | 2026-12-29 | storage, durability, performance |
| [ADR-0092](0092-the-chain-does-not-bind-structural-ids.md) | The Provenance Chain Does Not Bind the Ids of Structural Versions | 2026-12-29 | storage, security, durability |
| [ADR-0093](0093-the-log-shrinks-after-each-save.md) | The Log Shrinks After Each Save | 2026-12-29 | storage, durability, wal |
| [ADR-0094](0094-old-history-in-sorted-files.md) | Old History Is Kept in Sorted Files | 2026-12-29 | storage, durability, performance, api |
| [ADR-0095](0095-older-builds-refuse-newer-index-files.md) | Older Builds Refuse Newer Index Files | 2026-12-30 | storage, durability, wal |

### Proposed

| ID | Title | Date | Categories |
|----|-------|------|------------|
| [ADR-0012](0012-configurable-durability-modes.md) | Configurable Durability Modes | 2026-01-01 | storage, durability, performance |
| [ADR-0076](0076-trust-candidates-follow-the-evaluator.md) | Trust Candidate Sets Follow the Evaluator's Head-Following Graph | 2026-12-14 | trust propagation, lineage, experimental |
| [ADR-0013](0013-tiered-storage-architecture.md) | Tiered Storage Architecture | 2026-01-01 | storage, scalability, performance |
| [ADR-0014](0014-graph-sharding-strategy.md) | Graph Sharding Strategy | 2026-01-01 | storage, scalability, distributed |
| [ADR-0028](0028-encryption-at-rest.md) | Encryption-at-Rest Architecture | 2026-01-27 | security, storage, durability, encryption |

## Creating a New ADR

1. Copy `0000-template.md` to a new file with the next available number
2. Fill in the template sections
3. Submit a PR for review
4. Once accepted, update the index in this README

## ADR Lifecycle

```
Proposed → Accepted → [Deprecated | Superseded]
```

- **Proposed**: Under discussion, not yet implemented
- **Accepted**: Approved and implemented (or being implemented)
- **Deprecated**: No longer relevant, kept for historical context
- **Superseded**: Replaced by a newer ADR (linked in status)

## Categories

- `core` - Core data structures and primitives
- `storage` - Storage layer decisions
- `index` - Indexing strategies
- `transaction` - Transaction handling
- `concurrency` - Concurrency and thread safety
- `performance` - Performance optimizations
- `api` - Public API design
- `temporal` - Bi-temporal features
- `durability` - ACID durability guarantees
- `memory` - Memory management
- `type-safety` - Type system decisions
- `vector` - Vector search features
- `query-engine` - Query planning and execution
- `embeddings` - Embedding generation and providers
- `devops` - CI/CD and automation
- `scalability` - Horizontal and vertical scaling
- `distributed` - Distributed systems features
- `security` - Security, encryption, and authentication
- `future` - Planned future work
