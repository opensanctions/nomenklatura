use super::{EntityIndex, Group, Page, Projection, Selection};
use crate::linker::python::ClusterIndex;
use crate::python::index_error;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

#[pyclass(name = "EntityIndex", module = "nomenklatura._core")]
pub(crate) struct PyEntityIndex {
    index: Option<EntityIndex>,
}

impl PyEntityIndex {
    pub(crate) fn inner(&self) -> PyResult<&EntityIndex> {
        self.index
            .as_ref()
            .ok_or_else(|| PyValueError::new_err("EntityIndex is closed"))
    }
}

#[pymethods]
impl PyEntityIndex {
    #[staticmethod]
    fn build(
        py: Python<'_>,
        path: PathBuf,
        files: Vec<(String, PathBuf)>,
        references: Vec<(String, String)>,
        external: bool,
    ) -> PyResult<u64> {
        py.detach(|| super::build(&path, &files, &references, external))
            .map_err(index_error)
    }

    #[staticmethod]
    fn open(py: Python<'_>, path: PathBuf) -> PyResult<Self> {
        let index = py
            .detach(|| EntityIndex::open(&path))
            .map_err(index_error)?;
        Ok(Self { index: Some(index) })
    }

    #[getter]
    fn external(&self) -> PyResult<bool> {
        Ok(self.inner()?.external())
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
        let pool = linker.pool.try_borrow(py)?;
        let db = self.inner()?;
        let selection = Selection {
            pool: &pool.0,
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
            db.project(&selection, &model, |batch| {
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
    ) -> PyResult<Vec<Group>> {
        let pool = linker.pool.try_borrow(py)?;
        let db = self.inner()?;
        let selection = Selection {
            pool: &pool.0,
            clusters: &linker.clusters,
            live,
            datasets: scope,
            external,
        };
        py.detach(|| db.read_clusters(&ids, &selection))
            .map_err(index_error)
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature=(start, schemata, linker, live, external, scope=None))]
    fn scan(
        &self,
        py: Python<'_>,
        start: u32,
        schemata: Option<Vec<String>>,
        linker: &ClusterIndex,
        live: bool,
        external: bool,
        scope: Option<&[u8]>,
    ) -> PyResult<Page> {
        let pool = linker.pool.try_borrow(py)?;
        let db = self.inner()?;
        let selection = Selection {
            pool: &pool.0,
            clusters: &linker.clusters,
            live,
            datasets: scope,
            external,
        };
        py.detach(|| db.scan(start, schemata.as_deref(), &selection))
            .map_err(index_error)
    }

    #[pyo3(signature=(targets, pos, start, scope=None))]
    fn owners(
        &self,
        py: Python<'_>,
        targets: Vec<String>,
        pos: usize,
        start: u32,
        scope: Option<&[u8]>,
    ) -> PyResult<(usize, u32, Vec<String>)> {
        let db = self.inner()?;
        py.detach(|| db.owners(&targets, pos, start, scope))
            .map_err(index_error)
    }

    fn close(&mut self, py: Python<'_>) {
        let index = self.index.take();
        py.detach(|| drop(index));
    }
}
