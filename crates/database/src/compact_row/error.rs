//! Decode and encode failures for a stored row.
//!
//! The caller maps this to `DatabaseError::Decode` and adds the table and key.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RowError {
    pub reason: &'static str,
}

impl fmt::Display for RowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason)
    }
}

impl std::error::Error for RowError {}

pub(crate) type RowResult<T> = Result<T, RowError>;

pub(crate) fn fail(reason: &'static str) -> RowError {
    RowError { reason }
}

pub(crate) fn err<T>(reason: &'static str) -> RowResult<T> {
    Err(fail(reason))
}
