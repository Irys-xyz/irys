//! This crate's integration tests, as one test binary.
//!
//! Cargo builds each `tests/*.rs` file as its own binary, and each one links this crate and all
//! its dependencies again. Add new integration tests as modules here instead.
//!
//! Not here: `../cache_commit_metric_test.rs` sets the process-global meter provider, so it keeps a
//! binary of its own.

mod block_validation_tests;
mod epoch_snapshot_tests;
mod peer_stats_test;
mod vdf_check_boundary;
