use crate::judgements::{Decision, Judgements};
use crate::linker::{Clusters, IdentifierPool};
use pyo3::exceptions::{PyIndexError, PyOverflowError};
use pyo3::prelude::*;
use pyo3::types::{PySet, PyString, PyTuple};
use std::collections::HashMap;

#[pyclass(name = "IdentifierPool", module = "nomenklatura._core")]
#[derive(Default)]
pub(crate) struct Pool(pub(crate) IdentifierPool);

#[pymethods]
impl Pool {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    fn __len__(&self) -> usize {
        self.0.len()
    }

    fn intern(&mut self, key: &str) -> PyResult<usize> {
        self.0
            .intern(key)
            .map(|id| id.index())
            .map_err(PyOverflowError::new_err)
    }

    fn intern_many(&mut self, keys: Vec<String>) -> PyResult<Vec<usize>> {
        keys.iter().map(|key| self.intern(key)).collect()
    }

    fn lookup(&self, key: &str) -> Option<usize> {
        self.0.lookup(key).map(|id| id.index())
    }

    fn lookup_many(&self, keys: Vec<String>) -> Vec<Option<usize>> {
        keys.iter().map(|key| self.lookup(key)).collect()
    }

    fn resolve(&self, index: usize) -> PyResult<&str> {
        self.0
            .resolve(index)
            .ok_or_else(|| PyIndexError::new_err(index))
    }

    fn resolve_many(&self, ids: Vec<usize>) -> PyResult<Vec<&str>> {
        ids.into_iter().map(|id| self.resolve(id)).collect()
    }

    fn stats(&self) -> HashMap<&'static str, usize> {
        self.0.stats().into()
    }
}

#[pyclass(name = "ClusterIndex", module = "nomenklatura._core")]
pub(crate) struct ClusterIndex {
    pub(crate) pool: Py<Pool>,
    pub(crate) clusters: Clusters,
    pub(crate) decisions: Judgements,
}

#[pymethods]
impl ClusterIndex {
    #[new]
    fn new(pool: Py<Pool>) -> Self {
        Self {
            pool,
            clusters: Clusters::default(),
            decisions: Judgements::default(),
        }
    }

    fn add(
        &mut self,
        py: Python<'_>,
        left: &str,
        left_weight: u8,
        right: &str,
        right_weight: u8,
    ) -> PyResult<String> {
        let mut pool = self.pool.try_borrow_mut(py)?;
        let id = self
            .clusters
            .add(&mut pool.0, (left, left_weight), (right, right_weight))
            .map_err(PyOverflowError::new_err)?;
        Ok(pool.resolve(id.index())?.to_owned())
    }

    fn apply_batch(
        &mut self,
        py: Python<'_>,
        rows: Vec<(String, u8, String, u8, String)>,
    ) -> PyResult<()> {
        let mut pool = self.pool.try_borrow_mut(py)?;
        for (a, wa, b, wb, label) in rows {
            let d = Decision::parse(&label)
                .ok_or_else(|| pyo3::exceptions::PyValueError::new_err(label))?;
            self.decisions
                .apply(&mut pool.0, &mut self.clusters, (&a, wa), (&b, wb), d)
                .map_err(PyOverflowError::new_err)?;
        }
        Ok(())
    }

    fn judgement(
        &self,
        py: Python<'_>,
        left: &str,
        right: &str,
        both_qids: bool,
    ) -> PyResult<&'static str> {
        let pool = self.pool.try_borrow(py)?;
        Ok(self
            .decisions
            .get(&pool.0, &self.clusters, left, right, both_qids, false)
            .value())
    }

    fn check_candidate(
        &self,
        py: Python<'_>,
        left: &str,
        right: &str,
        both_qids: bool,
    ) -> PyResult<bool> {
        let pool = self.pool.try_borrow(py)?;
        Ok(self
            .decisions
            .get(&pool.0, &self.clusters, left, right, both_qids, true)
            == Decision::Unknown)
    }

    fn live_canonical<'py>(
        &self,
        py: Python<'py>,
        key: &str,
    ) -> PyResult<Option<Bound<'py, PyString>>> {
        let pool = self.pool.try_borrow(py)?;
        Ok(self
            .clusters
            .live_canonical(&pool.0, key)
            .map(|v| PyString::new(py, v)))
    }

    fn canonical<'py>(&self, py: Python<'py>, key: &str) -> PyResult<Option<Bound<'py, PyString>>> {
        let pool = self.pool.try_borrow(py)?;
        Ok(self
            .clusters
            .canonical(&pool.0, key)
            .map(|v| PyString::new(py, v)))
    }

    fn members<'py>(&self, py: Python<'py>, key: &str) -> PyResult<Bound<'py, PyTuple>> {
        let pool = self.pool.try_borrow(py)?;
        PyTuple::new(py, self.clusters.members(&pool.0, key))
    }

    fn referents<'py>(
        &self,
        py: Python<'py>,
        key: &str,
        canonicals: bool,
    ) -> PyResult<Bound<'py, PySet>> {
        let pool = self.pool.try_borrow(py)?;
        PySet::new(py, self.clusters.referents(&pool.0, key, canonicals))
    }

    fn slots(&self) -> usize {
        self.clusters.slots()
    }

    fn mappings(
        &self,
        py: Python<'_>,
        start: usize,
        count: usize,
    ) -> PyResult<Vec<(String, String)>> {
        let pool = self.pool.try_borrow(py)?;
        Ok(self
            .clusters
            .mappings(&pool.0, start, count)
            .map(|(key, head)| (key.to_owned(), head.to_owned()))
            .collect())
    }

    fn stats(&self) -> HashMap<&'static str, usize> {
        let mut stats = HashMap::from(self.clusters.stats());
        stats.insert("blocking_edges", self.decisions.count());
        stats
    }
}
