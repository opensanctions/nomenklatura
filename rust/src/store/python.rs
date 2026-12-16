use super::{EntityIndex, Group, Projection, Row, Selection};
use crate::linker::python::{ClusterIndex, Pool};
use crate::python::index_error;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

#[pyclass(name = "EntityIndex", module = "nomenklatura._core")]
pub(crate) struct PyEntityIndex {
    index: Option<EntityIndex>,
    pool: Py<Pool>,
}

impl PyEntityIndex {
    pub(crate) fn shared_pool<'py>(
        &'py self,
        py: Python<'py>,
        linker: &ClusterIndex,
    ) -> PyResult<PyRef<'py, Pool>> {
        if !self.pool.is(&linker.pool) {
            return Err(PyValueError::new_err(
                "linker and store must share an identifier pool",
            ));
        }
        Ok(self.pool.try_borrow(py)?)
    }

    pub(crate) fn inner(&self) -> PyResult<&EntityIndex> {
        self.index
            .as_ref()
            .ok_or_else(|| PyValueError::new_err("EntityIndex is closed"))
    }
}

#[pymethods]
impl PyEntityIndex {
    #[staticmethod]
    #[pyo3(signature=(path,pool=None))]
    fn create(py: Python<'_>, path: PathBuf, pool: Option<Py<Pool>>) -> PyResult<Self> {
        let pool = match pool {
            Some(p) => p,
            None => Py::new(py, Pool::default())?,
        };
        let index = py
            .detach(|| EntityIndex::create(&path))
            .map_err(index_error)?;
        Ok(Self {
            pool,
            index: Some(index),
        })
    }

    #[staticmethod]
    #[pyo3(signature=(path,pool=None))]
    fn open(py: Python<'_>, path: PathBuf, pool: Option<Py<Pool>>) -> PyResult<Self> {
        let pool = match pool {
            Some(p) => p,
            None => Py::new(py, Pool::default())?,
        };
        let index = {
            let mut handle = pool.try_borrow_mut(py)?;
            let ids = &mut handle.0;
            py.detach(|| EntityIndex::open(&path, ids))
                .map_err(index_error)?
        };
        Ok(Self {
            pool,
            index: Some(index),
        })
    }

    fn add_batch(&mut self, py: Python<'_>, records: Vec<(String, Vec<Row>)>) -> PyResult<()> {
        let pool = self.pool.clone_ref(py);
        let mut handle = pool.try_borrow_mut(py)?;
        let ids = &mut handle.0;
        let db = self
            .index
            .as_mut()
            .ok_or_else(|| PyValueError::new_err("EntityIndex is closed"))?;
        py.detach(|| db.add_batch(ids, &records))
            .map_err(index_error)
    }

    fn finalize(&mut self, py: Python<'_>) -> PyResult<()> {
        let pool = self.pool.clone_ref(py);
        let handle = pool.try_borrow(py)?;
        let ids = &handle.0;
        let db = self
            .index
            .as_mut()
            .ok_or_else(|| PyValueError::new_err("EntityIndex is closed"))?;
        py.detach(|| db.finalize(ids)).map_err(index_error)
    }

    fn scope(&self, datasets: Vec<String>) -> PyResult<Vec<u8>> {
        Ok(self.inner()?.scope(&datasets))
    }

    /// Scan a frozen graph once. Only cross into Python at batch boundaries.
    #[allow(clippy::too_many_arguments)]
    fn _project(
        &self,
        py: Python<'_>,
        linker: &ClusterIndex,
        live: bool,
        external: bool,
        scope: &[u8],
        matchable: BTreeSet<String>,
        ancestors: HashMap<String, Vec<String>>,
        properties: HashSet<String>,
        consume: Py<PyAny>,
    ) -> PyResult<()> {
        let handle = self.shared_pool(py, linker)?;
        let names = &handle.0;
        let db = self.inner()?;
        let selection = Selection {
            clusters: &linker.clusters,
            live,
            datasets: Some(scope),
            external,
        };
        let model = Projection {
            matchable,
            ancestors,
            properties,
        };
        py.detach(|| {
            db.project(names, &selection, &model, |batch| {
                Python::attach(|py| consume.call1(py, (batch,)))?;
                Ok(())
            })
        })
        .map_err(|err| match err.downcast::<PyErr>() {
            Ok(err) => *err,
            Err(err) => index_error(err),
        })
    }

    #[pyo3(signature=(ids, linker, live, external, scope=None))]
    fn read_clusters(
        &self,
        py: Python<'_>,
        ids: Vec<String>,
        linker: &ClusterIndex,
        live: bool,
        external: bool,
        scope: Option<&[u8]>,
    ) -> PyResult<(Vec<Group>, usize)> {
        let handle = self.shared_pool(py, linker)?;
        let names = &handle.0;
        let db = self.inner()?;
        let selection = Selection {
            clusters: &linker.clusters,
            live,
            datasets: scope,
            external,
        };
        py.detach(|| db.read_clusters(names, &ids, &selection))
            .map_err(index_error)
    }

    fn owners(
        &self,
        py: Python<'_>,
        targets: Vec<String>,
        pos: usize,
        start: u32,
    ) -> PyResult<(usize, u32, Vec<String>)> {
        let handle = self.pool.try_borrow(py)?;
        let names = &handle.0;
        let db = self.inner()?;
        py.detach(|| db.owners(names, &targets, pos, start))
            .map_err(index_error)
    }

    fn get_many(&self, py: Python<'_>, ids: Vec<String>) -> PyResult<Vec<Option<Vec<Row>>>> {
        let pool = self.pool.clone_ref(py);
        let handle = pool.try_borrow(py)?;
        let names = &handle.0;
        let db = self.inner()?;
        py.detach(|| db.get_many(names, &ids)).map_err(index_error)
    }

    #[pyo3(signature=(start,limit,schema=None,target=None))]
    fn page(
        &self,
        py: Python<'_>,
        start: u32,
        limit: usize,
        schema: Option<&str>,
        target: Option<&str>,
    ) -> PyResult<Vec<(u32, String)>> {
        let pool = self.pool.clone_ref(py);
        let handle = pool.try_borrow(py)?;
        let ids = &handle.0;
        let db = self.inner()?;
        py.detach(|| db.page(ids, start, limit, schema, target))
            .map_err(index_error)
    }

    fn close(&mut self, py: Python<'_>) {
        let index = self.index.take();
        py.detach(|| drop(index));
    }
}
