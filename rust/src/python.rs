mod linker;
use crate::blocker::{PostingIndex, SubjectTerm, Term};
use pyo3::exceptions::{PyOSError, PyValueError};
use pyo3::prelude::*;
use std::path::PathBuf;

fn storage_error(err: redb::Error) -> PyErr {
    PyOSError::new_err(err.to_string())
}

#[pyclass(name = "PostingIndex", module = "nomenklatura._core")]
struct PyPostingIndex(Option<PostingIndex>);

impl PyPostingIndex {
    fn index(&self) -> PyResult<&PostingIndex> {
        self.0
            .as_ref()
            .ok_or_else(|| PyValueError::new_err("PostingIndex is closed"))
    }
}

#[pymethods]
impl PyPostingIndex {
    #[staticmethod]
    fn create(path: PathBuf) -> PyResult<Self> {
        Ok(Self(Some(
            PostingIndex::create(&path).map_err(storage_error)?,
        )))
    }

    #[staticmethod]
    fn open(path: PathBuf) -> PyResult<Self> {
        Ok(Self(Some(
            PostingIndex::open(&path).map_err(storage_error)?,
        )))
    }

    fn add_batch(&self, py: Python<'_>, rows: Vec<Term>) -> PyResult<()> {
        let index = self.index()?;
        py.detach(|| index.add_batch(&rows)).map_err(storage_error)
    }

    fn lookup(&self, field: &str, token: &str) -> PyResult<Vec<(String, f64)>> {
        self.index()?.lookup(field, token).map_err(storage_error)
    }

    fn candidates(&self, subject: &str, terms: Vec<SubjectTerm>) -> PyResult<Vec<(String, f64)>> {
        self.index()?
            .candidates(subject, &terms)
            .map_err(storage_error)
    }

    fn close(&mut self) {
        self.0 = None;
    }
}

#[pymodule]
fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyPostingIndex>()?;
    m.add_class::<PyBlockerIndex>()?;
    m.add_class::<PyEntityIndex>()?;
    m.add_class::<linker::Pool>()?;
    m.add_class::<linker::ClusterIndex>()
}

use crate::retrieval::{BlockerIndex, Entity, Key, Matches};

fn index_error(e: Box<dyn std::error::Error + Send + Sync>) -> PyErr {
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
    #[staticmethod]
    #[pyo3(signature=(path,cache_mb=256,memory_forward=false))]
    fn open(
        py: Python<'_>,
        path: PathBuf,
        cache_mb: usize,
        memory_forward: bool,
    ) -> PyResult<Self> {
        py.detach(|| BlockerIndex::open(&path, cache_mb, memory_forward))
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
    #[pyo3(signature=(subjects,posting_budget=100,limit=50))]
    fn search_batch(
        &mut self,
        py: Python<'_>,
        subjects: Vec<Entity>,
        posting_budget: usize,
        limit: usize,
    ) -> PyResult<Vec<Matches>> {
        let i = self.inner()?;
        py.detach(|| i.search(&subjects, false, posting_budget, limit))
            .map_err(index_error)
    }
    #[pyo3(signature=(ids,posting_budget=100,limit=50))]
    fn neighbours_batch(
        &mut self,
        py: Python<'_>,
        ids: Vec<String>,
        posting_budget: usize,
        limit: usize,
    ) -> PyResult<Vec<Matches>> {
        let i = self.inner()?;
        py.detach(|| {
            let queries = ids
                .into_iter()
                .map(|id| (id, String::new(), vec![]))
                .collect::<Vec<_>>();
            i.search(&queries, true, posting_budget, limit)
        })
        .map_err(index_error)
    }
    fn close(&mut self, py: Python<'_>) {
        let index = self.0.take();
        py.detach(|| drop(index));
    }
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
