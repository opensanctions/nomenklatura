use super::{Pair, PairQueue, ResolvedPair};
use crate::linker::python::ClusterIndex;
use crate::python::index_error;
use crate::store::{Selection, python::PyEntityIndex};
use pyo3::prelude::*;
use std::collections::HashMap;

#[pyclass(name = "PairQueue", module = "nomenklatura._core")]
pub(crate) struct PyPairQueue(pub(crate) PairQueue);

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

    fn __next__(&mut self, py: Python<'_>) -> PyResult<Option<Pair>> {
        py.detach(|| self.0.next_pair()).map_err(index_error)
    }

    fn stats(&self) -> HashMap<&'static str, u64> {
        self.0.stats.clone()
    }

    fn close(&mut self, py: Python<'_>) {
        py.detach(|| self.0.close());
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
        let pool = linker.pool.try_borrow(py)?;
        let selection = Selection {
            pool: &pool.0,
            clusters: &linker.clusters,
            live,
            external,
            datasets: Some(scope),
        };
        let decisions = &linker.decisions;
        py.detach(|| self.0.read_pair(db, &selection, decisions))
            .map_err(index_error)
    }
}
