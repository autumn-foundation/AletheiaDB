# AletheiaDB Python SDK

Native Python bindings for [AletheiaDB](https://github.com/autumn-foundation/AletheiaDB) — a high-performance **bi-temporal graph database** built in Rust, designed for LLM integration. Track both *valid time* (when facts were true in reality) and *transaction time* (when they were recorded), with first-class vector search and Cypher queries.

## Install

```bash
pip install aletheiadatabase
```

> **Note:** the PyPI distribution is named **`aletheiadatabase`**, but the import
> name is `aletheiadb`. Install the former, import the latter. The unrelated
> `aletheiadb` package on PyPI is **not** this project.

```python
import aletheiadb  # correct after `pip install aletheiadatabase`
```

Pre-built wheels are published for Linux (x86_64, aarch64), macOS (x86_64, arm64), and Windows (x86_64) on Python 3.9 – 3.13. No Rust toolchain required.

## Quickstart

```python
from datetime import datetime, timezone
from aletheiadb import AletheiaDB

db = AletheiaDB()

alice = db.create_node("Person", {"name": "Alice", "age": 30})
bob   = db.create_node("Person", {"name": "Bob"})
db.create_edge(alice, bob, "KNOWS", {"since": 2024})

# Read current state
node = db.get_node(alice)
print(node.label, node.properties)        # Person {'name': 'Alice', 'age': 30}

# Update properties (creates a new bi-temporal version under the hood)
before_update = datetime.now(timezone.utc)
db.update_node(alice, {"name": "Alice", "age": 31})

# Time-travel: get a node as it existed at a specific point in time.
# A time before the node existed raises NodeNotFound.
historical = db.get_node_at_time(alice, valid_time=before_update)
print(historical.properties["age"])       # 30

# Inspect the full version history
for v in db.node_history(alice):
    print(v["version_number"], v["properties"])
```

## Persistence

`AletheiaDB()` is in-memory by default. Set `ALETHEIADB_DATA_DIR` to a directory
to keep the data:

```bash
ALETHEIADB_DATA_DIR=./my-graph python my_script.py
```

Only one handle can have a directory open at a time. A second `AletheiaDB()` on
it, in the same process or another one, raises `AletheiaDBError` with
`code == "FAILED_PRECONDITION"`. In a notebook, run `del db` before you open the
directory again. To share one database between processes, run the
[daemon](https://github.com/autumn-foundation/AletheiaDB/blob/trunk/docs/guides/daemon-mode.md).

## Graph traversal

```python
# Single-hop adjacency
db.outgoing_edges(alice, label="KNOWS")    # [edge_id, ...]
db.incoming_edges(bob)

# Multi-hop BFS
db.traverse(start=alice, label="KNOWS", max_depth=3, direction="out")
```

## Vector search

```python
from aletheiadb import HnswConfig, DistanceMetric, enable_vector_index, find_similar

enable_vector_index(db, "embedding", HnswConfig(384, DistanceMetric.COSINE))

# Embeddings come in as plain Python lists
doc1 = db.create_node("Document", {"title": "Rust", "embedding": [0.1] * 384})
doc2 = db.create_node("Document", {"title": "Python", "embedding": [0.2] * 384})

results = find_similar(db, query_node_id=doc1, k=10, label="Document")
# -> [(node_id, score), ...] sorted by similarity desc
```

With more than one vector index, name the one to search:
`find_similar(db, doc1, property="embedding")`. `find_similar_by_vector` takes
`property=` too. Without it, the search uses the alphabetically first indexed
property.

## Cypher queries

```python
rows = db.execute_cypher(
    "MATCH (n:Person {name: $name})-[:KNOWS]->(friend) RETURN friend",
    params={"name": "Alice"},
)
for row in rows:
    print(row["kind"], row["entity"])
```

Computed values, such as aggregates, are in `row["columns"]`:

```python
rows = db.execute_cypher("MATCH (n:Person) RETURN n.dept, count(*) AS people")
for row in rows:
    print(row["columns"]["n.dept"], row["columns"]["people"])
```

`row["kind"]` says where the data of a row is. `execute_aql` returns the same shape.

| `kind` | Data | Example |
|---|---|---|
| `node`, `edge`, `node_id`, `edge_id` | `row["entity"]` | `RETURN n` |
| `bindings` | `row["bindings"]`, a dict of variable to entity | `RETURN a, b` |
| `columns` | `row["columns"]`, a dict of name to value | `RETURN count(n)` |
| `null` | None: an `OPTIONAL MATCH` found no match | |

A row of an entity or `bindings` kind also has `row["columns"]` when the query returns computed values next to the entities (`RETURN a, b.name`), and `row["score"]` for a vector search.

## API

| Area | Functions |
|---|---|
| Lifecycle | `AletheiaDB()`, `AletheiaDB.open(config_path)` |
| Nodes | `create_node`, `get_node`, `update_node`, `delete_node`, `delete_node_cascade`, `count_nodes`, `list_nodes`, `nodes_by_label` |
| Edges | `create_edge`, `get_edge`, `update_edge`, `delete_edge`, `count_edges` |
| Adjacency | `outgoing_edges`, `incoming_edges`, `out_degree`, `in_degree`, `traverse` |
| Temporal | `get_node_at_time`, `get_edge_at_time`, `node_history` |
| Vector | `enable_vector_index`, `find_similar`, `find_similar_by_vector` |
| Query | `execute_cypher`, `execute_aql` |

Timestamps accept `datetime`, ISO-8601 strings, integer microseconds since the Unix epoch, or `None` (which means *now*).

## Errors

Database errors are subclasses of `AletheiaDBError`. A bad Python argument raises `TypeError` or `ValueError`. Each `AletheiaDBError` has two attributes:

- `code`: a stable error code. The values are `NOT_FOUND`, `INVALID_ARGUMENT`, `CONSTRAINT_VIOLATION`, `FAILED_PRECONDITION`, `CONFLICT`, `UNAVAILABLE`, `RESOURCE_EXHAUSTED` and `INTERNAL`. A later release can add codes. The MCP and HTTP servers use the same codes.
- `retriable`: `True` only if a retry of the same call can succeed. Retry only these errors, and use backoff.

```python
import time
from aletheiadb import AletheiaDBError

for attempt in range(5):
    try:
        db.create_node("Person", {"name": "Alice"})
        break
    except AletheiaDBError as e:
        if not e.retriable or attempt == 4:
            raise
        time.sleep(0.1 * 2**attempt)
```

## License

MIT OR Apache-2.0
