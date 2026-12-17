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
