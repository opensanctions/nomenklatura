use super::{BlockerIndex, Entity, Key, Matches};
use crate::python::index_error;
use crate::xref::python::PyPairQueue;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use std::path::PathBuf;

#[pyclass(name = "BlockerIndex", module = "nomenklatura._core")]
pub(crate) struct PyBlockerIndex(Option<BlockerIndex>);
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
    #[pyo3(signature = (path, compatibility, cache_mb=64))]
    fn create(
        py: Python<'_>,
        path: PathBuf,
        compatibility: Vec<Key>,
        cache_mb: usize,
    ) -> PyResult<Self> {
        py.detach(|| BlockerIndex::create(&path, &compatibility, cache_mb << 20))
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
    fn queue(&mut self, py: Python<'_>, max_pairs: usize) -> PyResult<PyPairQueue> {
        let index = self.inner()?;
        let pairs = py
            .detach(|| index.top_pairs(max_pairs))
            .map_err(index_error)?;
        Ok(PyPairQueue::new(pairs))
    }
    fn close(&mut self, py: Python<'_>) {
        let index = self.0.take();
        py.detach(|| drop(index));
    }
}
