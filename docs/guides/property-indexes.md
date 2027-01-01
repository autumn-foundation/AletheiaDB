# Property Indexes

A query that filters or sorts on a node property reads every node of the label.
A property index stops that. You create one for each `(label, property)` pair
that your queries need.

There are two kinds:

| Kind | Answers | Cost |
| --- | --- | --- |
| `equality` (default) | `=`, `IN` | One entry for each node that has an indexable value |
| `ordered` | `=`, `IN`, `<`, `<=`, `>`, `>=`, `STARTS WITH`, `ORDER BY ... LIMIT` | One sorted entry for each node of the label |

An index never changes the result of a query. It changes how much the query
reads.

## Create, list and drop

Rust:

```rust,no_run
use aletheiadb::AletheiaDB;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = AletheiaDB::new()?;
    db.property_index("Person", "email").enable()?;
    db.property_index("Person", "age").ordered().enable()?;

    for index in db.list_property_indexes() {
        println!("{} {} {:?}", index.label, index.property, index.kind);
    }
    db.drop_property_index("Person", "age")?;
    Ok(())
}
```

MCP tools and daemon routes:

| Tool | Route | Role |
| --- | --- | --- |
| `enable_property_index` `{"label": "Person", "property": "age", "kind": "ordered"}` | `POST /property/indexes` | writer |
| `drop_property_index` `{"label": "Person", "property": "age"}` | `POST /property/indexes/drop` | writer |
| `list_property_indexes` | `GET /property/indexes` | reader |

The Python SDK and the TypeScript client have no call for these yet. With Python,
create the index from Rust or through a server on the same data directory: the
database remembers it. With TypeScript, call the route.

Rules:

- To enable an index that exists does nothing, so an application can enable its
  indexes at each start.
- `ordered` replaces an equality index on the same pair. To ask for `equality`
  on a pair with an ordered index does nothing, because the ordered index
  answers `=` too.
- To drop an index that does not exist is a `FAILED_PRECONDITION` error.
- Writes wait while an index is built.

## Restarts

The database saves which indexes exist in
`{persistence.data_dir}/property_indexes.dat`. The file has labels and property
names, and no property values. At open, the database builds each index from the
current nodes, so each index adds to the start time.

If the file is damaged, the database opens without the indexes, moves the file
aside and logs a warning. An ephemeral database (`AletheiaDB::new()`) saves
nothing.

## What uses an index

AQL, Cypher, SQL and the Rust query builder use the same planner.

- **Filter.** The planner takes the index that returns the fewest nodes. The
  whole `WHERE` runs on those nodes. Two bounds on one property become one range:
  `n.age >= 18 AND n.age < 30`.
- **List of values.** `n.email IN ['a@x.org', 'b@x.org']` reads one index entry
  for each value. So does an `OR` of equalities on one property:
  `n.email = 'a@x.org' OR n.email = 'b@x.org'`.
- **Top N.** `ORDER BY n.age LIMIT 10` reads the index in order and stops after
  10 rows that pass the filter. It needs one property sort key and a `LIMIT`.
- **Cypher patterns with several variables.** The pattern can start from an index
  too: an equality, a range or a list of values. An equality with a number, such
  as `n.age = 30`, needs an ordered index there.
- **A later node of a pattern.** In
  `MATCH (p:Person)-[:WORKS_AT]->(c:Company) WHERE c.name = 'X'`, an index on
  `(Company, name)` leads to the company, and its incoming edges lead to the
  people. The query then starts at those people, not at each `Person`. This works
  for an equality, a range and a list of values, over any number of hops, in AQL,
  Cypher and the query builder. In AQL a node id works too.

A large range scan runs on several cores, as a label scan does. An index-order
scan runs on one core, because it stops early.

`EXPLAIN` shows `PropertyRangeScan` or `PropertyOrderScan` when an ordered index
is used, and `PropertyValuesScan` for a list of values. `PatternEndScan` shows a
start from a later node, with that node's index as `end`.

A list that keeps many nodes does not always use the index. With a small `LIMIT`
the planner can read the label, or the order of an `ORDER BY`, because these stop
early.

A pattern starts from a later node only when that can read at most a quarter of
the nodes that the first node would read. The engine counts the edges as it
follows them. If there are too many, it stops and reads the first nodes instead.

These queries still read the whole label:

- `AS OF` and `BETWEEN` queries. An index holds the current state only.
- `NOT`, `<>`, `CONTAINS`, `ENDS WITH`, and an `OR` over two properties.
- `ORDER BY` with no `LIMIT`, or with two or more keys.

There are no indexes on edges, and none on two properties together.

## Cost and gain

100,000 nodes, 4 cores (`cargo bench --bench property_index`):

| Query | No index | Ordered index |
| --- | --- | --- |
| Range that keeps 100 nodes | 13.8 ms | 25 µs |
| `ORDER BY ... DESC LIMIT 10` | 16.2 ms | 23 µs |

| One update of the indexed property, in memory | Time |
| --- | --- |
| No index | 0.90 µs |
| Equality index | 1.27 µs |
| Ordered index | 1.64 µs |

An update of another property does not change the index. If a range keeps most
of the label, an index gives little.

A sort with a filter that few rows pass can read much of the index before it
finds enough rows. Index the filter property too: the planner does not replace
an index scan of the filter by an order scan of another property.

## Backups and replicas

- A `.albk` backup does not carry the index definitions. Enable the indexes
  after a restore.
- Index definitions are not replicated. The MCP and daemon tools refuse to
  create an index on a replica, as every write tool does. The Rust API can
  create one, and the replica keeps it up to date.

The design is in
[ADR-0088](../adr/0088-ordered-property-indexes.md).
