mod linker;
use pyo3::exceptions::{PyOSError, PyValueError};
use pyo3::prelude::*;
use std::path::PathBuf;

#[pymodule]
fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyEntityIndex>()?;
    m.add_class::<linker::Pool>()?;
    m.add_class::<linker::ClusterIndex>()
}

fn index_error(e: Box<dyn std::error::Error + Send + Sync>) -> PyErr {
    if let Some(io) = e.downcast_ref::<std::io::Error>()
        && io.kind() == std::io::ErrorKind::InvalidData
    {
        return PyValueError::new_err(io.to_string());
    }
    PyOSError::new_err(e.to_string())
}

use crate::entity::{EntityIndex, Group, Row, Selection};
use linker::Pool;

#[pyclass(name = "EntityIndex", module = "nomenklatura._core")]
struct PyEntityIndex {
    index: Option<EntityIndex>,
    pool: Py<Pool>,
}

impl PyEntityIndex {
    fn inner(&self) -> PyResult<&EntityIndex> {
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

    #[pyo3(signature=(ids, linker, live, external, scope=None))]
    fn read_clusters(
        &self,
        py: Python<'_>,
        ids: Vec<String>,
        linker: &linker::ClusterIndex,
        live: bool,
        external: bool,
        scope: Option<&[u8]>,
    ) -> PyResult<(Vec<Group>, usize)> {
        if !self.pool.is(&linker.pool) {
            return Err(PyValueError::new_err(
                "linker and store must share an identifier pool",
            ));
        }
        let handle = self.pool.try_borrow(py)?;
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
