# Ledger: a multi-variable Cypher `MATCH` scans every node for its first variable

Harness: `examples/ledger_cypher_multivar_workload.rs` (`--features cypher`).
Fixture: three labels (`Person` 85%, `Company` 10%, `Doc` 5%), every node
with an `email`; unique `email` and `name`; `city` skewed over 20 values with
30% never set and every 13th node later storing an explicit `null`; `status`
over 5 values; `verified` a bool; `age` an int, stored as a `Float` on every
41st node; every 50th node has 60 versions, the rest 1 to 8; every 17th node
with 4+ versions changes its email in version 4; every 97th node deleted and
every 89th retracted; every 11th node in a second namespace (`agent_a`);
power-law `KNOWS` edges (hubs at low ids, about 4 out-edges per node) plus a
self-loop on every 29th node. Equality indexes on `(Person, email)` and
`(Person, city)`.

Statements, through `AletheiaDB::execute_cypher`. Each returns two
variables, so `needs_multi_binding` routes it to the multi-pattern evaluator
(`src/cypher/multi_pattern.rs`), which has no planner and no `EXPLAIN`:

| # | Statement |
|---|---|
| q0 | `MATCH (a:Person {email: '<e>'})-[:KNOWS]->(b:Person) RETURN a.name, b.name` |
| q1 | `MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.email = '<e>' RETURN a.name, b.name ORDER BY b.name` |
| q2 | `MATCH (a:Person)-[:KNOWS]->(b) WHERE a.city = '<c>' AND b.age > 40 RETURN a.name, b.name ORDER BY a.name, b.name LIMIT 20` |
| q3 | `MATCH (a:Person {email: '<e>'}), (b:Person {email: '<e2>'}) RETURN a.name, b.name` |
| q4 | `MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.age = <k> RETURN a.name, b.name ORDER BY a.name, b.name LIMIT 10` (control: an `Int` equality, which the index cannot answer because `=` also matches a stored `Float`) |

`run` executes 20 iterations of the five statements inside `run_queries`.
`verify` checks q0, q1 and q3 against a Rust oracle (live `Person` nodes by
email, their live outgoing `KNOWS` targets, each edge once): 216 statements,
392 oracle pairs, 0 mismatches at 5,000 nodes (222 / 397 / 0 at 1,000).
`dump` hashes the full rows, in order, of 32 workload and edge-case
statements at 45 probes.

## Baseline (trunk `f639046`)

The same lookup with one returned variable,
`MATCH (a:Person {email: '<e>'}) RETURN a`, goes through the planner and gets
`PropertyScan [label=Person, key=email]`: one index probe. Returning a second
variable sends it to the multi-pattern evaluator, whose `match_env` builds the
first variable's candidates with `scan_node_candidates`: every node in
current storage is visited, its labels and inline properties checked (an
interner lookup and a fresh `Arc<str>` for the literal per node), and the
pushed `WHERE` conjuncts run on every node of the label. The index is never
consulted.

### Instructions (callgrind, `--toggle-collect='*run_queries*'`, 20 iterations)

| Nodes | total | q0 | q1 | q2 | q3 | q4 |
|---:|---:|---:|---:|---:|---:|---:|
| 1,000 | 119,350,838 | 15,092,004 | 16,978,391 | 41,238,864 | 28,562,961 | 17,233,334 |
| 5,000 | 587,514,805 | 68,918,114 | 84,211,977 | 206,522,338 | 136,951,549 | 86,054,383 |
| 20,000 | 2,274,591,041 | 269,506,493 | 304,015,904 | 841,080,301 | 539,837,492 | 327,528,765 |

Every statement grows linearly with the node count, though q0, q1 and q3
return the same 1 to 5 rows at every size: the cost is the scan, not the
answer.

Profile at 5,000 nodes (inclusive): `MultiEval::match_env` 91.4%;
`extend_from` (the hop, the part that does the answer's work) 15.6%;
`eval_predicate` 26.1% (the pushed conjunct on every `Person`); the
interner's `DashMap::get` 10.9% and `cypher_value_to_property` 9.0% (the
inline `{email: ...}` check on every node); `drop_glue::<PropertyValue>`
10.3%.

### Equivalence digests (`LEDGER_MODE=dump`)

Adjacency order is not stable from run to run, so `dump` sorts the rows of a
statement without `ORDER BY` before hashing (the first baseline commit hashed
them unsorted and printed a different digest each run). Every `ORDER BY` in
the set ends with a tiebreaker, or tied rows render the same line.

| Nodes | statements | rows | digest |
|---:|---:|---:|---|
| 1,000 | 1,440 | 76,919 | `908cb2ddbe55041c` |
| 5,000 | 1,440 | 413,917 | `732a53f41ad44be4` |
| 20,000 | 1,440 | 1,282,302 | `dfcc47b2580295b6` |

`verify` at 20,000 nodes: 216 statements, 413 oracle pairs, 0 mismatches.

In q0 at 5,000 nodes, `extend_from` (the hop that builds the 3 answer rows)
is 0.25% of the statement's instructions; the other 99.7% is the first-node
scan.

## Change: answer the first node from the index

`MultiEval::first_node_candidates` replaces the scan for a pattern's first
node when `MultiEval::index_anchors` finds an equality the index can answer
exactly: the node element has `label`, `(label, key)` has an equality index,
and the value is a string or a bool, from an inline property or from a pushed
`WHERE` conjunct `var.key = value` (either side, literal or bound parameter)
that reads only that variable. With several anchors, the smallest bucket
wins. Each node of the bucket still goes through the element check (all
labels, all inline properties) and the pushed conjuncts, then the memo is
sorted by id as before, so the candidate list is the same list.

Not anchors: numbers (`=` coerces `Int` and `Float`; the index holds no
`Float`, so the `Int` bucket misses a stored `1.0`), `null`, a conjunct that
reads another variable, `OR`/`NOT`, and any conjunct when pushdown is off
(a fallible conjunct: the full predicate then runs on every candidate, and a
smaller set could hide its error). No index is added; this uses the
`(Person, email)` and `(Person, city)` indexes the fixture already enables,
so there is no new write cost.

## After

### Instructions (same harness, same command)

| Nodes | total | q0 | q1 | q2 | q3 | q4 (control) |
|---:|---:|---:|---:|---:|---:|---:|
| 1,000 | 48,231,228 (-59.6%) | 1,380,888 (-90.9%) | 1,678,698 (-90.1%) | 26,890,337 (-34.8%) | 1,188,320 (-95.8%) | 17,308,721 (+0.4%) |
| 5,000 | 222,873,229 (-62.1%) | 1,385,480 (-98.0%) | 1,770,794 (-97.9%) | 129,855,031 (-37.1%) | 1,158,046 (-99.2%) | 86,973,830 (+1.1%) |
| 20,000 | 891,294,439 (-60.8%) | 1,504,685 (-99.4%) | 1,809,308 (-99.4%) | 544,592,055 (-35.3%) | 1,302,487 (-99.8%) | 328,822,854 (+0.4%) |

q0, q1 and q3 no longer grow with the node count (69K to 90K instructions
per call at every size). q2's anchor is `city`, a bucket of several hundred
nodes at 20,000, so it keeps the hop work and loses only the scan. q4's
`Int` equality is not an anchor and stays within callgrind noise.

Profile at 5,000 nodes (inclusive): `match_env` 77.6%, of which
`extend_from` 40.5% (the hops of q2 and q4), `eval_predicate` 23.5%,
`order_rows` 13.4%.

### Equivalence

- `dump` digests are identical to the baseline at all three sizes
  (`908cb2ddbe55041c`, `732a53f41ad44be4`, `dfcc47b2580295b6`): 1,440
  statements each, including deleted, retracted, re-emailed (old and new
  address) and namespaced nodes, self-loops, two labels, unknown labels and
  values, `Int`/`Float`/bool/null literals on indexed keys, `OR`, `NOT`, a
  repeated variable, two comma patterns, `DISTINCT`, `ORDER BY` with
  tiebreakers, `SKIP` and `LIMIT`.
- `verify`: 0 mismatches against the Rust oracle at 1,000, 5,000 and 20,000
  nodes.
- `indexed_first_node_matches_the_scan` (proptest, in
  `src/cypher/multi_pattern/tests.rs`): a generated history of creates,
  updates (to every value type, and to null), deletes and edges, run with and
  without the `(P, k)` index, must give the same rows for 7 statements and 9
  literals (`'s0'`, `'s1'`, `'1'`, `1`, `1.0`, `true`, `false`, `null`, `0`).
  Passed 1,000 cases. With `Int` allowed as an anchor it fails at once
  (`MATCH (a:P {k: 1}), (b:Q) ...` misses the node storing `1.0`).

## Reproduce

```text
cargo build --profile bench --features cypher --example ledger_cypher_multivar_workload
for n in 1000 5000 20000; do
  LEDGER_NODES=$n LEDGER_MODE=dump   target/release/examples/ledger_cypher_multivar_workload
  LEDGER_NODES=$n LEDGER_MODE=verify target/release/examples/ledger_cypher_multivar_workload
  LEDGER_NODES=$n valgrind --tool=callgrind --toggle-collect='*run_queries*' \
    --callgrind-out-file=/tmp/ledger_$n.cg target/release/examples/ledger_cypher_multivar_workload
done
# one statement: LEDGER_ONLY=0..4
```
