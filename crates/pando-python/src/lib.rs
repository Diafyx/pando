//! Python bindings for pando: the extension module `pando._pando`.
//!
//! The Python package `pando` (distribution `pando-db`) wraps this module.
//! It has no API yet besides the version.

use pyo3::prelude::*;

/// The extension module. Python imports it as `pando._pando`.
#[pymodule(name = "_pando")]
fn extension(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}
