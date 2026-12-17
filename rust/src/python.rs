//! Python extension registration and error translation.
use crate::blocker::python::PyBlockerIndex;
use crate::linker::python::{ClusterIndex, Pool};
use crate::store::python::PyEntityIndex;
use crate::xref::python::PyPairQueue;
use pyo3::exceptions::{PyOSError, PyValueError};
use pyo3::prelude::*;

#[pymodule]
fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyBlockerIndex>()?;
    m.add_class::<PyPairQueue>()?;
    m.add_class::<PyEntityIndex>()?;
    m.add_class::<Pool>()?;
    m.add_class::<ClusterIndex>()
}

pub(crate) fn index_error(e: Box<dyn std::error::Error + Send + Sync>) -> PyErr {
    if let Some(io) = e.downcast_ref::<std::io::Error>()
        && io.kind() == std::io::ErrorKind::InvalidData
    {
        return PyValueError::new_err(io.to_string());
    }
    PyOSError::new_err(e.to_string())
}
