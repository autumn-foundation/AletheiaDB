import pytest

from aletheiadb import (
    AletheiaDB,
    DistanceMetric,
    HnswConfig,
    enable_vector_index,
    execute_aql,
)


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


def _people_db():
    db = AletheiaDB()
    alice = db.create_node("Person", {"name": "Alice", "dept": "eng"})
    bob = db.create_node("Person", {"name": "Bob", "dept": "eng"})
    db.create_node("Person", {"name": "Carol", "dept": "ops"})
    db.create_edge(alice, bob, "KNOWS")
    return db


def test_execute_cypher_count_returns_the_value():
    rows = _people_db().execute_cypher("MATCH (n:Person) RETURN count(n)")
    assert rows == [{"kind": "columns", "entity": None, "columns": {"count(n)": 3}}]


def test_execute_cypher_count_of_no_matches_is_zero():
    rows = AletheiaDB().execute_cypher("MATCH (n:Person) RETURN count(n) AS total")
    assert [row["columns"] for row in rows] == [{"total": 0}]


def test_execute_cypher_grouped_aggregation():
    rows = _people_db().execute_cypher("MATCH (n:Person) RETURN n.dept, count(*)")
    counts = {row["columns"]["n.dept"]: row["columns"]["count(*)"] for row in rows}
    assert counts == {"eng": 2, "ops": 1}


def test_execute_cypher_collect_returns_a_list():
    rows = _people_db().execute_cypher("MATCH (n:Person) RETURN collect(n.dept)")
    assert sorted(rows[0]["columns"]["collect(n.dept)"]) == ["eng", "eng", "ops"]


def test_execute_cypher_unwind():
    rows = AletheiaDB().execute_cypher("UNWIND [1, 2, 3] AS x RETURN x")
    assert [row["columns"]["x"] for row in rows] == [1, 2, 3]


def test_execute_cypher_bindings_keep_scalar_columns():
    rows = _people_db().execute_cypher(
        "MATCH (a:Person)-[:KNOWS]->(b) RETURN a, b.name"
    )
    assert len(rows) == 1
    assert rows[0]["kind"] == "bindings"
    assert rows[0]["bindings"]["a"].properties["name"] == "Alice"
    assert rows[0]["columns"] == {"b.name": "Bob"}


def test_execute_cypher_score_alias_keeps_entity_and_column():
    db = AletheiaDB()
    enable_vector_index(db, "v", HnswConfig(2, DistanceMetric.COSINE))
    db.create_node("Doc", {"title": "near", "v": [1.0, 0.0]})
    db.create_node("Doc", {"title": "far", "v": [0.0, 1.0]})
    rows = db.execute_cypher(
        "MATCH (d:Doc) RETURN d, vector.cosine(d.v, $q) AS sim ORDER BY sim DESC LIMIT 1",
        params={"q": [1.0, 0.0]},
    )
    assert len(rows) == 1
    assert rows[0]["kind"] == "node"
    assert rows[0]["entity"].properties["title"] == "near"
    assert rows[0]["columns"]["sim"] == pytest.approx(rows[0]["score"])


def test_execute_cypher_unmatched_optional_is_still_null():
    rows = AletheiaDB().execute_cypher("OPTIONAL MATCH (n:Missing) RETURN n")
    assert rows == [{"kind": "null", "entity": None}]


def test_execute_aql_count_returns_the_value():
    rows = execute_aql(_people_db(), "MATCH (n:Person) RETURN COUNT(*)")
    assert rows == [{"kind": "columns", "entity": None, "columns": {"count": 3}}]


def test_execute_aql_entity_rows_are_unchanged():
    rows = execute_aql(_people_db(), "MATCH (n:Person) RETURN n")
    assert len(rows) == 3
    assert all(set(row) == {"kind", "entity"} for row in rows)
