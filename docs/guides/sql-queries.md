# SQL Queries

With the `sql` feature you can query AletheiaDB with `SELECT`. It covers
filters, sorts, SQL:2011 time travel, graph patterns and vector search. It is a
Rust API, and it only reads.

```toml
aletheiadb = { version = "0.6", features = ["sql"] }
```

```rust,ignore
use aletheiadb::sql::parse_sql;

let query = parse_sql("SELECT * FROM Person WHERE age > 30 ORDER BY age LIMIT 10")?;
for row in db.execute_query(query)? {
    println!("{:?}", row?.entity);
}
```

SQL uses the same planner as AQL and Cypher, so
[property indexes](property-indexes.md) and vector indexes work here too.

Each statement below runs in the test suite (`tests/integration/sql_guide.rs`).

## Tables

`FROM Person` reads the nodes with the label `Person`. `nodes` reads every node
and `edges` every edge.

```sql
SELECT * FROM Person
SELECT name, age FROM nodes WHERE age >= 25
SELECT * FROM edges WHERE type = 'KNOWS'
SELECT * FROM "Order Line"
```

Labels are case-sensitive: `FROM person` does not read `Person`. Quote a label
that is not an identifier. `nodes` and `edges` match in any case.

A row holds the node or edge itself. `SELECT name` keeps only that property on
it. `SELECT name AS n` does not rename the property.

## WHERE, ORDER BY, LIMIT

```sql
SELECT * FROM Person WHERE age > 25 AND (name = 'Alice' OR name = 'Carol')
SELECT * FROM Person WHERE name IN ('Alice', 'Bob') AND age IS NOT NULL
SELECT * FROM Person WHERE name LIKE 'Al%'
SELECT * FROM Person ORDER BY age DESC, name LIMIT 2 OFFSET 1
```

- `LIKE` takes `'x%'`, `'%x'` and `'%x%'`.
- A missing property is null, so a comparison on it does not match. Use
  `IS NULL`.
- An integer and a float compare by value: `age = 30` matches `30.0`.

## Time travel

```sql
SELECT * FROM Person FOR SYSTEM_TIME AS OF TIMESTAMP '2024-01-15 10:00:00'
SELECT * FROM Person FOR VALID_TIME AS OF TIMESTAMP '2024-01-15'
SELECT * FROM Person FOR VALID_TIME BETWEEN TIMESTAMP '2024-01-01' AND TIMESTAMP '2024-12-31'
SELECT * FROM edges FOR SYSTEM_TIME AS OF TIMESTAMP '2024-01-15'
```

`SYSTEM_TIME` is transaction time: what the database knew. `VALID_TIME` is when
the fact was true. Use both clauses to set both. The dimension that you do not
set is now. Both clauses work on every table, `edges` included. With
`SYSTEM_TIME`, an edge deleted since then is a row, and one created since then
is not.

A `SYSTEM_TIME BETWEEN` range is refused when the query runs.

## Graph patterns

`MATCH` goes after the table. The table is the first node of the first pattern.

```sql
SELECT * FROM Person AS a MATCH (a)-[:KNOWS]->(b) WHERE a.name = 'Alice'
SELECT * FROM Person AS a MATCH (a)-[:KNOWS*1..3]->(b) WHERE a.name = 'Alice' ORDER BY b.age
SELECT * FROM Person AS a MATCH (a)-[:KNOWS]->(b) MATCH (b)-[:KNOWS]->(c)
```

- `alias.column` reads the node that the alias names. `*`, and a column without
  an alias, read the last node.
- One condition reads one node. Join conditions on different nodes with `AND`.
- A single hop gives one row for each matching edge.
- A later `MATCH` starts at a node that is already bound, and can cross an edge
  that an earlier one crossed.
- The nodes of a pattern take no labels.

## Vector search

The property needs a vector index. A vector is a literal
(`'[1.0, 0.0]'::vector`) or a parameter (`$query`).

```sql
SELECT * FROM Person ORDER BY embedding <=> '[1.0, 0.0]'::vector LIMIT 2
SELECT * FROM Person WHERE age > 25 ORDER BY embedding <=> '[1.0, 0.0]'::vector LIMIT 2
SELECT * FROM KNN('Person', 'embedding', '[1.0, 0.0]'::vector, 2)
SELECT * FROM Person WHERE SIMILAR_TO(embedding, '[1.0, 0.0]'::vector, 0.8)
```

| Form | Rows |
| --- | --- |
| `ORDER BY p <=> v` | The rows of the table that pass `WHERE`, nearest first by cosine. 10 rows without a `LIMIT` |
| `ORDER BY p <-> v` | The same, by Euclidean distance |
| `KNN('Label', 'p', v, k)` | The `k` nearest rows of the table. A `WHERE` filters those `k` rows |
| `SIMILAR_TO(p, v, s)` | The rows with a similarity of `s` or more. Combine it with other conditions with `AND` only |

With a `WHERE`, or with a metric that the index does not have, every row that
passes is read and scored.

Bind parameters with `parse_sql_with_params`:

```rust,ignore
use aletheiadb::sql::{SqlParameterValue, parse_sql_with_params};

let params = [("query".to_string(), SqlParameterValue::Embedding(embedding.into()))].into();
let query = parse_sql_with_params(
    "SELECT * FROM Person ORDER BY embedding <=> $query LIMIT 10",
    params,
)?;
```

## Not supported

These are refused with an error that names the construct: `INSERT`, `UPDATE`,
`DELETE`, `JOIN`, `UNION`, subqueries, several tables, and `BETWEEN` in `WHERE`
(use `>=` and `<=`).
