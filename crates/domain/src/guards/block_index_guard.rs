use crate::BlockIndex;

/// Read-only wrapper around [`BlockIndex`].
///
/// Since `BlockIndex` is now backed by MDBX (which handles its own
/// concurrency), no `RwLock` is needed.
#[derive(Debug, Clone)]
pub struct BlockIndexReadGuard {
    block_index: BlockIndex,
}

impl BlockIndexReadGuard {
    /// Creates a new `BlockIndexReadGuard`
    pub fn new(block_index: BlockIndex) -> Self {
        Self { block_index }
    }

    /// Returns a reference to the inner `BlockIndex`
    pub fn read(&self) -> &BlockIndex {
        &self.block_index
    }

    /// Returns a clone of the inner `BlockIndex`
    pub fn inner(&self) -> BlockIndex {
        self.block_index.clone()
    }
}
