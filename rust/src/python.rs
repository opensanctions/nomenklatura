mod linker;
mod pairs;
use crate::store::python::PyEntityIndex;
pub(crate) use linker::{ClusterIndex, Pool};
use pairs::PairQueue;
use pyo3::exceptions::{PyOSError, PyValueError};
use pyo3::prelude::*;
use std::path::PathBuf;

#[pymodule]
fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyBlockerIndex>()?;
    m.add_class::<PairQueue>()?;
    m.add_class::<PyEntityIndex>()?;
    m.add_class::<linker::Pool>()?;
    m.add_class::<linker::ClusterIndex>()
}

use crate::retrieval::{BlockerIndex, Entity, Key, Matches};

pub(crate) fn index_error(e: Box<dyn std::error::Error + Send + Sync>) -> PyErr {
    if let Some(io) = e.downcast_ref::<std::io::Error>()
        && io.kind() == std::io::ErrorKind::InvalidData
    {
        return PyValueError::new_err(io.to_string());
    }
    PyOSError::new_err(e.to_string())
}

#[pyclass(name = "BlockerIndex", module = "nomenklatura._core")]
struct PyBlockerIndex(Option<BlockerIndex>);
impl PyBlockerIndex {
    fn inner(&mut self) -> PyResult<&mut BlockerIndex> {
        self.0
            .as_mut()
            .ok_or_else(|| PyValueError::new_err("BlockerIndex is closed"))
    }
}
#[pymethods]
impl PyBlockerIndex {
    #[staticmethod]
    fn create(py: Python<'_>, path: PathBuf, compatibility: Vec<Key>) -> PyResult<Self> {
        py.detach(|| BlockerIndex::create(&path, &compatibility))
            .map(|i| Self(Some(i)))
            .map_err(index_error)
    }
    fn add_batch(&mut self, py: Python<'_>, rows: Vec<Entity>) -> PyResult<()> {
        let i = self.inner()?;
        py.detach(|| i.add_batch(&rows)).map_err(index_error)
    }
    fn finalize(&mut self, py: Python<'_>) -> PyResult<()> {
        let i = self.inner()?;
        py.detach(|| i.finalize()).map_err(index_error)
    }
    fn ids(&mut self, py: Python<'_>, start: u32, count: usize) -> PyResult<Vec<String>> {
        let i = self.inner()?;
        py.detach(|| i.ids(start, count)).map_err(index_error)
    }
    fn stats(&mut self) -> PyResult<std::collections::HashMap<&'static str, u64>> {
        self.inner()?.stats().map_err(index_error)
    }
    fn search_batch(&mut self, py: Python<'_>, subjects: Vec<Entity>) -> PyResult<Vec<Matches>> {
        let index = self.inner()?;
        py.detach(|| index.search_batch(&subjects))
            .map_err(index_error)
    }
    fn queue(&mut self, py: Python<'_>, max_pairs: usize) -> PyResult<PairQueue> {
        let index = self.inner()?;
        let pairs = py
            .detach(|| index.top_pairs(max_pairs))
            .map_err(index_error)?;
        Ok(PairQueue::new(pairs))
    }
    fn close(&mut self, py: Python<'_>) {
        let index = self.0.take();
        py.detach(|| drop(index));
    }
}

pub(crate) fn shared_pool<'py>(
    py: Python<'py>,
    store: &'py PyEntityIndex,
    linker: &ClusterIndex,
) -> PyResult<PyRef<'py, Pool>> {
    if !store.pool.is(&linker.pool) {
        return Err(PyValueError::new_err(
            "linker and store must share an identifier pool",
        ));
    }
    Ok(store.pool.try_borrow(py)?)
}
