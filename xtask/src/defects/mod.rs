//! Defect catalogue: a curated list of defect classes found and fixed before, and a log of each
//! instance. See `docs/99-reference/defect-catalogue/README.md`.

pub mod catalogue;
pub mod scan;
pub mod trend;

use std::path::PathBuf;

/// The catalogue directory in this checkout.
pub fn default_dir() -> PathBuf {
    crate::util::workspace_root().join(catalogue::CATALOGUE_DIR)
}
