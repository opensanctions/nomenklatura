use super::{BlockerIndex, Entity, Fields, Key, Kind, Matches};
use crate::linker::python::ClusterIndex;
use crate::python::index_error;
use crate::store::Selection;
use crate::xref::PairQueue;
use crate::xref::python::PyPairQueue;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use std::collections::HashMap;
use std::path::PathBuf;

/// An entity as Python passes it: the flag that says it is external may be
/// left out, as for the subject of a search, and is then not set.
#[derive(FromPyObject)]
pub(crate) enum Row {
    Flagged(String, String, Vec<Key>, bool),
    Plain(String, String, Vec<Key>),
}

fn entities(rows: Vec<Row>) -> Vec<Entity> {
    let entity = |row| match row {
        Row::Flagged(id, schema, values, external) => (id, schema, values, external),
        Row::Plain(id, schema, values) => (id, schema, values, false),
    };
    rows.into_iter().map(entity).collect()
}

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
    #[pyo3(signature=(path, compatibility, fields, cache_mb=64, range=None, posting_budget=None))]
    fn create(
        py: Python<'_>,
        path: PathBuf,
        compatibility: Vec<Key>,
        fields: HashMap<String, HashMap<String, String>>,
        cache_mb: usize,
        range: Option<Vec<String>>,
        posting_budget: Option<i64>,
    ) -> PyResult<Self> {
        // Zero stands in for any value below one, which the index rejects.
        let budget = posting_budget.map(|b| usize::try_from(b).unwrap_or(0));
        let mut kinds = Fields::new();
        for (schema, props) in fields {
            let kinds = kinds.entry(schema).or_default();
            for (prop, kind) in props {
                let kind = Kind::parse(&kind)
                    .ok_or_else(|| PyValueError::new_err(format!("unknown term kind: {kind}")))?;
                kinds.insert(prop, kind);
            }
        }
        py.detach(|| {
            BlockerIndex::create(
                &path,
                &compatibility,
                kinds,
                cache_mb << 20,
                range.as_deref(),
                budget,
            )
        })
        .map(|i| Self(Some(i)))
        .map_err(index_error)
    }
    fn add_batch(&mut self, py: Python<'_>, rows: Vec<Row>) -> PyResult<()> {
        let i = self.inner()?;
        let rows = entities(rows);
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
    fn stats(&mut self) -> PyResult<HashMap<&'static str, u64>> {
        self.inner()?.stats().map_err(index_error)
    }
    #[pyo3(signature=(subjects, limit=None))]
    fn search_batch(
        &mut self,
        py: Python<'_>,
        subjects: Vec<Row>,
        limit: Option<i64>,
    ) -> PyResult<Vec<Matches>> {
        let index = self.inner()?;
        let subjects = entities(subjects);
        // Zero stands in for any value below one, which the index rejects.
        let limit = limit.map(|l| usize::try_from(l).unwrap_or(0));
        py.detach(|| index.search_batch(&subjects, limit))
            .map_err(index_error)
    }
    /// Turn the index into its queue of pairs, which is read from disk as it
    /// is consumed. The queue takes the index with it, so this object is
    /// closed from then on. `neighbours` is the most pairs any one entity
    /// may appear in, and `sort_mb` the memory pairs are sorted in.
    #[pyo3(signature=(max_pairs, linker, live, skip_qids=false, neighbours=None, sort_mb=256))]
    #[allow(clippy::too_many_arguments)]
    fn queue(
        &mut self,
        py: Python<'_>,
        max_pairs: usize,
        linker: &ClusterIndex,
        live: bool,
        skip_qids: bool,
        neighbours: Option<u16>,
        sort_mb: usize,
    ) -> PyResult<PyPairQueue> {
        self.inner()?.stats().map_err(index_error)?;
        let pool = linker.pool.try_borrow(py)?;
        // Only the linker's state is consulted; the view's filters were
        // applied when the index was built.
        let selection = Selection {
            pool: &pool.0,
            clusters: &linker.clusters,
            live,
            datasets: None,
            external: true,
        };
        let decisions = &linker.decisions;
        let index = self.0.take().unwrap();
        let pairs = py
            .detach(|| {
                index.pair_stream(&selection, decisions, skip_qids, neighbours, sort_mb << 20)
            })
            .map_err(index_error)?;
        Ok(PyPairQueue(PairQueue::lazy(pairs.take(max_pairs))))
    }
    fn close(&mut self, py: Python<'_>) {
        let index = self.0.take();
        py.detach(|| drop(index));
    }
}
