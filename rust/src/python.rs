mod linker;
mod pairs;
use crate::blocker::{PostingIndex, SubjectTerm, Term};
use crate::store::Selection;
use crate::store::python::PyEntityIndex;
pub(crate) use linker::{ClusterIndex, Pool};
use pairs::PairQueue;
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
    #[allow(clippy::too_many_arguments)]
    fn _build_store(
        &mut self,
        py: Python<'_>,
        store: &PyEntityIndex,
        linker: &ClusterIndex,
        live: bool,
        external: bool,
        scope: &[u8],
        metadata: crate::tokenizer::Metadata,
        parts: Vec<Key>,
        experiments: Vec<String>,
    ) -> PyResult<(f64, f64, f64)> {
        let tokenizer = crate::tokenizer::Tokenizer::new(metadata, parts, experiments)
            .map_err(PyValueError::new_err)?;
        let db = store.inner()?;
        let pool = shared_pool(py, store, linker)?;
        let names = &pool.0;
        let selection = Selection {
            clusters: &linker.clusters,
            live,
            external,
            datasets: Some(scope),
        };
        let index = self.inner()?;
        py.detach(|| tokenizer.build(db, names, &selection, index))
            .map_err(index_error)
    }
    fn queue(&mut self, py: Python<'_>, max_pairs: usize) -> PyResult<PairQueue> {
        let index = self.inner()?;
        let pairs = py
            .detach(|| index.top_pairs(max_pairs, 100, 50))
            .map_err(index_error)?;
        Ok(PairQueue::new(pairs))
    }
    #[pyo3(signature=(max_pairs, posting_budget=100, limit=50))]
    fn top_pairs(
        &mut self,
        py: Python<'_>,
        max_pairs: usize,
        posting_budget: usize,
        limit: usize,
    ) -> PyResult<Vec<(String, String, f64)>> {
        let index = self.inner()?;
        py.detach(|| index.top_pairs(max_pairs, posting_budget, limit))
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

fn shared_pool<'py>(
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
