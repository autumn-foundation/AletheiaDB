# Feature specs

These specs were written between February and May 2026, before most of the features existed. They are a record, not
a list of work to do. The "Review" and "Draft" labels inside the files are old: use the tables below.

Checked on 2026-12-30 against trunk f818567.

## Withdrawn: do not build

Nine ideas in 12 files. None is built, or only a first part is. No request from an application that uses AletheiaDB
and no workaround for a missing feature was found.

| Spec | State of the code |
|---|---|
| [004 Geospatial](004_geospatial.md) | Not built |
| [013 GraphQL API](013_graphql_api.md), [GraphQL API layer](VANTAGE_SPEC_GRAPHQL_API.md) | Not built. Issue #472 was closed as not planned |
| [014 Dimension reduction](014_dimension_reduction.md) | Not built |
| [Incremental materialized views](VANTAGE_SPEC_INCREMENTAL_MATERIALIZED_VIEWS.md) | Not built |
| [LLM-assisted query generation](VANTAGE_SPEC_LLM_ASSISTED_QUERY_GENERATION.md) | Not built |
| [Error severity levels](VANTAGE_SPEC_ERROR_SEVERITY_LEVELS.md) | Not built |
| [007 Sherlock 2.0](007-sherlock-temporal-patterns.md), [Sherlock 2.0](VANTAGE_SPEC_SHERLOCK_2.md) | Version 1 exists as an experimental module. The rest is withdrawn |
| [019 Temporal graph algorithms](019_temporal_graph_algorithms.md), [Chronos](VANTAGE_SPEC_CHRONOS.md) | Paths at one point in time exist. Paths in chronological order are withdrawn |
| [Temporal associative retrieval](FEATURE-001-temporal-associative-retrieval.md) | Depth 1 on the current state exists. More hops and past times are withdrawn |

**To reopen one:** name a person or an application that needs it now, and what they do today without it. Then write a
new spec. A new spec needs a success line and a date to remove the feature if nobody uses it.

## Partly built

| Spec | State of the code |
|---|---|
| [017 Read your writes for edges](017_read_your_writes.md) | A cascade delete sees the edges of its own transaction. `get_outgoing_edges` and `get_incoming_edges` still read only committed edges |

## Built

The main job of each spec is on trunk. This is not a check of every acceptance criterion.

| Spec | Where |
|---|---|
| [001 Developer experience](001-dx-improvements.md) | `src/prelude.rs`, `src/core/interning.rs` |
| [001 Temporal aggregation](001-temporal-aggregation.md), [008 Temporal aggregation and grouping](008_temporal_aggregation_and_grouping.md) | AQL, [plan](../plans/2026-07-15-temporal-aggregation-windows.md) |
| [001 Semantic pathfinding](001_semantic_pathfinding.md) | `src/semantic_search/semantic_navigator.rs`, MCP `semantic_path` |
| [002 Associative retrieval](002_associative_retrieval.md) | `src/semantic_search/fishing.rs` |
| [003 Semantic clustering](003_semantic_clustering.md) | `src/semantic_search/cartographer.rs` |
| [005 HTTP API](005_universal_http_api.md), [010 HTTP CRUD endpoints](010_universal_http_api_crud_endpoints.md) | `crates/aletheia-server` |
| [006 CLI](006-cli-tool.md) | `src/bin/aletheia.rs` |
| [009 Cascade delete](009_cascade_delete.md) | `delete_node_cascade` |
| [011 Distributed replication](011_distributed_replication.md), [High availability](VANTAGE_SPEC_HIGH_AVAILABILITY.md) | [Replication guide](../guides/replication-guide.md): asynchronous, with manual promotion |
| [012 Vector search phase 5](012_vector_search_phase5.md) | `src/index/vector/hnsw.rs`, and `execute_query` returns an iterator |
| [015 Local embeddings](015_local_embedding_support.md) | `src/embeddings.rs`, features `embeddings` and `embeddings-onnx` |
| [016 Wormhole](016_wormhole.md) | `src/experimental/diagnostics/wormhole.rs` |
| [018 Alchemy](018_alchemy.md) | `src/experimental/reasoning/alchemy.rs` |
| [020 Cypher mutations](020_cypher_mutations.md) | `src/cypher/mutation.rs` |
| [Cypher hybrid queries](VANTAGE_SPEC_CYPHER_HYBRID_QUERIES.md) | [Cypher compatibility](../guides/cypher-compatibility.md) |
| [Gestalt](VANTAGE_SPEC_GESTALT.md) | `src/semantic_search/gestalt.rs` |
| [Multi-index support](VANTAGE_SPEC_MULTI_INDEX_SUPPORT.md) | `list_vector_indexes` in `src/db/vector.rs` |
| [Metrics contract](VANTAGE_SPEC_PROMETHEUS_METRICS.md) | [Observability](../OBSERVABILITY.md) |
| [SQL:2011 temporal syntax](VANTAGE_SPEC_SQL_2011_TEMPORAL_SYNTAX.md) | [SQL guide](../guides/sql-queries.md) |
| [Streaming temporal queries, push](VANTAGE_SPEC_STREAMING_TEMPORAL_QUERIES.md), [pull](streaming-temporal-queries.md) | [Reacting to change](../guides/reacting-to-change.md): `subscribe_changes` and `list_changes` |
