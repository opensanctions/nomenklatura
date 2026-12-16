use super::{ClusterIndex, PyEntityIndex, index_error, shared_pool};
use crate::judgements::Decision;
use crate::store::{Group, Selection};
use pyo3::prelude::*;
use std::time::{Duration, Instant};
type Pair = (String, String, f64);
type ResolvedPair = (String, Group, String, Group, f64);

/// Only the ranking survives between calls. Resolve against the supplied live
/// index each time so a merge or rollback is visible at the next yield.
#[pyclass(module = "nomenklatura._core")]
pub(super) struct PairQueue {
    pairs: std::vec::IntoIter<Pair>,
    #[pyo3(get)]
    consumed: usize,
    checks: Duration,
    reads: Duration,
}
#[pymethods]
impl PairQueue {
    #[new]
    pub(super) fn new(pairs: Vec<Pair>) -> Self {
        Self {
            pairs: pairs.into_iter(),
            consumed: 0,
            checks: Duration::ZERO,
            reads: Duration::ZERO,
        }
    }
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }
    fn __next__(&mut self) -> Option<Pair> {
        let pair = self.pairs.next()?;
        self.consumed += 1;
        Some(pair)
    }
    fn timings(&self) -> (f64, f64) {
        (self.checks.as_secs_f64(), self.reads.as_secs_f64())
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
        let pool = shared_pool(py, store, linker)?;
        let names = &pool.0;
        let selection = Selection {
            clusters: &linker.clusters,
            live,
            external,
            datasets: Some(scope),
        };
        let decisions = &linker.decisions;
        py.detach(|| {
            while let Some((a, b, score)) = self.__next__() {
                let t = Instant::now();
                let a = selection.canonical(names, &a);
                let b = selection.canonical(names, &b);
                // Identifier format policy belongs to the consumer.
                let decision = decisions.get(names, selection.clusters, a, b, false, true);
                self.checks += t.elapsed();
                if decision != Decision::Unknown {
                    continue;
                }
                let t = Instant::now();
                let ids = [a.to_owned(), b.to_owned()];
                let (mut groups, _) = db.read_clusters(names, &ids, &selection)?;
                // Large clusters may consume the entire read budget alone.
                if groups.len() == 1 {
                    groups.extend(db.read_clusters(names, &ids[1..], &selection)?.0);
                }
                self.reads += t.elapsed();
                let [left, right] = ids;
                let mut groups = groups.into_iter();
                return Ok(Some((
                    left,
                    groups.next().unwrap(),
                    right,
                    groups.next().unwrap(),
                    score,
                )));
            }
            Ok(None)
        })
        .map_err(index_error)
    }
}
