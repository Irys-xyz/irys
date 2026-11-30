//! xtask - development task runner for the Irys project.
//!
//! This crate provides common development tasks like testing, formatting,
//! and code checking.

pub mod build_dups;
pub mod defects;
pub mod failures;
pub mod flaky;
pub mod incremental;
pub mod prune;
mod target_fs;
pub mod util;
