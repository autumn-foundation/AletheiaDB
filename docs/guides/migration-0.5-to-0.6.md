# Migrating from AletheiaDB 0.5.x to 0.6.0

This guide is for users upgrading a working **0.5.0** deployment to **0.6.0**.
The changes that can affect you are listed below. The full list is in the
[0.6.0 section of the changelog](../../CHANGELOG.md#060---2026-12-27).

Upgrade soon if one of these applies to you:

- Your store is large. 0.5.0 could save a data directory that it then refused
  to open. The first limit was the string table, at 256 MiB (about 2 million
  records).
- You run replicas and use unique constraints (#4059, #4160).
- You query with SQL, or with labels on more than one node of a pattern.
- You use the provenance chain to detect edits of the files on disk.

---

## Before you upgrade (data safety)

**A 0.5.0 data directory opens in place**, also after a crash. The WAL, index
and backup formats have the same versions as in 0.5.0.

**You can go back.** 0.5.0 opens a directory that 0.6.0 wrote to, with two
exceptions:

- 0.5.0 keeps its size limits, so it refuses a store that is past one.
- 0.5.0 ignores the new files below. Property indexes are then not restored.

New files:

| File | Contents |
|---|---|
| `{persistence.data_dir}/property_indexes.dat` | Which property indexes exist |
| `{persistence.data_dir}/indexes/replicated_constraints.idx` | The unique constraints of a replica |

As with every upgrade, copy the data directory before the first 0.6.0 open.

---

## Upgrade checklist

1. Close 0.5.0 cleanly, and copy the data directory.
2. Bump the dependency: `aletheiadb = "0.6"`.
3. Check your queries against [Query semantics](#query-semantics). Look for
   single hops that you count, `ORDER BY` on an alias, comparisons of integers
   and floats, and labels on later nodes of a pattern.
4. If you use SQL, read [SQL](#sql).
5. If you use vector search, read [Vector search](#vector-search).
6. If you run replicas and the primary has unique constraints, read
   [Replicas](#replicas).
7. If you use the provenance chain, read [Provenance chain](#provenance-chain).
8. If scripts call the `aletheia` CLI, read [CLI](#cli).
9. If you match on query or plan enums, or build `QueryRow` by hand, read
   [Rust API changes](#rust-api-changes).
10. Python: `pip install --upgrade aletheiadatabase` (now 0.6.0).

---

## Query semantics

### Integers and floats compare by value

**Breaking:** `=`, `<>` and `IN` in AQL, SQL and single-pattern Cypher `WHERE`
compare an integer and a float by value (#4068). The comparison is exact, also
above 2^53.

| Stored value | Predicate | 0.5.0 | 0.6.0 |
|---|---|---|---|
| `30.0` | `n.x = 30` | false | true |
| `30.0` | `n.x <> 30` | true | false |

`find_nodes_by_property` and the filter of `list_nodes` still match the type
too.

### One row per edge

**Breaking:** a single hop in AQL, Cypher, SQL `MATCH` and `QueryBuilder` gives
one row per matching edge (#4100). Before, two parallel edges to one node gave
one row, and a self-loop gave none.

```text
MATCH (a)-[:KNOWS]->(b) RETURN DISTINCT b    -- one row per node
```

In Rust, use `QueryBuilder::distinct()`. The single hops of one pattern do not
cross the same edge twice. `traverse_and_rank`, `hybrid_query` and
variable-length patterns still give each node once.

### Every label and inline property counts

AQL and single-variable Cypher apply the label of every node in a pattern
(#4116). `MATCH (a:Person)-[:KNOWS]->(b:Company) RETURN b` returned people too.
AQL also applies the inline properties of later nodes. An inline `id` that is
not a node id, such as `(n {id: 'x'})`, is refused. It was ignored, and every
node matched.

Cypher `[:A|B]` follows edges of every listed type.

### `ORDER BY`

**Breaking:** `ORDER BY` on a `RETURN` alias sorts by what the alias names
(#4074). These keys gave wrong rows and are now errors:

- a name that is neither an alias nor a variable, such as `ORDER BY age`. Write
  `ORDER BY n.age`.
- an alias that `RETURN` gives to two different expressions.
- a whole node or relationship, such as `ORDER BY n`.
- in Cypher, a key that an aggregating `RETURN` does not return, and a variable
  other than the last node after `OPTIONAL MATCH`.

Values of different types now have one order (#4075). Ascending: lists,
vectors, byte arrays, strings, booleans, numbers, null. `min` and `max` use the
same order.

A query on `n.p = value` returns nodes by ascending id. The order was
arbitrary.

### Time ranges and zero-length paths

- A relationship pattern under `BETWEEN` follows the edges that were valid in
  the range (#4149). It followed the current edges.
- A transaction-time range (`FOR SYSTEM_TIME BETWEEN`,
  `transaction_time_between`) on a lookup by id or a traversal is refused. It
  was answered from the current state.
- A leading `OPTIONAL MATCH` honors `AS OF` and `BETWEEN` (#4148).
- A variable-length hop with a minimum of 0, such as `*0..3`, includes the
  start node.

### Limits

An AQL `WINDOW` query is refused with `INVALID_ARGUMENT` when its windows times
its aggregates are more than 100,000. Before, only the window count was capped.

A large query now uses all cores. The rows and their order do not change. Set
`query_parallelism = "off"` in the configuration to keep one core per query.

---

## SQL

SQL has its own guide now: [sql-queries.md](sql-queries.md).

- **Labels keep their case** (#4176). `FROM Person` reads the label `Person`.
  It read `person` before. Change the statement if your label is lowercase.
- **`MATCH` reads the node that an alias names** (#4146). It read the last node
  of the pattern.
- **`ORDER BY vec <=> ...` and `FROM KNN(...)` rank the rows of the table**
  (#4168). The table was ignored, and `LIMIT` applied before `WHERE`.

These statements returned wrong rows and are now errors:

- In a `MATCH` query: an unknown alias, a condition on two nodes joined with
  `OR` or `NOT`, a pattern that ends at a bound node, a label inside a pattern
  node, `MATCH` over `FROM edges`, and a `SELECT` item that is not a column.
- Vector `ORDER BY` and `KNN` over `FROM edges`.

---

## Vector search

- **The metric comes from the index.** `rank_by_similarity`,
  `traverse_and_rank` and AQL `RANK BY SIMILARITY` used cosine on every index.
  On an index with a Haversine, Hamming, Tanimoto or custom metric they are
  refused unless the query names a metric. Use `USING <metric>` in AQL, or
  `RankBySimilarityBuilder::metric` in Rust.
- **A metric that the query names is used** (#4119). If the index has another
  metric, the search scans the nodes. It is exact, and slower than the index.
- **The property comes from the query.** With several vector indexes, a search
  uses the one that you name (#4117). A query that names none reads
  `embedding`.

**`hybrid_query` (MCP and HTTP)** applies every argument to every combination
(#4118):

- Without `top_k`, a vector query returns at most 10 rows.
- `query_embedding`, `filter_label`, `vector_property`, `valid_time` and
  `transaction_time` apply to traversals too.
- An argument with no effect, such as `top_k` without `query_embedding`, is
  refused with `INVALID_ARGUMENT`.

**Cypher vector scores.** `RETURN d, vector.cosine(d.embedding, $q) AS score`
returns the node and the score, with or without `ORDER BY` (#4147, #4187). An
item that the row cannot hold, such as a literal, `id(d)` or a second vector
function, is an error.

---

## Server and tool results

- **`aletheia-daemon` refuses `as_of_valid_time` and `as_of_transaction_time`**
  on every plain HTTP tool route that does not take them (#4150). The routes
  that 0.5.0 left open ignored the key.
- An MCP response that a token budget cuts can carry another resume call than
  before. Always follow the call that the response gives. A budget too small
  for one row is refused with `min_viable_bytes`.
- `property_index(..).enable()` twice is not an error.

---

## Replicas

**Bootstrap a replica again if it restarted on 0.5.0 or earlier and the primary
has unique constraints.** Each restart lost the constraints that the replica
had received by streaming (#4160). 0.6.0 keeps them, but it cannot bring back
the lost ones. If you promote such a replica, it accepts duplicates.

See [replication-guide.md](replication-guide.md) and
[ADR-0083](../adr/0083-replica-records-its-constraints.md).

---

## Provenance chain

`verify_chain` and `aletheia verify` now also fail when somebody edited files on
disk where no sealed leaf looks: a forged version dated before the chain head,
a changed carry-forward version, or a changed copy of the current state.

A chain that 0.5.0 or earlier wrote can report a genuine version as never
sealed. Those releases did not seal each transaction that was committed with
`WriteTransaction::commit`. Check that the version is real, then start a new
chain. See
[provenance-hash-chain.md](provenance-hash-chain.md#v1-limitations).

---

## CLI

**Breaking:** `node`, `edge`, `traverse`, `backup`, `verify`, `import`,
`export` and `audit-export` exit 1 when neither `ALETHEIADB_DATA_DIR` nor
`ALETHEIADB_CONFIG` is set. They ran on a database that was deleted at exit.
Set `ALETHEIADB_DATA_DIR` to a temporary directory if a script relied on that.
`aletheia demo` needs no database.

`aletheia audit-render` and `audit-verify` escape stored text in their output.
The artifact format is the same.

---

## Rust API changes

Most of these matter only to code that builds or matches queries and plans by
hand.

- `ValueKey` has a new variant, `Float`.
- `Predicate` has new variants, `HasLabel` and `HasNodeId`.
- `QueryOp` has new variants, `TraverseAnyOf` and `ScoreBySimilarity`.
  `VariableOp` has `NextMatch` and `ReturnScored`.
- `QueryOp::VectorSearch.metric` and `QueryOp::RankBySimilarity.metric`, and
  their logical-plan forms, are `Option`. `None` is the metric of the index.
  AQL `RankClause` has a new field, `metric`.
- `UnaryOp::Traverse`, `OptionalStep::Traverse`,
  `PhysicalOp::IndexedTraversal` and `OptionalPhysicalStep::Traverse` have
  `labels` in place of `label`.
- `UnaryOp` has a new variant, `VectorScore`. `PhysicalOp` has
  `TemporalNodeRangeLookup`, `PropertyRangeScan`, `PropertyOrderScan`,
  `VectorScore` and `ExactVectorSearch`.
- `PhysicalOp::IndexedTraversal` and `OptionalPhysicalStep::Traverse` hold
  `temporal_context` as `Option<ReadTime>`. `OptionalPhysicalStep::Scan` is no
  longer a struct variant.
- `QueryRow` has a new public field, `entity_names`, and private fields. Build
  a row with a constructor, then set its public fields.
- `PropertyIndexInfo` has a new field, `kind`.
- `storage::index_persistence` no longer has `MAX_STRING_COUNT`,
  `MAX_STRING_LENGTH`, `MAX_GRAPH_INDEX_FILE_SIZE`,
  `MAX_GRAPH_DECOMPRESSED_SIZE`, `MAX_VECTOR_INDEX_FILE_SIZE`,
  `MAX_TEMPORAL_INDEX_FILE_SIZE`, `MAX_STRING_INTERNER_FILE_SIZE`,
  `MAX_MANIFEST_FILE_SIZE` and `MAX_MMAP_FILE_SIZE`. A load has no size limit
  ([ADR-0085](../adr/0085-a-load-takes-what-a-save-wrote.md)).
- `max_interned_strings` has no default. Set it if you want a bound.

---

## New and opt-in

- [Ordered property indexes](property-indexes.md), for ranges, `STARTS WITH`
  and `ORDER BY ... LIMIT`.
- Cursors on the MCP `query` tool, and `parallel: N` on `query`, `list_nodes`
  and `find_nodes_at_time`. See [mcp-query-tool.md](mcp-query-tool.md).
- `SimilarityQuery::property`, `QueryBuilder::distinct()` and
  `RankBySimilarityBuilder::metric`.
- Experimental: `nowcast`, `recheck_schedule`
  ([knowledge-half-life.md](knowledge-half-life.md)), `source_track_record`,
  `review_decision` ([belief-revision.md](belief-revision.md)),
  `verification_priority` and `breaking_sets`
  ([trust-propagation.md](trust-propagation.md)).

---

## Known issues

- `.albk` backups do not have the property index definitions, and replication
  does not send them. Create the indexes again after a restore or on a replica.
- SQL `SELECT COUNT(*)` without `MATCH` returns the rows, not a count.
- In a debug build, a query with a very large maximum depth, such as
  `[:KNOWS*1..1000000]`, can panic in the planner. Release builds answer it.

The 0.5.0 known issues (#4106, #4146, #4147, #4148, #4149) are fixed.

---

## SDKs

- **Python:** `aletheiadatabase` 0.6.0 follows the crate version. `find_similar`
  takes `property=` to name the vector index.
- **TypeScript:** `@aletheiadatabase/client` 0.2.1 works unchanged against a
  0.6.0 server. The `parallel` option needs a later SDK release. See
  [COMPATIBILITY.md](../../clients/typescript/COMPATIBILITY.md).
