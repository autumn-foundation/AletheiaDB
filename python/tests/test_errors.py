"""Errors carry the #3234 code and retriable flag (Issue #3899)."""

import pytest

from aletheiadb import (
    AletheiaDB,
    AletheiaDBError,
    ConfigError,
    InvalidId,
    NodeNotFound,
    QueryError,
    execute_aql,
)


def test_not_found_has_code_and_is_not_retriable():
    db = AletheiaDB()
    with pytest.raises(NodeNotFound) as exc:
        db.get_node(999_999)
    assert exc.value.code == "NOT_FOUND"
    assert exc.value.retriable is False


def test_invalid_id_is_invalid_argument():
    db = AletheiaDB()
    with pytest.raises(InvalidId) as exc:
        db.get_node(2**64 - 1)
    assert exc.value.code == "INVALID_ARGUMENT"
    assert exc.value.retriable is False


def test_second_handle_on_one_data_dir_is_refused(tmp_path, monkeypatch):
    """Two live handles would lose a commit (Issue #4030)."""
    monkeypatch.setenv("ALETHEIADB_DATA_DIR", str(tmp_path))
    db = AletheiaDB()
    first = db.create_node("A", {"by": "first"})
    with pytest.raises(AletheiaDBError, match="already open") as exc:
        AletheiaDB()
    assert exc.value.code == "FAILED_PRECONDITION"
    assert exc.value.retriable is False

    del db
    db = AletheiaDB()
    second = db.create_node("B", {"by": "second"})
    assert first != second
    assert db.get_node(first).properties == {"by": "first"}


def test_query_without_vector_index_is_failed_precondition():
    db = AletheiaDB()
    nid = db.create_node("Doc", {"n": 1})
    with pytest.raises(QueryError) as exc:
        execute_aql(db, f"FIND SIMILAR TO ({nid}) LIMIT 5")
    assert exc.value.code == "FAILED_PRECONDITION"
    assert exc.value.retriable is False


def test_syntax_error_is_invalid_argument():
    db = AletheiaDB()
    with pytest.raises(QueryError) as exc:
        execute_aql(db, "CREATE (n:Person) RETURN n")
    assert exc.value.code == "INVALID_ARGUMENT"


def test_config_error_is_invalid_argument(tmp_path):
    bad = tmp_path / "bad.toml"
    bad.write_text("this is not [valid toml")
    with pytest.raises(ConfigError) as exc:
        AletheiaDB.open(str(bad))
    assert exc.value.code == "INVALID_ARGUMENT"
    assert exc.value.retriable is False


def test_class_defaults():
    assert AletheiaDBError.code == "INTERNAL"
    assert AletheiaDBError.retriable is False
    assert NodeNotFound("made by hand").code == "NOT_FOUND"
    assert InvalidId("made by hand").code == "INVALID_ARGUMENT"
    assert AletheiaDBError("made by hand").retriable is False


def test_instance_code_overrides_class_default():
    db = AletheiaDB()
    nid = db.create_node("Doc", {"n": 1})
    with pytest.raises(QueryError) as exc:
        execute_aql(db, f"FIND SIMILAR TO ({nid}) LIMIT 5")
    # The value comes from the shared table, not from the class.
    assert QueryError.code == "INTERNAL"
    assert exc.value.code == "FAILED_PRECONDITION"
