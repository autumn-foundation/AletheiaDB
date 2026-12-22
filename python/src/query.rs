//! Cypher / AQL query execution bindings.

use crate::errors::map_error;
use crate::types::{property_value_to_py, PyEdge, PyNode};
use aletheiadb::core::PropertyValue;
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

/// Convert named computed values to a dict of column name -> value.
fn columns_to_py<'py>(
    py: Python<'py>,
    columns: &[(String, PropertyValue)],
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    for (name, value) in columns {
        d.set_item(name, property_value_to_py(py, value)?)?;
    }
    Ok(d)
}

/// Convert one query row to a dict.
///
/// `kind` names where the payload is:
///
/// - `node`, `edge`, `node_id`, `edge_id`: in `entity`.
/// - `bindings`: in `bindings` (variable -> entity), for a query that binds
///   several variables (#549).
/// - `columns`: in `columns` (name -> value), for a row with no entity, such
///   as `RETURN count(n)` (#4029). `entity` is `None`.
/// - `null`: nowhere. An `OPTIONAL MATCH` found no match.
///
/// `score` and `columns` are also set on the other kinds when the row has them,
/// for example `RETURN a, b.name` or `RETURN n, vector.cosine(...) AS score`.
fn row_to_py(py: Python<'_>, row: QueryRow) -> PyResult<Bound<'_, PyDict>> {
    let d = PyDict::new(py);
    if let Some(bindings) = row.bindings {
        let bd = PyDict::new(py);
        for (name, entity) in bindings {
            bd.set_item(name, entity_to_py(py, entity)?)?;
        }
        d.set_item("kind", "bindings")?;
        d.set_item("bindings", bd)?;
    } else {
        let kind = match &row.entity {
            EntityResult::Node(_) => "node",
            EntityResult::Edge(_) => "edge",
            EntityResult::NodeId(_) => "node_id",
            EntityResult::EdgeId(_) => "edge_id",
            EntityResult::Null if row.columns.is_some() => "columns",
            EntityResult::Null => "null",
            // EntityResult is #[non_exhaustive]; surface future variants
            // rather than failing the whole result set.
            _ => "unknown",
        };
        d.set_item("kind", kind)?;
        d.set_item("entity", entity_to_py(py, row.entity)?)?;
    }
    if let Some(columns) = &row.columns {
        d.set_item("columns", columns_to_py(py, columns)?)?;
    }
    if let Some(score) = row.score {
        d.set_item("score", f64::from(score))?;
    }
    Ok(d)
}

/// Convert query rows to a list of dicts. Cypher and AQL share this, so both
/// return the same row shape.
fn rows_to_py(py: Python<'_>, rows: Vec<QueryRow>) -> PyResult<Py<PyList>> {
    let list = PyList::empty(py);
    for row in rows {
        list.append(row_to_py(py, row)?)?;
    }
    Ok(list.unbind())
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

/// Execute an AQL query (`MATCH ... RETURN ...`) and return rows as a list of
/// dicts, in the same shape as `AletheiaDB.execute_cypher`.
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
