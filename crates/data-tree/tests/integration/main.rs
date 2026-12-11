//! This crate's integration tests, as one test binary.
//!
//! Cargo builds each `tests/*.rs` file as its own binary, and each one links this crate and all
//! its dependencies again. Add new integration tests as modules here instead.

mod ingress_independent;
mod spec_reference;
mod vectors;
