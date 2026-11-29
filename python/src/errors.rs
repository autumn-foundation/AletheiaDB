//! Map AletheiaDB Rust errors to Python exceptions.
//!
//! Each exception has a `code` (the #3234 string, for example `"NOT_FOUND"`)
//! and a `retriable` flag (Issue #3899). The values come from the shared
//! table in `aletheiadb::core::error_code`.

use aletheiadb::core::error::{Error, StorageError};
use aletheiadb::core::error_code::ErrorCode;
use pyo3::create_exception;
use pyo3::exceptions::PyException;
use pyo3::prelude::*;

create_exception!(_native, AletheiaDBError, PyException);
create_exception!(_native, NodeNotFound, AletheiaDBError);
create_exception!(_native, EdgeNotFound, AletheiaDBError);
create_exception!(_native, InvalidId, AletheiaDBError);
create_exception!(_native, IoError, AletheiaDBError);
create_exception!(_native, TemporalErrorPy, AletheiaDBError);
create_exception!(_native, QueryErrorPy, AletheiaDBError);
create_exception!(_native, ConfigErrorPy, AletheiaDBError);

pub fn map_error(err: Error) -> PyErr {
    let (code, retriable) = err.classify();
    let msg = err.to_string();
    let py_err = match err {
        Error::Storage(StorageError::NodeNotFound(_)) => NodeNotFound::new_err(msg),
        Error::Storage(StorageError::EdgeNotFound(_)) => EdgeNotFound::new_err(msg),
        Error::Storage(StorageError::InvalidId { .. }) => InvalidId::new_err(msg),
        Error::Storage(StorageError::IoError(_)) => IoError::new_err(msg),
        Error::Io(_) => IoError::new_err(msg),
        Error::Temporal(_) => TemporalErrorPy::new_err(msg),
        Error::Query(_) => QueryErrorPy::new_err(msg),
        _ => AletheiaDBError::new_err(msg),
    };
    with_class(py_err, code, retriable)
}

pub fn map_storage_error(err: StorageError) -> PyErr {
    map_error(Error::Storage(err))
}

/// A `ConfigError` for a config file that is not valid.
///
/// The core table maps a config error to `INTERNAL`, because the conversion
/// makes it `Error::Other`. A bad config file is a caller fault. This path
/// sets `INVALID_ARGUMENT`.
pub fn config_error(msg: String) -> PyErr {
    with_class(
        ConfigErrorPy::new_err(msg),
        ErrorCode::InvalidArgument,
        false,
    )
}

/// Set `code` and `retriable` on the exception instance.
fn with_class(err: PyErr, code: ErrorCode, retriable: bool) -> PyErr {
    Python::attach(|py| {
        let value = err.value(py);
        // A failed setattr leaves the class defaults. That is safe.
        let _ = value.setattr("code", code.as_str());
        let _ = value.setattr("retriable", retriable);
    });
    err
}

pub fn register(py: Python<'_>, module: &Bound<'_, PyModule>) -> PyResult<()> {
    // Class defaults, for an exception that was not raised through
    // `map_error` (for example, one that a caller makes in a test).
    let base = py.get_type::<AletheiaDBError>();
    base.setattr("code", ErrorCode::Internal.as_str())?;
    base.setattr("retriable", false)?;
    for (class, code) in [
        (py.get_type::<NodeNotFound>(), ErrorCode::NotFound),
        (py.get_type::<EdgeNotFound>(), ErrorCode::NotFound),
        (py.get_type::<InvalidId>(), ErrorCode::InvalidArgument),
        (py.get_type::<ConfigErrorPy>(), ErrorCode::InvalidArgument),
    ] {
        class.setattr("code", code.as_str())?;
    }

    module.add("AletheiaDBError", base)?;
    module.add("NodeNotFound", py.get_type::<NodeNotFound>())?;
    module.add("EdgeNotFound", py.get_type::<EdgeNotFound>())?;
    module.add("InvalidId", py.get_type::<InvalidId>())?;
    module.add("IoError", py.get_type::<IoError>())?;
    module.add("TemporalError", py.get_type::<TemporalErrorPy>())?;
    module.add("QueryError", py.get_type::<QueryErrorPy>())?;
    module.add("ConfigError", py.get_type::<ConfigErrorPy>())?;
    Ok(())
}
