mod linker;
use pyo3::prelude::*;

#[pymodule]
fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<linker::Pool>()?;
    m.add_class::<linker::ClusterIndex>()
}
