from aletheiadb import AletheiaDB, execute_aql


def test_execute_cypher_basic():
    db = AletheiaDB()
    db.create_node("Person", {"name": "Alice"})
    db.create_node("Person", {"name": "Bob"})
    rows = db.execute_cypher("MATCH (n:Person) RETURN n")
    assert len(rows) == 2
    for row in rows:
        assert row["kind"] in {"node", "node_id"}


def test_execute_cypher_with_params():
    db = AletheiaDB()
    db.create_node("Person", {"name": "Alice"})
    db.create_node("Person", {"name": "Bob"})
    rows = db.execute_cypher(
        "MATCH (n:Person {name: $name}) RETURN n",
        params={"name": "Alice"},
    )
    assert len(rows) == 1


def test_execute_aql_returns_the_named_variables():
    db = AletheiaDB()
    a = db.create_node("A", {"name": "anchor"})
    b = db.create_node("B", {"name": "target"})
    db.create_edge(a, b, "E")
    pattern = "MATCH (a:A)-[:E]->(b:B) RETURN "

    [row] = execute_aql(db, pattern + "a")
    assert row["kind"] == "node"
    assert row["entity"].properties["name"] == "anchor"

    [row] = execute_aql(db, pattern + "a, b")
    assert row["kind"] == "bindings"
    names = {k: v.properties["name"] for k, v in row["bindings"].items()}
    assert names == {"a": "anchor", "b": "target"}

    [row] = execute_aql(db, pattern + "a.name, b.name")
    assert row["kind"] == "columns"
    assert row["columns"] == {"a.name": "anchor", "b.name": "target"}

    [row] = execute_aql(db, pattern + "COUNT(*)")
    assert row["columns"] == {"count": 1}
