//! This crate's integration tests, as one test binary.
//!
//! Cargo builds each `tests/*.rs` file as its own binary, and each one links this crate and all
//! its dependencies again. Add new integration tests as modules here instead.

mod commitment_signing_tests;
mod dynamic_version_dispatch_tests;
mod solution_hash_order;
mod transaction_signing_versioned_tests;
mod versioned_compact_roundtrip_tests;
mod versioned_json_serde_tests;
