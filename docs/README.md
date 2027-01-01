# AletheiaDB Documentation

AletheiaDB is a high-performance **bi-temporal graph database** in Rust that
combines graph traversal, vector similarity search, and full temporal history
in one consistent query. Start with the [Architecture overview](ARCHITECTURE.md)
for the system design, or [AGENTS.md](../AGENTS.md) for the condensed
feature/agent reference.

This page is the **task-oriented map** of all documentation — *"I want to… →
read this."* For the complete list of user guides grouped by feature, see the
[Guides index](guides/README.md).

---

## Get started / persist data

| I want to… | Read |
|------------|------|
| Understand what problem this solves | [Why AletheiaDB](guides/why-aletheiadb.md) |
| Learn the bi-temporal model | [Core Concepts](guides/core-concepts.md) |
| Install and build | [Installation](guides/installation.md) |
| Run my first queries | [Getting Started](guides/getting-started.md) · [60-Second Quickstart](guides/quickstart.md) |
| Run the server in a container | [Docker](guides/docker.md) |
| Configure the database | [Configuration Reference](CONFIGURATION.md) |
| Make data durable across restarts | [Persistence Guide](guides/PERSISTENCE.md) · [Index Persistence](guides/index-persistence-guide.md) · [WAL Internals](WAL.md) |
| Delete a node without orphaned edges | [Node Deletion](guides/node-deletion.md) |
| Snapshot / move a whole database | [Backup & Restore](guides/backup-restore.md) |

## Query the graph

| I want to… | Read |
|------------|------|
| Write AQL queries | [Query Language Design](query-language-design.md) |
| Write Cypher queries | [Cypher Compatibility Matrix](guides/cypher-compatibility.md) |
| Write SQL queries | [SQL Queries](guides/sql-queries.md) |
| Make a filter or sort fast | [Property Indexes](guides/property-indexes.md) |
| Read one large result with several workers | [Parallel cursors](guides/mcp-query-tool.md#parallel-cursors) |
| Understand query planning/execution | [Query Pipeline Guide](guides/query-pipeline-guide.md) |
| Drive the database from an LLM/MCP host | [MCP Query Tool](guides/mcp-query-tool.md) · [MCP Semantic-Search Tools](guides/mcp-semantic-search-tools.md) |
| Scope data per agent | [Namespaces Guide](guides/namespaces-guide.md) |
| Declare required/typed properties | [Schema Constraints](guides/schema-constraints.md) |

## Vectors & hybrid search

| I want to… | Read |
|------------|------|
| Add embeddings and k-NN search | [Vector Search Integration](guides/vector-search-integration.md) |
| Tune HNSW performance | [Vector Search Performance](guides/vector-search-performance.md) |
| Debug vector search | [Vector Search Troubleshooting](guides/vector-search-troubleshooting.md) |
| Combine graph + vector + temporal | [Hybrid Query Guide](guides/hybrid-query-guide.md) |
| Generate embeddings | [Embeddings](EMBEDDINGS.md) |
| Measure retrieval quality | [Retrieval Evaluation](guides/retrieval-eval.md) |
| Understand vector index internals | [Vector Search Design](VECTOR_SEARCH_DESIGN.md) · [Vector Index Format](vector-index-format.md) |

## Bi-temporal & time-travel

| I want to… | Read |
|------------|------|
| Learn valid time vs. transaction time | [Core Concepts](guides/core-concepts.md) |
| Join facts across time | [Temporal Joins](guides/temporal-joins.md) |
| Pin reproducible reads | [Named Snapshots](guides/snapshot-pin.md) |
| Store unlimited history cheaply | [Tiered Storage Guide](guides/tiered-storage-guide.md) |

## Provenance, lineage & trust

| I want to… | Read |
|------------|------|
| Get a tamper-evident provenance trail | [Provenance Hash Chain](guides/provenance-hash-chain.md) |
| Track fact-to-fact derivation | [Derivation Lineage](guides/derivation-lineage.md) |
| Compute confidence over lineage | [Trust Propagation](guides/trust-propagation.md) |
| Audit why a fact changed | [Belief-Revision Audit](guides/belief-revision.md) |
| Score how often a source was right | [Source track record](guides/belief-revision.md#source-track-record-how-often-has-this-source-been-right) |
| Pick the premise to re-check first | [Verification priority](guides/trust-propagation.md) |
| Schedule re-checks and estimate late facts | [Knowledge Half-Life](guides/knowledge-half-life.md) |

## React to change

| I want to… | Read |
|------------|------|
| Subscribe to committed changes (pull, long-poll, SSE) | [Reacting to Change](guides/reacting-to-change.md) |

## Security & compliance

| I want to… | Read |
|------------|------|
| Set up auth and roles | [Security Quickstart](guides/security-quickstart.md) |
| See the full authorization matrix | [Access Control Matrix](guides/access-control-matrix.md) |
| Understand encryption end-to-end | [Encryption (overview)](guides/encryption.md) · [Encryption at Rest (detail)](ENCRYPTION.md) |
| Satisfy GDPR right-to-erasure | [GDPR Crypto-Shred](guides/crypto-shred.md) |
| Export an audit trail | [Audit Export](guides/audit-export.md) |

## Operate & scale

| I want to… | Read |
|------------|------|
| Scale horizontally | [Sharding Guide](guides/sharding-guide.md) |
| Manage HTTP sessions/state | [HTTP State Management](guides/http-state-management.md) |
| Bound query cost on HTTP | [HTTP Query Limits](guides/http-query-limits.md) |
| Add tracing/metrics | [OpenTelemetry Tracing](guides/otel-tracing-guide.md) · [Observability](OBSERVABILITY.md) |
| Benchmark | [Benchmarking](BENCHMARKING.md) · [MCP Latency Benchmarks](guides/mcp-latency-benchmarks.md) |
| Move data in/out of other tools | [Parquet Import/Export](guides/parquet-import-export.md) · [Neo4j Import](guides/neo4j-import.md) · [Migrating from XTDB](guides/migrating-from-xtdb.md) · [Migrating from Datomic](guides/migrating-from-datomic.md) |
| Upgrade an existing deployment | [0.6 → 0.7 Migration](guides/migration-0.6-to-0.7.md) (from 0.5.x: [0.5 → 0.6](guides/migration-0.5-to-0.6.md) first; from 0.4.x: [0.4 → 0.5](guides/migration-0.4-to-0.5.md) before that; from 0.3.x: [0.3 → 0.4](guides/migration-0.3-to-0.4.md) before that; from 0.2.x: [0.2 → 0.3](guides/migration-0.2-to-0.3.md) before that; from 0.1.x: [0.1 → 0.2](guides/migration-0.1-to-0.2.md) before that) |

## Experimental — semantic temporal (`semantic-temporal` cohort)

These cover shipped-but-experimental features behind `semantic-*` flags:

- [Belief-Revision Audit](guides/belief-revision.md) — classify why a fact changed
- [Knowledge Half-Life](guides/knowledge-half-life.md) — survival analysis over fact volatility
- [Contradiction Genealogy](guides/contradiction-genealogy.md) — the life of competing claims
- [Counterfactual Replay](guides/counterfactual-replay.md) — "the world without source X"
- [Temporal Drift Alarms (demo)](guides/drift-alarms-demo.md) — detecting semantic drift

## Contribute

| I want to… | Read |
|------------|------|
| Follow the dev workflow | [Development Workflow](DEVELOPMENT_WORKFLOW.md) |
| Match the coding style | [Coding Standards](CODING_STANDARDS.md) |
| Write and run tests | [Testing](../TESTING.md) |
| Validate `unsafe` code | [Miri](MIRI.md) |

---

## Reference sections

- **[Guides](guides/README.md)** — the complete, feature-grouped guide index (single source of truth for every guide)
- **[Architecture](ARCHITECTURE.md)** and **[Architecture deep-dives](architecture/README.md)** — data model, storage, index, transaction, durability, scalability
- **[Architecture Decision Records](adr/README.md)** — the *why* behind each design choice
- **[Design plans](plans/)** — historical implementation plans (many marked executed); a plan captures the design at the time it was written, not necessarily current behavior
- **[Language bindings](../python/README.md)** — Python SDK (PyO3)

---

## Full reference list

Each core document, guide, and upgrade note, with what it holds.

### Core Documentation
- **[ARCHITECTURE.md](ARCHITECTURE.md)** - Architecture principles, design patterns, system design
- **[CONFIGURATION.md](CONFIGURATION.md)** - All configuration options, presets, tuning
- **[DEVELOPMENT_WORKFLOW.md](DEVELOPMENT_WORKFLOW.md)** - Complete development workflow
- **[CODING_STANDARDS.md](CODING_STANDARDS.md)** - Rust coding standards
- **[TESTING.md](../TESTING.md)** - Testing requirements and coverage
- **[MIRI.md](MIRI.md)** - Undefined behavior detection for unsafe code

### Language Bindings
- **[clients/typescript/README.md](../clients/typescript/README.md)** - TypeScript SDK (`npm install @aletheiadatabase/client`; the npm scope is `@aletheiadatabase` because `aletheiadb` is taken there too)
- **[python/README.md](../python/README.md)** - Python SDK (PyO3 bindings, `pip install aletheiadatabase`; the PyPI *distribution* is `aletheiadatabase` because `aletheiadb` there belongs to an unrelated project, but the *import* name is still `aletheiadb`)

### Feature Documentation
- **[WAL.md](WAL.md)** - Write-ahead log internals
- **[VECTOR_SEARCH_DESIGN.md](VECTOR_SEARCH_DESIGN.md)** - Vector search architecture and roadmap
- **[EMBEDDINGS.md](EMBEDDINGS.md)** - Embedding generation guide
- **[query-language-design.md](query-language-design.md)** - Query language grammar and semantics
- **[guides/derivation-lineage.md](guides/derivation-lineage.md)** - Derivation lineage between facts (Issue #3371)
- **[guides/provenance-hash-chain.md](guides/provenance-hash-chain.md)** - Tamper-evident provenance hash chain: `aletheia verify`, `verify_chain`/`export_chain_head` MCP tools, external anchoring (Issue #3351)

### Release & Upgrade
- **[CHANGELOG.md](../CHANGELOG.md)** - Release notes (current release: 0.7.0)
- **[guides/migration-0.6-to-0.7.md](guides/migration-0.6-to-0.7.md)** - Upgrading a 0.6.x deployment to 0.7.0 (no downgrade after the first open, `segments_to_retain` 2, history flush on by default with cold storage, 1 ms group commit, unknown MCP arguments refused, TypeScript SDK 0.3.0)
- **[guides/migration-0.5-to-0.6.md](guides/migration-0.5-to-0.6.md)** - Upgrading a 0.5.x deployment to 0.6.0 (integers and floats compare by value, one row per edge, labels on every node, SQL label case, `ORDER BY` aliases, index metric for vector ranks, bootstrap restarted replicas again)
- **[guides/migration-0.4-to-0.5.md](guides/migration-0.4-to-0.5.md)** - Upgrading a 0.4.x deployment to 0.5.0 (no downgrade after the first write, one live handle per directory, AQL reads the named variable, exact float `=` in `WHERE`, encrypted backups, audit-export format 3)
- **[guides/migration-0.3-to-0.4.md](guides/migration-0.3-to-0.4.md)** - Upgrading a 0.3.x deployment to 0.4.0 (openCypher null rules in `WHERE`, `with_config` is ephemeral)
- **[guides/migration-0.2-to-0.3.md](guides/migration-0.2-to-0.3.md)** - Upgrading a 0.2.x deployment to 0.3.0 (replicas before primary, no downgrade, new default caps)
- **[guides/migration-0.1-to-0.2.md](guides/migration-0.1-to-0.2.md)** - Upgrading a 0.1.x deployment to 0.2.0

### User Guides
- **[guides/vector-search-integration.md](guides/vector-search-integration.md)** - Complete vector search API
- **[guides/vector-search-performance.md](guides/vector-search-performance.md)** - Performance tuning
- **[guides/hybrid-query-guide.md](guides/hybrid-query-guide.md)** - Hybrid query API reference
- **[guides/index-persistence-guide.md](guides/index-persistence-guide.md)** - Index persistence details
- **[guides/tiered-storage-guide.md](guides/tiered-storage-guide.md)** - Tiered storage configuration and usage
- **[guides/sharding-guide.md](guides/sharding-guide.md)** - Graph sharding and distributed deployment
- **[guides/query-pipeline-guide.md](guides/query-pipeline-guide.md)** - Query execution pipeline
- **[guides/security-quickstart.md](guides/security-quickstart.md)** - Authentication, RBAC roles, API-key lifecycle
- **[guides/access-control-matrix.md](guides/access-control-matrix.md)** - Canonical role/operation authorization matrix
- **[guides/derivation-lineage.md](guides/derivation-lineage.md)** - Fact-to-fact derivation lineage: version-pinned upstream/downstream closures (Issue #3371)
- **[guides/trust-propagation.md](guides/trust-propagation.md)** - Computed confidence over lineage: combinators, per-label policy, trust_breakdown explainability, retraction/valid-time rules (Issue #3382)
- **[guides/namespaces-guide.md](guides/namespaces-guide.md)** - Agent-scoped namespaces: shared knowledge base + private agent scratch, isolated-by-default read scoping (Issue #3349)
- **[guides/multi-tenancy.md](guides/multi-tenancy.md)** - Multi-tenant isolation: one fully-separate `AletheiaDB` per tenant, per-tenant resource quotas + O(1) usage accounting, hard data isolation by construction (Issue #3365)
- **[guides/daemon-mode.md](guides/daemon-mode.md)** - Daemon-owned database: one `aletheia-daemon` process serving REST + MCP-over-HTTP, `ALETHEIADB_DAEMON_URL` stdio relays, Windows/Codex client setup (Issue #2905)

### Architecture Decision Records (ADRs)
See `docs/adr/` for all architectural decisions.
