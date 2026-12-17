# Ledger: a multi-variable Cypher `MATCH` clones its binding for every edge

Harness: `examples/ledger_cypher_multivar_workload.rs` (`--features cypher`),
the fixture described in
[cypher-multivar-anchor.md](cypher-multivar-anchor.md): three labels, unique
`email` and `name`, skewed `city` with nulls, `age` an int (a float on every
41st node), 1 to 60 versions per node, deletions, retractions, a second
namespace, power-law `KNOWS` edges (hubs at low ids, about 4 out-edges per
node) and self-loops. Equality indexes on `(Person, email)` and
`(Person, city)`.

This run profiles the statements whose cost is the edge walk, not the first
node. The harness gains a sixth statement, q5, a friend-of-a-friend read:

| # | Statement |
|---|---|
| q2 | `MATCH (a:Person)-[:KNOWS]->(b) WHERE a.city = '<c>' AND b.age > 40 RETURN a.name, b.name ORDER BY a.name, b.name LIMIT 20` |
| q4 | `MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.age = <k> RETURN a.name, b.name ORDER BY a.name, b.name LIMIT 10` |
| q5 | `MATCH (a:Person)-[:KNOWS]->(b)-[:KNOWS]->(c) WHERE a.city = '<c>' AND c.age > 40 RETURN a.name, c.name ORDER BY a.name, c.name LIMIT 20` |

q0, q1 and q3 are index lookups that return 1 to 5 rows (see the anchor
report); they are in the totals and do not change.

q5 was added after the first measurement of the change below, which used
the five statements of the anchor run (q0 to q4). That measurement is kept
in "First measurement (five statements)" so the numbers without q5 are on
record.

## Mechanism

`MultiEval::extend_from` (`src/cypher/multi_pattern.rs`) walks a pattern's
relationships depth-first. For **every** adjacent edge it cloned the whole
binding so far (`binding.vars.clone()`: each bound variable name and each
bound node with its properties, at exact capacity), pushed the far node and
the relationship into the clone (a reallocation, because the clone had no
spare capacity), then ran the pushed `WHERE` conjuncts. It also cloned the
branch's `used_edges` set. An edge that the pushed `WHERE` then dropped
(`b.age > 40` drops about 73% of q2's edges) paid for the clone and for
dropping it. In a two-hop pattern the second hop clones `a` and `b` again for
every edge of `b`.

## Baseline (trunk `5a8d7fb`)

### Instructions (callgrind, `--toggle-collect='*run_queries*'`, 20 iterations)

| Nodes | total | q2 | q4 | q5 |
|---:|---:|---:|---:|---:|
| 1,000 | 155,119,111 | 26,415,626 | 17,267,674 | 107,792,521 |
| 5,000 | 805,797,448 | 130,179,934 | 90,138,959 | 579,946,458 |
| 20,000 | 3,375,581,826 | 549,060,461 | 326,608,449 | 2,486,436,612 |

q5 is 69% to 74% of the workload and q2 16% to 17%.

Profile of q5 at 5,000 nodes (inclusive): `extend_from` 70.9%;
inside it the per-edge clone: `RawVec::grow_one` (the push into the
exact-capacity clone) 12.5%, `Vec::clone` of the binding 9.3%, dropping the
clones 5.8%. `order_rows` 18.6% (the full sort before `LIMIT 20`), `passes`
(the pushed `c.age > 40`) 12.3%.

Profile of q2 at 5,000 nodes (inclusive, 25,832 edges walked, 6,942 kept):
`extend_from` 62.1%, of which `grow_one` 11.9%, the binding clone 5.2%,
dropping it 5.0%; `order_rows` 18.0%, `passes` 13.9%.

### Allocations (DHAT, 5,000 nodes)

Query allocations are the whole run minus a run with
`LEDGER_QUERY_ITERS=0` (setup varies by about 4,000 blocks between runs).

| | blocks | bytes |
|---|---:|---:|
| whole run | 2,305,583 | 449,319,417 |
| setup only | 1,321,284 | 268,000,058 |
| queries | about 984,300 | about 181.3 MB |

### Equivalence digests (`LEDGER_MODE=dump`, six statements)

Adding q5 to `statements` adds it to the dump, so the digests differ from
the anchor report's.

| Nodes | statements | rows | digest |
|---:|---:|---:|---|
| 1,000 | 1,485 | 77,819 | `01c13aa214352301` |
| 5,000 | 1,485 | 414,817 | `957d31af80416218` |
| 20,000 | 1,485 | 1,283,202 | `146996060d9aa38a` |

`verify`: 0 mismatches at 1,000, 5,000 and 20,000 nodes.

## Change: share one binding across the edge walk

`extend_from` keeps its signature and now hands a borrowed binding to
`extend_edges`. For each edge, `extend_edges` pushes the far node and the
relationship onto the shared binding, runs the pushed conjuncts, inserts the
edge id into `used_edges`, recurses through `extend_into`, then truncates the
binding back to where the step started and removes the edge id. The edge is
new on the branch (checked first), so the removal restores the set exactly.
A completed row is built only at the last step: it clones the shared prefix
and moves the step's own far node and relationship in. Every early `continue`
after a push truncates first; an error truncates and then returns it, as
before.

The branches, their order, the ticks of the deadline and binding-cap checks,
and the rows are the same; only edges that do not complete a row stop costing
a clone. No index, no format change, no new lock.

## After

### Instructions (same harness, same command)

| Nodes | total | q2 | q4 | q5 |
|---:|---:|---:|---:|---:|
| 1,000 | 126,527,676 (-18.4%) | 22,671,305 (-14.2%) | 16,880,619 (-2.2%) | 82,311,717 (-23.6%) |
| 5,000 | 646,490,102 (-19.8%) | 108,619,571 (-16.6%) | 86,034,245 (-4.6%) | 449,619,507 (-22.5%) |
| 20,000 | 2,739,565,770 (-18.8%) | 456,941,085 (-16.8%) | 318,286,934 (-2.5%) | 1,920,850,314 (-22.7%) |

q0, q1 and q3 are index lookups that walk a handful of edges: they move by
-7.1% to +2.3% (q0 at 20,000 nodes 1,492,013 to 1,386,592; q1 at 20,000
1,724,689 to 1,765,066), about 100K instructions either way. q4's `a.age = k` keeps few first nodes and most of their
edges, so it has little to gain.

Profile of q5 at 5,000 nodes after (inclusive): `extend_edges` 61.8%,
`order_rows` 24.1% (now the largest single cost: a full stable sort of every
row before `LIMIT 20`), `passes` 15.9%.

### Allocations (DHAT, 5,000 nodes)

| | blocks | bytes |
|---|---:|---:|
| whole run | 1,882,406 | 369,812,494 |
| setup only | 1,325,545 | 272,237,358 |
| queries | about 556,900 (-43%) | about 97.6 MB (-46%) |

### First measurement (five statements)

Before q5 was added, the same change measured on q0 to q4 alone (baseline
binary and after binary from the same commits):

| Nodes | total before | total after | q2 before | q2 after |
|---:|---:|---:|---:|---:|
| 1,000 | 47,820,882 | 43,107,203 (-9.9%) | 26,705,375 | 22,643,880 (-15.2%) |
| 5,000 | 215,917,389 | 195,209,732 (-9.6%) | 130,065,774 | 109,181,900 (-16.1%) |
| 20,000 | 894,453,531 | 780,654,848 (-12.7%) | 551,772,868 | 460,084,340 (-16.6%) |

On q2, a one-hop statement, the change does not reach a 20% cut: each
completed row still clones `a`, and the sort is untouched. The clone cost
grows with pattern depth (each hop clones every variable bound before it),
which is why a two-hop statement was added to measure it.

### Equivalence

- `dump` digests are identical before and after at all three sizes
  (`01c13aa214352301`, `957d31af80416218`, `146996060d9aa38a`, six
  statements), and also for the five-statement set of the anchor report
  (`908cb2ddbe55041c`, `732a53f41ad44be4`, `dfcc47b2580295b6`). The set
  covers deleted, retracted, re-emailed and namespaced nodes, self-loops,
  repeated variables, two comma patterns, two labels, null and mixed
  numeric literals, `OR`, `NOT`, `DISTINCT`, `ORDER BY` with tiebreakers,
  `SKIP` and `LIMIT`.
- `verify`: 0 mismatches against the Rust oracle at 1,000, 5,000 and 20,000
  nodes.
- `shared_binding_walk_matches_a_trail_oracle` (proptest, 256 cases, in
  `src/cypher/multi_pattern/tests.rs`) checks four statements against trails
  enumerated from the edge list: two hops with a pushed conjunct on the last
  node, a trail back to its start (a bound far variable), named relationships
  with a comma pattern, and a relationship variable repeated across patterns.
  It passes on trunk and after the change. Removing the
  `used_edges.remove` or the final `truncate` makes it fail at once.
- The existing multi-pattern tests (deadline, binding cap, late projection,
  first-node anchors) and the Cypher compatibility suite pass unchanged.

## Reproduce

```text
cargo build --profile bench --features cypher --example ledger_cypher_multivar_workload
for n in 1000 5000 20000; do
  LEDGER_NODES=$n LEDGER_MODE=dump   target/release/examples/ledger_cypher_multivar_workload
  LEDGER_NODES=$n LEDGER_MODE=verify target/release/examples/ledger_cypher_multivar_workload
  for q in 2 4 5; do
    LEDGER_ONLY=$q LEDGER_NODES=$n valgrind --tool=callgrind --toggle-collect='*run_queries*' \
      --callgrind-out-file=/tmp/ledger_${n}_q$q.cg target/release/examples/ledger_cypher_multivar_workload
  done
done
LEDGER_NODES=5000 valgrind --tool=dhat target/release/examples/ledger_cypher_multivar_workload
LEDGER_NODES=5000 LEDGER_QUERY_ITERS=0 valgrind --tool=dhat target/release/examples/ledger_cypher_multivar_workload
```
