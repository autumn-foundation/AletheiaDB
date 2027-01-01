# Ledger: a search in a small namespace reads the whole vector index

Harness: `examples/ledger_scoped_search_workload.rs`. Fixture: `LEDGER_NODES`
nodes in `default` (60% `Message`, 25% `Fact`, 10% `Person`, 4% `Project`, 1%
`Policy`) and 20 agents with a private namespace each. The first agent has
`LEDGER_NODES / 10` memories, then the sizes fall to 3. The embeddings have 128
dimensions around 12 topic centers, and every 9th node has none. After the load
come skewed updates (`n * u^3`): new embeddings, embeddings set to `null`, late
first embeddings, deleted and retracted nodes. All embeddings are in one cosine
index with the default HNSW config (`ef_search` 64).

One session belongs to one agent, top 10 each:

| # | Question |
|---|---|
| q0 | MCP `find_similar` in the namespace of the agent |
| q1 | `find_similar_in_scoped` (Rust API) from a memory of the agent |
| q2 | MCP `find_similar` in the agent's namespace and `default` |
| q3 | MCP `find_similar` without a namespace (`default`) |
| q4 | MCP `hybrid_query` with `filter_label: "Policy"` (rare) |
| q5 | MCP `hybrid_query` with `filter_label: "Message"` (common) |

20 sessions, one for each agent. These calls have no query plan, so there is no
`explain()`. The plan is the choice between a wider index search and a score for
each node of the scope.

## Baseline (trunk `6190d91`)

### Instructions (callgrind, `--toggle-collect='*run_queries*'`, one core)

| Nodes | vectors | sessions | index searches for 120 questions |
|---:|---:|---:|---:|
| 2,000 | 2,172 | 558,927,180 | 632 |
| 5,000 | 5,437 | 1,148,183,733 | 662 |
| 20,000 | 21,660 | 2,371,511,580 | 674 |

### Profile, by question

| | 2,000 | 5,000 | 20,000 |
|---|---:|---:|---:|
| q0 one agent | 33.6% | 34.5% | 42.8% |
| q1 one agent, from a memory | 31.0% | 42.1% | 41.0% |
| q4 rare label | 28.2% | 18.1% | 11.9% |
| q2, q3, q5 (large scopes) | 7.2% | 5.2% | 4.2% |
| usearch search, of the total | 80.2% | 84.3% | 90.2% |

At 5,000 nodes a question in the namespace of one agent costs 20 to 24 million
instructions. The same question in `default` costs 0.9 million.

### Mechanism

`HnswIndex::search_with_filter` asks the index for the `k` nearest nodes, drops
the ones outside the scope, and starts again with twice as many until `k` are
left. In a scope of 40 nodes among 5,437, the 10th hit is on average the 1,400th
node of the full ranking, so the search asks for 10, 20, 40, ... 2,560 nodes. An
agent with fewer than `k` memories never has enough: each of its questions reads
the whole index. The provenance filter asks for 1,001 hits, so with it every
namespace under 1,001 nodes does the same.

The cost grows with the store, and not with the namespace.

### Quality reference

`LEDGER_MODE=recall` compares 1,162 searches or more (each agent, two unions,
`default`, each label, `k` of 1, 10 and 50, and searches from a memory) with a
scan of the harness's own copy of the vectors. "Wrong" is a hit outside the
scope or with the score of another vector. "Short" is an answer with fewer hits
than the scope allows.

| Nodes | agents | from a memory | `Policy` | short | wrong |
|---:|---:|---:|---:|---:|---:|
| 2,000 | 0.9998 | 0.9980 | 1.0000 | 0 | 0 |
| 5,000 | 0.9990 | 1.0000 | 1.0000 | 0 | 0 |
| 20,000 | 0.9975 | 0.9980 | 0.9986 | 0 | 0 |

`tests/integration/scoped_similarity.rs` is a proptest: a search in a scope (six
unions of three namespaces, with and without a label, from a vector and from a
node, three metrics, one quantized index) gives nodes of the scope with their own
scores, and hits at least as good as those of the full ranking. It passes on the
baseline.

## Change

The database knows the members of a namespace and the nodes with a label, and it
knows their number without a scan. So before each index search,
`HnswIndex::search_among` compares two costs:

- the next search reads `max(candidates, ef_search)` nodes;
- a score for each node of the scope reads the nodes of the scope.

When the scope is not larger, the search scores its nodes
(`src/index/vector/hnsw/members.rs`). It reads the vectors from the index, so an
embedding that the index does not hold is not a hit, as before. A scope that is
larger than the first search still starts in the index, and changes to scores
when the search has widened to the size of the scope. The work is thus bounded by
the size of the scope.

A scope of more than half of the index always uses the search, which finds enough
hits at once. A quantized index, a custom metric, and the Haversine, Hamming and
Tanimoto metrics use the search too, because only the index computes those
scores.

`find_similar_scoped`, `find_similar_in_scoped`, their two `by_embedding` forms
and the MCP `find_similar` and `hybrid_query` tools use it. A caller of
`find_similar_with_predicate` gives a closure and no list, so nothing changes
there.

### Why one node costs one node

| Dimensions | a search, for each node of `ef_search` | a score |
|---:|---:|---:|
| 128 | 3,200 | 2,400 |
| 768 | 10,200 | 9,300 |

To return one node, a search scores several neighbours with SIMD code and keeps
two heaps. A score uses `index_score`, which is scalar, plus the read of the
vector and the sort.

## After

### Instructions (callgrind, same harness and fixture)

| Nodes | before | after | delta | index searches |
|---:|---:|---:|---:|---:|
| 2,000 | 558,927,180 | 52,061,049 | -90.7% | 632 → 139 |
| 5,000 | 1,148,183,733 | 77,456,435 | -93.3% | 662 → 148 |
| 20,000 | 2,371,511,580 | 229,693,473 | -90.3% | 674 → 304 |

By question:

| | 2,000 | 5,000 | 20,000 |
|---|---:|---:|---:|
| q0 one agent | -96.9% | -97.1% | -96.2% |
| q1 one agent, from a memory | -98.6% | -98.5% | -97.0% |
| q4 rare label | -96.4% | -96.5% | -71.4% |
| q2 agent and `default` | -5.1% | -14.5% | -18.1% |
| q3 `default` | -5.5% | -15.2% | -20.4% |
| q5 common label | -6.0% | -15.7% | -19.1% |

q2, q3 and q5 run the same code as before. A likely reason for their gain is in
usearch: a search for thousands of nodes grows its buffers, and each later search
clears them. This was not examined further.

At 20,000 nodes `Policy` has about 200 nodes, so q4 searches the index five times
before the scores are cheaper.

### Where it gains nothing

`LEDGER_ONLY=6`, one namespace of a chosen size:

| Store, scope, `k` | before | after |
|---|---:|---:|
| 2,000 nodes, scope of 400 | 25,859,447 | 25,949,110 (+0.3%) |
| 200 nodes, scope of 64 | 18,290,452 | 7,908,775 (-56.8%) |
| the same, 768 dimensions | 47,066,682 | 18,216,123 (-61.3%) |
| 60 nodes, scope of 64, `k` 1, 768 dimensions | 19,717,478 | 15,454,118 (-21.6%) |

### Equivalence

Scores are exact, so the hits change only where the HNSW missed one:

| Nodes | agents | from a memory | `Policy` | short | wrong |
|---:|---:|---:|---:|---:|---:|
| 2,000 | 0.9998 → 1.0000 | 0.9980 → 1.0000 | 1.0000 | 0 | 0 |
| 5,000 | 0.9990 → 1.0000 | 1.0000 | 1.0000 | 0 | 0 |
| 20,000 | 0.9975 → 0.9989 | 0.9980 → 1.0000 | 0.9986 → 1.0000 | 0 | 0 |

No row of the table that `recall` prints went down at any size. The scores differ
from the harness's own by at most 7.2e-7 (1.8e-7 to 2.4e-7 before).

- The proptest `scoped_similarity` passes before and after, with 1,500 cases. Its
  first version took the full HNSW ranking as the truth. CI found a store where
  that ranking has lost a node after updates and deletes: the old search gives 4
  hits, and the scores give all 5. The test now computes the scores itself.
- Unit tests in `src/index/vector/hnsw/members/tests.rs` and
  `src/storage/current/scoped_search/tests.rs`: the switch point, the change in
  the middle of a search, removed nodes, nodes without a vector, equal scores,
  scope and label together, and a filter that tries to search.

## What is left

- A search still widens by doubling. The size of the scope gives a good first
  guess (`k * nodes / members`), which would skip the lost searches of q4 at
  20,000 nodes. The first three searches for `k` 10 read the same 64 nodes.
- `index_score` is scalar. A SIMD kernel would move the switch point up.
- `find_similar_with_label` reads a limited number of candidates and can return
  fewer than `k` nodes for a rare label. That did not change.
