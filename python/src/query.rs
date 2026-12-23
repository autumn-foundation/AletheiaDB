//! Cypher / AQL query execution bindings.

use crate::errors::map_error;
use crate::types::{property_value_to_py, PyEdge, PyNode};
use aletheiadb::cypher::CypherParameterValue;
use aletheiadb::query::executor::{EntityResult, QueryRow};
use aletheiadb::AletheiaDB as RustDB;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyFloat, PyInt, PyList, PyString};
use pyo3::IntoPyObjectExt;
use std::collections::HashMap;
use std::sync::Arc;

fn py_to_cypher_param(value: &Bound<'_, PyAny>) -> PyResult<CypherParameterValue> {
    if value.is_none() {
        return Ok(CypherParameterValue::Null);
    }
    if let Ok(b) = value.cast::<PyBool>() {
        return Ok(CypherParameterValue::Bool(b.is_true()));
    }
    if value.is_instance_of::<PyInt>() {
        return Ok(CypherParameterValue::Int(value.extract()?));
    }
    if value.is_instance_of::<PyFloat>() {
        return Ok(CypherParameterValue::Float(value.extract()?));
    }
    if let Ok(s) = value.cast::<PyString>() {
        let owned: String = s.extract()?;
        return Ok(CypherParameterValue::String(owned));
    }
    if let Ok(list) = value.cast::<PyList>() {
        let mut buf: Vec<f32> = Vec::with_capacity(list.len());
        for item in list.iter() {
            let f: f64 = item.extract().map_err(|_| {
                PyTypeError::new_err("Embedding parameters must be lists of numbers")
            })?;
            buf.push(f as f32);
        }
        return Ok(CypherParameterValue::Embedding(Arc::from(buf)));
    }
    Err(PyTypeError::new_err(format!(
        "Unsupported Cypher parameter type: {}",
        value.get_type().name()?
    )))
}

/// Serialize a single query-result entity into a Python object
/// (`PyNode` / `PyEdge` / int id / `None`).
///
/// Shared by the single-entity row path and the multi-variable binding path
/// (#549) so both surface nodes/edges identically.
fn entity_to_py(py: Python<'_>, entity: EntityResult) -> PyResult<Py<PyAny>> {
    Ok(match entity {
        EntityResult::Node(n) => Py::new(py, PyNode::from_rust(n))?.into_py_any(py)?,
        EntityResult::Edge(e) => Py::new(py, PyEdge::from_rust(e))?.into_py_any(py)?,
        EntityResult::NodeId(id) => id.as_u64().into_py_any(py)?,
        EntityResult::EdgeId(id) => id.as_u64().into_py_any(py)?,
        // Null binding (unmatched OPTIONAL MATCH) or any future variant.
        _ => py.None(),
    })
}

/// Convert query rows to a list of dicts, one per row.
///
/// Shared by `execute_cypher` and `execute_aql`, so both return the same
/// shape.
fn rows_to_py(py: Python<'_>, rows: Vec<QueryRow>) -> PyResult<Py<PyList>> {
    let list = PyList::empty(py);
    for row in rows {
        list.append(row_to_py(py, row)?)?;
    }
    Ok(list.unbind())
}

fn row_to_py(py: Python<'_>, row: QueryRow) -> PyResult<Bound<'_, PyDict>> {
    let d = PyDict::new(py);
    let has_columns = row.columns.is_some();
    if let Some(columns) = row.columns {
        let values = PyDict::new(py);
        for (name, value) in columns {
            values.set_item(name, property_value_to_py(py, &value)?)?;
        }
        d.set_item("columns", values)?;
    }
    if let Some(score) = row.score {
        d.set_item("score", score as f64)?;
    }
    // Multi-variable binding row (#549): `MATCH (a),(b) RETURN a,b` binds
    // several variables that the single `entity` field cannot represent.
    // Surface them under a `bindings` dict (var -> entity) rather than the
    // lossy single-entity shape, which would drop every bound entity.
    if let Some(bindings) = row.bindings {
        let bd = PyDict::new(py);
        for (name, entity) in bindings {
            bd.set_item(name, entity_to_py(py, entity)?)?;
        }
        d.set_item("kind", "bindings")?;
        d.set_item("bindings", bd)?;
        return Ok(d);
    }
    // A computed row (an aggregate, or properties of several variables): the
    // values are in `columns`.
    if has_columns && row.entity.is_null() {
        d.set_item("kind", "columns")?;
        d.set_item("entity", py.None())?;
        return Ok(d);
    }
    match row.entity {
        EntityResult::Node(n) => {
            d.set_item("kind", "node")?;
            d.set_item("entity", Py::new(py, PyNode::from_rust(n))?)?;
        }
        EntityResult::Edge(e) => {
            d.set_item("kind", "edge")?;
            d.set_item("entity", Py::new(py, PyEdge::from_rust(e))?)?;
        }
        EntityResult::NodeId(id) => {
            d.set_item("kind", "node_id")?;
            d.set_item("entity", id.as_u64())?;
        }
        EntityResult::EdgeId(id) => {
            d.set_item("kind", "edge_id")?;
            d.set_item("entity", id.as_u64())?;
        }
        // Null binding from an unmatched OPTIONAL MATCH pattern (left-outer
        // semantics): the row is preserved but carries no entity.
        EntityResult::Null => {
            d.set_item("kind", "null")?;
            d.set_item("entity", py.None())?;
        }
        // EntityResult is #[non_exhaustive]; surface future variants
        // rather than failing the whole result set.
        _ => {
            d.set_item("kind", "unknown")?;
            d.set_item("entity", py.None())?;
        }
    }
    Ok(d)
}

pub fn execute_cypher(
    py: Python<'_>,
    db: &Arc<RustDB>,
    query: &str,
    params: Option<&Bound<'_, PyDict>>,
) -> PyResult<Py<PyList>> {
    let mut param_map: HashMap<String, CypherParameterValue> = HashMap::new();
    if let Some(p) = params {
        for (k, v) in p.iter() {
            let key: String = k
                .extract()
                .map_err(|_| PyValueError::new_err("Cypher parameter names must be strings"))?;
            param_map.insert(key, py_to_cypher_param(&v)?);
        }
    }
    let query_owned = query.to_owned();
    let db_clone = Arc::clone(db);
    let rows = py
        .detach(move || {
            let results = if param_map.is_empty() {
                db_clone.execute_cypher(&query_owned)
            } else {
                db_clone.execute_cypher_with_params(&query_owned, param_map)
            }?;
            results.collect_all()
        })
        .map_err(map_error)?;

    rows_to_py(py, rows)
}

/// Execute an AQL query (`MATCH ... RETURN ...`) and return rows.
#[pyfunction]
pub fn execute_aql(
    py: Python<'_>,
    db: &crate::db::PyAletheiaDB,
    query: &str,
) -> PyResult<Py<PyList>> {
    let db_clone = db.inner();
    let query_owned = query.to_owned();
    let rows = py
        .detach(move || {
            db_clone
                .execute_aql(&query_owned)
                .and_then(|r| r.collect_all())
        })
        .map_err(map_error)?;
    rows_to_py(py, rows)
}
