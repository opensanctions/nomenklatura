use super::{Pair, PairQueue, ResolvedPair};
use crate::linker::python::ClusterIndex;
use crate::python::index_error;
use crate::store::{Selection, python::PyEntityIndex};
use pyo3::prelude::*;

#[pyclass(name = "PairQueue", module = "nomenklatura._core")]
pub(crate) struct PyPairQueue(PairQueue);

#[pymethods]
impl PyPairQueue {
    #[new]
    pub(crate) fn new(pairs: Vec<Pair>) -> Self {
        Self(PairQueue::new(pairs))
    }

    #[getter]
    fn consumed(&self) -> usize {
        self.0.consumed()
    }

    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(&mut self) -> Option<Pair> {
        self.0.next()
    }

    fn read_pair(
        &mut self,
        py: Python<'_>,
        store: &PyEntityIndex,
        linker: &ClusterIndex,
        live: bool,
        external: bool,
        scope: &[u8],
    ) -> PyResult<Option<ResolvedPair>> {
        let db = store.inner()?;
        let pool = store.shared_pool(py, linker)?;
        let names = &pool.0;
        let selection = Selection {
            clusters: &linker.clusters,
            live,
            external,
            datasets: Some(scope),
        };
        let decisions = &linker.decisions;
        py.detach(|| self.0.read_pair(db, names, &selection, decisions))
            .map_err(index_error)
    }
}
