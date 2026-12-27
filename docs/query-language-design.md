# Query Language Design for AletheiaDB

This document describes the query language extensions for AletheiaDB, providing a Cypher-like syntax with support for vector search operations, bi-temporal queries, and hybrid graph-vector queries.

## Overview

AletheiaDB's query language (AQL - Aletheia Query Language) extends the Cypher graph query language with:

1. **Vector Search Operations**: Native k-NN search and similarity-based ranking
2. **Bi-Temporal Queries**: Point-in-time and time-range queries
3. **Hybrid Queries**: Unified syntax combining graph, vector, and temporal operations

## Design Principles

1. **Cypher Compatibility**: Familiar syntax for graph database users
2. **Composability**: Operations can be freely combined
3. **Explicit Semantics**: Clear behavior for all operations
4. **Performance Hints**: Optional syntax for query optimization

## Grammar Specification

### EBNF Grammar

```ebnf
(* Top-level query *)
query           = [ temporal_clause ]
                  ( match_clause | vector_clause )
                  ( window_clause
                  | align_clause
                  | ( { where_clause }
                      [ return_clause ]
                      [ order_clause ]
                      [ skip_clause ]
                      [ limit_clause ] ) ) ;

(* Temporal Clauses *)
temporal_clause = as_of_clause | between_clause ;
as_of_clause    = "AS" "OF" timestamp [ "," timestamp ] ;
between_clause  = "BETWEEN" timestamp "AND" timestamp ;
timestamp       = string_literal | integer_literal ;

(* Temporal Aggregation Window Clause - Issue #3363 *)
(* A self-contained terminal clause: it carries its own aggregate RETURN and
   may not be combined with WHERE/ORDER/SKIP/LIMIT. It buckets the matched
   node's valid-time history into fixed tumbling windows over an explicit
   [start, end) valid-time range and returns one row per window. *)
window_clause   = "WINDOW" integer_literal window_unit
                  "OVER" "VALID_TIME" "FROM" timestamp "TO" timestamp
                  [ "AS" "OF" "SYSTEM_TIME" timestamp ]
                  "RETURN" window_agg { "," window_agg } ;
window_unit     = "MINUTE" | "MINUTES" | "HOUR" | "HOURS" | "DAY" | "DAYS"
                | "WEEK" | "WEEKS" | "MONTH" | "MONTHS"
                | "QUARTER" | "QUARTERS" | "YEAR" | "YEARS" ;
window_agg      = window_func "(" window_arg ")" [ "AS" identifier ] ;
window_func     = "COUNT" | "SUM" | "AVG" | "MIN" | "MAX" | "CHANGES" ;
window_arg      = "*" | identifier [ "." identifier ] ;

(* Temporal Join / Align Clause - Issue #3379 *)
(* A self-contained terminal clause: it carries its own RETURN and may not be
   combined with WHERE/ORDER/SKIP/LIMIT. It aligns the matched participants at
   matching valid-time coordinates over an explicit [from, to) range, in either
   event-aligned (ASOF) or interval-overlap mode. See
   docs/guides/temporal-joins.md. *)
align_clause    = "ALIGN" align_mode
                  "OVER" "VALID_TIME" "FROM" timestamp "TO" timestamp
                  [ "AS" "OF" "SYSTEM_TIME" timestamp ]
                  "RETURN" align_item { "," align_item } ;
align_mode      = "EVENTS" "DRIVER" identifier | "OVERLAP" ;
align_item      = identifier [ "." identifier ] [ "AS" identifier ] ;

(* Match Clause - Graph Pattern Matching *)
match_clause    = "MATCH" pattern { "," pattern } ;
pattern         = node_pattern { relationship_pattern node_pattern } ;
node_pattern    = "(" [ identifier ] [ ":" label ] [ properties ] ")" ;
relationship_pattern = "-[" [ identifier ] [ ":" label ] [ depth_spec ] "]->"
                     | "<-[" [ identifier ] [ ":" label ] [ depth_spec ] "]-"
                     | "-[" [ identifier ] [ ":" label ] [ depth_spec ] "]-" ;
depth_spec      = "*" [ integer_literal [ ".." integer_literal ] ] ;
properties      = "{" property_list "}" ;
property_list   = property { "," property } ;
property        = identifier ":" value ;

(* Vector Clause - Similarity Search *)
vector_clause   = "SIMILAR" "TO" embedding [ "USING" metric ] [ "LIMIT" integer_literal ]
                | "FIND" "SIMILAR" "TO" "(" identifier ")" [ "LIMIT" integer_literal ] ;
embedding       = parameter | "[" float_list "]" ;
float_list      = float_literal { "," float_literal } ;
metric          = "COSINE" | "EUCLIDEAN" | "DOT_PRODUCT" ;

(* Rank Clause - Similarity Ranking of MATCH results *)
rank_clause     = "RANK" "BY" "SIMILARITY" "TO" embedding [ "USING" metric ]
                  [ "TOP" integer_literal ] ;

(* Where Clause - Filtering *)
where_clause    = "WHERE" predicate ;
predicate       = comparison
                | existence_check
                | string_predicate
                | predicate "AND" predicate
                | predicate "OR" predicate
                | "NOT" predicate
                | "(" predicate ")" ;
comparison      = expression comp_op expression ;
comp_op         = "=" | "<>" | "!=" | "<" | "<=" | ">" | ">=" | "IN" ;
existence_check = "EXISTS" "(" identifier "." identifier ")"
                | identifier "." identifier "IS" [ "NOT" ] "NULL" ;
string_predicate = identifier "." identifier "CONTAINS" string_literal
                 | identifier "." identifier "STARTS" "WITH" string_literal
                 | identifier "." identifier "ENDS" "WITH" string_literal ;

(* Expression *)
expression      = property_access | literal | parameter | function_call ;
property_access = identifier "." identifier ;
literal         = string_literal | integer_literal | float_literal | boolean_literal | "NULL" ;
parameter       = "$" identifier ;
function_call   = identifier "(" [ expression { "," expression } ] ")" ;

(* Return Clause - Projection *)
return_clause   = "RETURN" return_item { "," return_item }
                | "RETURN" "DISTINCT" return_item { "," return_item }
                | "RETURN" [ "DISTINCT" ] "COUNT" "(" ( "*" | identifier | property_access ) ")" ;
return_item     = expression [ "AS" identifier ] ;

(* Order Clause - Sorting *)
order_clause    = "ORDER" "BY" order_item { "," order_item } ;
order_item      = expression [ "ASC" | "DESC" ] ;

(* Skip and Limit Clauses *)
skip_clause     = "SKIP" integer_literal ;
limit_clause    = "LIMIT" integer_literal ;

(* Identifiers and Literals *)
identifier      = letter { letter | digit | "_" } ;
label           = identifier ;
string_literal  = "'" { character } "'" | '"' { character } '"' ;
integer_literal = [ "-" ] digit { digit } ;
float_literal   = [ "-" ] digit { digit } "." digit { digit } [ exponent ] ;
exponent        = ( "e" | "E" ) [ "+" | "-" ] digit { digit } ;
boolean_literal = "true" | "false" | "TRUE" | "FALSE" ;
letter          = "A" | ... | "Z" | "a" | ... | "z" ;
digit           = "0" | ... | "9" ;
```

## Query Examples

### Basic Graph Queries

```cypher
-- Find a person by name
MATCH (n:Person {name: "Alice"})
RETURN n

-- Find friends of Alice
MATCH (a:Person {name: "Alice"})-[:KNOWS]->(friend:Person)
RETURN friend

-- Multi-hop traversal (friends of friends)
MATCH (a:Person {name: "Alice"})-[:KNOWS*2]->(friend)
RETURN friend

-- Variable depth traversal (1 to 3 hops)
MATCH (a:Person {name: "Alice"})-[:KNOWS*1..3]->(connection)
RETURN DISTINCT connection
```

### Vector Search Queries

```cypher
-- Find 10 most similar nodes to an embedding
SIMILAR TO $embedding LIMIT 10

-- Find similar with specific metric
SIMILAR TO [0.1, 0.2, 0.3, ...] USING EUCLIDEAN LIMIT 10

-- Find nodes similar to another node
FIND SIMILAR TO (node_id) LIMIT 10
```

Without `USING`, `SIMILAR TO` and `RANK BY SIMILARITY` use the metric of the
vector index. When `USING` names another metric, `SIMILAR TO` is exact: it scans
and scores every node that has the vector, because an index has one metric. The
plan then shows `ExactVectorSearch` in place of `HnswSearch`, and the cost grows
with the number of nodes.

`RANK BY SIMILARITY` cannot compute a Haversine, Hamming, Tanimoto or custom
index metric. On such an index, name a metric with `USING`; without it the query
is refused with `unsupported_construct`.

### Hybrid Graph + Vector Queries

```cypher
-- Find Alice's friends ranked by similarity to Bob
MATCH (a:Person {name: "Alice"})-[:KNOWS]->(friend)
RANK BY SIMILARITY TO $bob_embedding TOP 10
RETURN friend

-- Find documents similar to a query, then get their authors
SIMILAR TO $query_embedding LIMIT 20
MATCH (doc)<-[:WROTE]-(author:Person)
RETURN author, doc

-- Find similar content within a specific category
MATCH (doc:Document)-[:IN_CATEGORY]->(cat:Category {name: "Science"})
RANK BY SIMILARITY TO $embedding TOP 10
RETURN doc
```

### Bi-Temporal Queries

```cypher
-- Point-in-time query (valid time only)
AS OF '2024-01-15T10:00:00Z'
MATCH (n:Person {name: "Alice"})
RETURN n

-- Bi-temporal query (valid time, transaction time)
AS OF '2024-01-15T10:00:00Z', '2024-01-20T00:00:00Z'
MATCH (n:Person {name: "Alice"})
RETURN n

-- Time range query
BETWEEN '2024-01-01T00:00:00Z' AND '2024-12-31T23:59:59Z'
MATCH (n:Person {name: "Alice"})
RETURN n
```

Timestamps in `AS OF` and `BETWEEN` can be:

- RFC 3339 / ISO 8601 (`'2024-01-15T10:00:00Z'`, `'...+02:00'`)
- a date (`'2024-01-15'`) or `'2024-01-15T10:00:00'`, read as UTC
- microseconds since the Unix epoch (`1705312800000000`)

An `AS OF` traversal follows each edge that is visible at the given valid time
and transaction time. This includes an edge that was deleted after that time.
To see a deleted edge, set both times before the delete. An `AS OF` with only a
valid time uses the current transaction time. Thus it does not see the edge
(Issue #3964). Cypher `AS OF VALID_TIME` and `AS OF SYSTEM_TIME` follow the same
rule: the time that is not given is the current time, for scans and traversals
alike (Issue #4003).

A `BETWEEN` query gives the union of the same query `AS OF` each valid time in
`[start, end)`, at the current transaction time (Issue #4149). This is true for
label scans, lookups by id, and patterns with relationships:

- A path matches if all its nodes and relationships are valid together at one
  instant of the range or more. An edge that ended in 2002 and an edge that
  began in 2004 do not make a path.
- A node that changed in the range gives one row for each state it had while
  the path was valid. A single hop also gives one row for each edge, and for
  each state of that edge. `RETURN DISTINCT` gives each node once.
- A lookup by id gives no row if the node is not valid in the range. `AS OF`
  reports `NodeNotFoundAtTime` for the same case.
- `OPTIONAL MATCH` gives its null row only if nothing matches in the whole
  range.

See [ADR-0079](adr/0079-between-is-the-union-of-as-of.md).

### Temporal Aggregation Windows (Issue #3363)

Bucket a matched node's **valid-time history** into fixed, non-overlapping
(tumbling) windows over an explicit `[start, end)` valid-time range and compute
per-window aggregates in a single statement — instead of issuing one `AS OF`
query per window boundary and aggregating client-side.

**Supported aggregates (v1):** `COUNT`, `SUM`, `AVG`, `MIN`, `MAX` over numeric
properties, plus `CHANGES` (version-start volatility).

**Semantics (documented, falsifiable):**

- **Boundary rule.** Windows are half-open `[b_k, b_{k+1})` with `b_0 = start`
  and each next boundary produced by advancing one granularity step; generation
  stops once a boundary reaches `end`, and the final window's end is **clamped
  to `end`**. The union of all windows equals exactly `[start, end)` — no gaps,
  no overlaps. A version whose `valid_from` equals a boundary belongs to the
  window it *starts*.
- **Value sampling rule.** For `SUM`/`AVG`/`MIN`/`MAX`/`COUNT`, the value
  attributed to a window is the entity's property value **as of the window
  start** `(valid = window_start, transaction = AS OF SYSTEM_TIME)`. One sample
  per matched entity per window; non-numeric or absent samples are skipped
  (they do not corrupt the aggregate). If the entity is not valid at the window
  start it contributes nothing to that window.
- **`COUNT`.** `COUNT(v.prop)` counts entities with a defined numeric sample at
  the window start; `COUNT(*)` counts matched entities present at the window
  start.
- **`CHANGES`.** `CHANGES(v)` / `CHANGES(*)` counts entity versions whose valid
  interval *starts within* the window. `CHANGES(v.prop)` counts only versions
  whose value for `prop` differs from the immediately-preceding version's value
  (a genuine change; re-asserting the same value is not counted).
- **Transaction-time.** `AS OF SYSTEM_TIME <ts>` (default: now) fixes the belief
  the history is read at, so later corrections never silently rewrite previously
  computed analytics.
- **Empty windows** are never dropped: they emit an explicit row with `NULL`
  value aggregates and `0` counts.
- **Timestamps** accept RFC 3339 / ISO-8601 (`'2024-01-01T00:00:00Z'`,
  `'2024-01-01'`) or microseconds since the Unix epoch.
- **Output** rows carry `window_start` and `window_end` (RFC 3339 UTC strings)
  alongside each aggregate column, so results are self-describing.

**Worked example 1 — monthly average price:**

```cypher
-- Product created at $100 (Jan 1), raised to $200 (Feb 15), to $300 (Apr 1).
MATCH (p:Product {sku: "ABC"})
WINDOW 1 month OVER VALID_TIME FROM '2024-01-01T00:00:00Z' TO '2024-05-01T00:00:00Z'
RETURN AVG(p.price) AS avg_price
```

| window_start | window_end | avg_price |
|--------------|------------|-----------|
| 2024-01-01T00:00:00.000000Z | 2024-02-01T00:00:00.000000Z | 100.0 |
| 2024-02-01T00:00:00.000000Z | 2024-03-01T00:00:00.000000Z | 100.0 |
| 2024-03-01T00:00:00.000000Z | 2024-04-01T00:00:00.000000Z | 200.0 |
| 2024-04-01T00:00:00.000000Z | 2024-05-01T00:00:00.000000Z | 300.0 |

(The Feb-15 change does not affect February, whose sample instant is Feb 1; the
Apr-1 change lands exactly on the April boundary and is sampled by that window.)
This replaces four separate `AS OF VALID_TIME '<month-start>'` round-trips with
one query.

**Worked example 2 — weekly change volatility:**

```cypher
-- How often did the price change each week?
MATCH (p:Product {sku: "ABC"})
WINDOW 1 week OVER VALID_TIME FROM '2024-01-01T00:00:00Z' TO '2024-01-29T00:00:00Z'
RETURN CHANGES(p.price) AS price_changes
```

| window_start | window_end | price_changes |
|--------------|------------|---------------|
| 2024-01-01T00:00:00.000000Z | 2024-01-08T00:00:00.000000Z | 1 |
| 2024-01-08T00:00:00.000000Z | 2024-01-15T00:00:00.000000Z | 2 |
| 2024-01-15T00:00:00.000000Z | 2024-01-22T00:00:00.000000Z | 0 |
| 2024-01-22T00:00:00.000000Z | 2024-01-29T00:00:00.000000Z | 0 |

(Week 4 re-asserts the same price, which is not a genuine change.)

**v1 limitations.** Windows a single bound **node** pattern (edge/traversal and
multi-pattern windows are rejected with a structured error); the matched entity
must currently exist for its history to be windowed; only fixed tumbling
windows (no sliding/hopping/session windows or gap-filling). Malformed specs
(backwards range, zero size, unknown unit/function, unparseable timestamp,
mismatched aggregate variable) are rejected with a structured
`invalid_params` / `unsupported_construct` error, never a panic or empty
success.

### Temporal + Vector Queries

```cypher
-- What was similar to this embedding in 2023?
AS OF '2023-06-15T00:00:00Z'
SIMILAR TO $embedding LIMIT 10

-- Track how similar documents changed over time
BETWEEN '2024-01-01' AND '2024-06-30'
MATCH (doc:Document {id: 123})
RETURN doc
```

### Complex Hybrid Queries

```cypher
-- Full hybrid: temporal + graph + vector
AS OF '2024-06-01T00:00:00Z'
MATCH (user:User {id: $user_id})-[:VIEWED]->(item:Product)
RANK BY SIMILARITY TO $recommendation_embedding TOP 20
WHERE item.price < 100
RETURN item, item.name, item.price
ORDER BY score DESC
LIMIT 10
```

### Querying Provenance (Issue #3354a)

Write-time provenance (source / confidence / reason, Issue #3224) is queryable
from an AQL `WHERE` clause through three read-only accessor functions plus a
null check. This is the AQL half of Issue #3354; the Cypher surface (#3354b) and
`RETURN`/`ORDER BY` provenance projection are tracked as follow-ups.

| Accessor | Reads | Operand type | Operators |
|----------|-------|--------------|-----------|
| `source(x)` | version's `source` | string | `=`, `<>` |
| `confidence(x)` | version's `confidence` | number `[0,1]` | `=`, `<>`, `<`, `<=`, `>`, `>=` |
| `reason(x)` | version's `reason` | string | `=`, `<>` |
| `provenance(x) IS [NOT] NULL` | whole bundle | — | — |

`x` is a bound node/relationship variable. The accessors resolve **only** in
function-call position, so a property literally named `source` (`n.source`) is
unaffected.

**Semantics (identical to the #3348 structured filter):**

- Provenance is evaluated **per-version at the query's bi-temporal coordinate**:
  under `AS OF`, the accessors read the bundle recorded on the version visible
  at that coordinate, not the latest version.
- A version with **no recorded provenance** (or a bundle missing the queried
  field) makes the accessor null, so **every comparison is false** and the row
  is excluded — matching #3348's exclude-unattributed default. Select the
  unattributed rows deliberately with `provenance(x) IS NULL`.
- `confidence` bounds are validated against `[0.0, 1.0]` (NaN rejected); an
  out-of-range literal is a structured error, never a silent empty result.
- Comparing an accessor to the wrong type (`confidence(n) = 'high'`,
  `source(n) = 5`) is a type error, never a silent empty result.
- The string accessors `source`/`reason` accept only `=`/`<>`. An **ordering
  operator** on them (`source(n) < 'x'`, `reason(n) >= 'y'`) is **rejected at
  convert time** (fail-closed), never silently accepted as a lexicographic
  comparison. `confidence` accepts the full numeric ordering set.

```cypher
-- Only facts sourced from HR with high confidence
MATCH (n:Person)
WHERE source(n) = 'hr-system' AND confidence(n) >= 0.9
RETURN n

-- Deliberately select unattributed facts
MATCH (n:Person)
WHERE provenance(n) IS NULL
RETURN n

-- AS OF + graph pattern + confidence threshold in one statement
AS OF '1704067200000000'
MATCH (n:Person)
WHERE confidence(n) >= 0.8 AND n.name = 'Alice'
RETURN n
```

> **v1 limitation.** An accessor over a node variable reads that node, like an
> ordinary property predicate. An accessor over a relationship variable
> (`confidence(r)`) reads the row's node, not the relationship. Provenance in `RETURN`/`ORDER BY` projections is a deferred
> follow-up (needs scalar-projection-into-row lowering).
>
> **Edge rows.** In the single-entity pipeline, a non-provenance property leaf
> on an **edge** row is a pass-through (it evaluates `true`); only provenance
> leaves actually filter edge rows. So a mixed predicate over an edge filters
> **only on its provenance clause** (e.g. the provenance leaf of
> `foo = 'x' AND confidence(e) >= 0.9` decides the edge; the `foo` leaf passes
> through). AQL `WHERE` runs before `RETURN`, on node rows, so this edge
> behavior is reached only where edge rows exist in the pipeline.

### Labels and Inline Properties (Issue #4116)

The label and the inline properties of a node restrict that node, whatever its
place in the pattern: `MATCH (a:Person)-[:KNOWS]->(b:Company {name: "Acme"})`.

In AQL the inline key `id` is the node id on every node. Its value is an integer
or a parameter bound to one. Any other value, or an unbound parameter, is
refused.

### Returned Variables (Issue #4001)

`RETURN` answers with the variables it names, whatever their place in the
pattern.

| `RETURN` | Row |
|----------|-----|
| `a` | the entity `a` |
| `a.x, a.y` | the entity `a` with only the properties `x` and `y` |
| `r` | the relationship `r` |
| `a, b` | one binding for each variable |
| `a, b.x`, `a.x, b.y` | one binding for each bare variable, one column for each property |

A binding or column is named by its alias, else `v` or `v.x`. A missing
property is a null column.

- `ORDER BY v.x` reads `v`, also when `RETURN` does not name `v`. Keys can be on
  different variables. The first key is the primary one.
- The rows are sorted and paged before `RETURN` drops the properties it does not
  name, so `RETURN n.name ORDER BY n.age DESC LIMIT 10` returns the names of the
  10 oldest. With `DISTINCT` too: it keeps one row for each returned entity, and
  that entity has one value for each key.
- `COUNT(v.x)` counts the non-null `x` values of `v`.
- `RANK BY SIMILARITY` ranks the returned node. When `RETURN` names several
  variables, it ranks the last node of the pattern.
- A relationship variable needs a pattern with one fixed-length hop. In a
  multi-hop or variable-length pattern it is refused with
  `unsupported_construct`.
- An undeclared variable is an error.
- A bare name in `ORDER BY` is a `RETURN` alias first, then the built-in key
  `score` or `timestamp`. In a `MATCH` query any other name is an error: to sort
  by a property, write `n.age`, not `age`. `ORDER BY n` on a whole node or
  relationship is refused. (Issue #4074)
- In a comma-separated `MATCH`, only the variables of the last pattern can be
  returned. Use Cypher for a cartesian product.

## Semantic Mapping

### Query to Internal IR Mapping

| Query Clause | IR Operation |
|--------------|--------------|
| `MATCH (n:Label)` | `QueryOp::ScanNodes { label: Some("Label") }` |
| `MATCH (n {id: X})` | `QueryOp::StartNode(NodeId)` |
| `(m:Label)` after a hop | `QueryOp::FilterLabel("Label")` |
| `(m {key: X})` after a hop | `QueryOp::Filter(Predicate::Eq { key, value: X })` |
| `(m {id: X})` after a hop | `QueryOp::Filter(Predicate::HasNodeId(NodeId))` |
| `-[:REL]->` | `QueryOp::TraverseOut { label: Some("REL"), depth: Exact(1) }` |
| `<-[:REL]-` | `QueryOp::TraverseIn { ... }` |
| `-[:REL]-` | `QueryOp::TraverseBoth { ... }` |
| `-[:A\|B]->` (Cypher only) | `QueryOp::TraverseAnyOf { direction: Outgoing, labels: ["A", "B"], ... }` |
| `-[:REL*N]-` | `QueryOp::TraverseOut { ..., depth: Exact(N) }` |
| `-[:REL*M..N]-` | `QueryOp::TraverseOut { ..., depth: Range { min: M, max: N } }` |
| `SIMILAR TO $emb LIMIT K` | `QueryOp::VectorSearch { ..., k: K }` |
| `RANK BY SIMILARITY` | `QueryOp::RankBySimilarity { ... }` |
| `AS OF T1, T2` | `QueryOp::AsOf { valid_time: T1, transaction_time: T2 }` |
| `BETWEEN T1 AND T2` | `QueryOp::Between { time_range: ... }` |
| `WINDOW N unit OVER VALID_TIME FROM T1 TO T2 ... RETURN aggs` | `QueryOp::TemporalWindowAggregate(TemporalWindowSpec { ... })` |
| `ALIGN EVENTS DRIVER v OVER VALID_TIME FROM T1 TO T2 ... RETURN items` | `QueryOp::TemporalAlign(TemporalAlignSpec { ... })` |
| `ALIGN OVERLAP OVER VALID_TIME FROM T1 TO T2 ... RETURN items` | `QueryOp::TemporalAlign(TemporalAlignSpec { ... })` |
| `WHERE pred` | `QueryOp::Filter(Predicate)` |
| `LIMIT N` | `QueryOp::Limit(N)` |
| `SKIP N` | `QueryOp::Skip(N)` |
| `RETURN DISTINCT` | `QueryOp::Distinct` |
| `RETURN COUNT(*)`, `RETURN COUNT(n)` | `QueryOp::Count` (one row, column `count`) |
| `RETURN COUNT(n.key)` | `QueryOp::Aggregate` counting non-null `key` values (column `count`) |
| `RETURN b`, `b` the last node | no operation: the row's entity is `b` |
| `RETURN b.x`, `b` the last node | `QueryOp::Project(vec!["x"])`, after `Sort`, `Skip` and `Limit` |
| `RETURN` or `ORDER BY` on another variable | `QueryOp::Variables(...)` (see [Returned Variables](#returned-variables-issue-4001)) |

A single hop gives one row per matching edge. Parallel edges give one row each
and a self-loop gives one row, whether or not the query names the edge. The
single hops of one pattern never cross the same edge twice. Each SQL `MATCH` is a
clause of its own, so it can cross an edge that an earlier `MATCH` crossed. A hop with a depth
range gives each reachable node once, at its shortest distance. A minimum of 0
(`*0..3`) includes the start node.

### Predicate Mapping

| Query Predicate | IR Predicate |
|-----------------|--------------|
| `n.prop = value` | `Predicate::Eq { key, value }` |
| `n.prop <> value` | `Predicate::Ne { key, value }` |
| `n.prop > value` | `Predicate::Gt { key, value }` |
| `n.prop >= value` | `Predicate::Gte { key, value }` |
| `n.prop < value` | `Predicate::Lt { key, value }` |
| `n.prop <= value` | `Predicate::Lte { key, value }` |
| `n.prop IN [...]` | `Predicate::In { key, values }` |
| `n.prop CONTAINS str` | `Predicate::Contains { key, substring }` |
| `n.prop STARTS WITH str` | `Predicate::StartsWith { key, prefix }` |
| `n.prop ENDS WITH str` | `Predicate::EndsWith { key, suffix }` |
| `EXISTS(n.prop)` | `Predicate::Exists(key)` |
| `n.prop IS NULL` | `Or[NotExists(key), Eq { key, Null }]` |
| `n.prop IS NOT NULL` | `And[Exists(key), Ne { key, Null }]` |
| `p1 AND p2` | `Predicate::And(vec![p1, p2])` |
| `p1 OR p2` | `Predicate::Or(vec![p1, p2])` |
| `NOT p` | `Predicate::Not(Box::new(p))` |

`WHERE` uses openCypher three-valued logic in AQL, single-pattern Cypher and
SQL alike. A missing or null property is null, so every comparison on it
(`=`, `<>`, `<`, `IN`, `CONTAINS`, ...) is null, and so is a range comparison
between values with no order (a string against a number). `NOT null` is null,
`false AND null` is false, and `true OR null` is true. A row is kept only
when the whole predicate is true. To match rows where a property is missing,
use `IS NULL`.

**Numbers.** An integer and a float compare by exact value in `=`, `<>`, `IN`
and the range operators: a stored `30.0` matches `n.x = 30`. Above 2^53 an
integer does not equal the float that it would round to (Issue #4068).
`find_nodes_by_property` and `list_nodes` are type-strict: they do not match
`30.0` for `30`.

**Order of mixed values.** `ORDER BY`, `min` and `max` use one openCypher order
in AQL, SQL and Cypher. Ascending: lists, vectors, byte arrays, strings,
booleans, numbers (`NaN` last), null (Issue #4075).

**Indexes.** A [property index](guides/property-indexes.md) answers `=`, ranges,
`STARTS WITH` and `ORDER BY ... LIMIT` on current state. It changes how much a
query reads, never the rows.

**Which node a condition reads.** AQL splits `WHERE` on `AND` and evaluates
each condition at the node it names. In
`MATCH (n:Person)-[r:KNOWS]->(f:Person) WHERE n.age = 10 AND f.age = 20`, the
`n` condition is a `Filter` before the traversal and the `f` condition is a
`Filter` after it. This works at each node of a longer pattern. A condition on
`r` runs on the row of its target node, so it can be mixed with `f` in one
`OR`. One condition that names two nodes of the pattern
(`n.age = 10 OR f.age = 20`, or `NOT (n.age = 10 AND f.age = 20)`) is an error,
and so is a condition on a variable of an earlier comma-separated pattern. Cypher
evaluates such conditions.

## Parser Architecture

The parser consists of three main components:

### 1. Lexer (`src/query/lexer.rs`)

Tokenizes input into a stream of tokens:

```rust
pub enum Token {
    // Keywords
    Match, Where, Return, Order, By, Limit, Skip,
    As, Of, Between, And, Or, Not, In, Is, Null,
    Similar, To, Using, Find, Rank, Similarity, Top,
    Distinct, Count, Asc, Desc, True, False,
    Exists, Contains, Starts, Ends, With,
    Cosine, Euclidean, DotProduct,

    // Punctuation
    LeftParen, RightParen,
    LeftBracket, RightBracket,
    LeftBrace, RightBrace,
    Colon, Comma, Dot, Star, Arrow, LeftArrow, Dash,

    // Operators
    Eq, Ne, Lt, Le, Gt, Ge,

    // Literals
    Identifier(String),
    StringLiteral(String),
    IntegerLiteral(i64),
    FloatLiteral(f64),
    Parameter(String),

    // End
    Eof,
}
```

### 2. AST (`src/query/ast.rs`)

Abstract Syntax Tree representing parsed queries:

```rust
pub struct QueryAst {
    pub temporal: Option<TemporalClause>,
    pub source: SourceClause,
    pub rank: Option<RankClause>,
    pub where_clause: Option<WhereClause>,  // Single optional WHERE clause
    pub return_clause: Option<ReturnClause>,
    pub order: Option<OrderClause>,
    pub skip: Option<usize>,
    pub limit: Option<usize>,
}

pub enum SourceClause {
    Match(Vec<Pattern>),
    VectorSearch { embedding: EmbeddingRef, metric: Option<DistanceMetric>, limit: usize },
    FindSimilar { node_ref: NodeRef, limit: usize },
}
```

### 3. Parser (`src/query/parser.rs`)

Recursive descent parser that produces AST from tokens:

```rust
pub struct Parser {
    tokens: Vec<Token>,
    position: usize,
}

impl Parser {
    pub fn parse(input: &str) -> Result<QueryAst, ParseError>;
}
```

## Error Handling

The parser provides descriptive error messages:

```rust
pub enum ParseError {
    UnexpectedToken { expected: String, found: Token, position: usize },
    UnexpectedEof { expected: String },
    InvalidNumber { value: String, position: usize },
    InvalidEmbedding { reason: String, position: usize },
    InvalidPattern { reason: String, position: usize },
    UnknownKeyword { keyword: String, position: usize },
}
```

Example error messages:

```
Error: Unexpected token at position 15
  Expected: RETURN or LIMIT clause
  Found: 'UNKNOWN'

  MATCH (n:Person) UNKNOWN ...
                   ^^^^^^^
```

## SQL

SQL:2011 temporal syntax, `MATCH` and vector search in SQL are available with
the `sql` feature. See [SQL Queries](guides/sql-queries.md).

## Future Extensions

### Path Patterns

Support for complex path expressions:

```cypher
-- Named paths
MATCH path = (a)-[:KNOWS*]-(b)
RETURN path

-- Path predicates
MATCH (a)-[path:KNOWS*]-(b)
WHERE length(path) > 3
RETURN a, b
```

### Graph Algorithms

Built-in support for common graph algorithms:

```cypher
-- Shortest path
MATCH shortestPath((a:Person)-[:KNOWS*]-(b:Person))
WHERE a.name = 'Alice' AND b.name = 'Bob'
RETURN path

-- PageRank
CALL pageRank('Person', 'KNOWS')
YIELD node, score
RETURN node.name, score
ORDER BY score DESC
LIMIT 10
```

## References

- [openCypher Specification](https://opencypher.org/)
- [AQL Standard (ISO/IEC 39075)](https://www.gqlstandards.org/)
- [SQL:2011 Temporal Features](https://en.wikipedia.org/wiki/SQL:2011)
- [XTDB Bi-temporality](https://v1-docs.xtdb.com/concepts/bitemporality/)
