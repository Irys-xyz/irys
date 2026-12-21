use dashmap::DashSet;
use irys_database::DatabaseProvider;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_database::{CacheChunkOutcome, cache_chunk_verified, store_signer_chunk_root};
use irys_types::data_tree::Geometry;
use irys_types::{ChunkKey, H256, IrysAddress, UnpackedChunk};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, warn};

const MAX_BATCH_SIZE: usize = 64;

struct PendingChunkWrite {
    chunk: Arc<UnpackedChunk>,
    signer_chunk_root: H256,
    done: oneshot::Sender<Result<CacheChunkOutcome, QueueError>>,
}

/// Async write-behind buffer for chunk MDBX writes.
///
/// Chunks are queued via [`queue_write`] and written in batches on a background
/// task, reducing per-chunk MDBX transaction overhead on the hot ingress path.
/// A [`DashSet`] tracks pending chunk keys so the writer can detect
/// in-flight duplicates without hitting the database.
#[derive(Debug)]
pub(crate) struct ChunkDataWriter {
    tx: mpsc::Sender<PendingChunkWrite>,
    pending_chunk_keys: Arc<DashSet<ChunkKey>>,
    /// Derives each chunk's `ChunkKey`.
    geometry: Geometry,
}

pub(crate) struct QueuedChunkWrite {
    is_duplicate: bool,
    done: oneshot::Receiver<Result<CacheChunkOutcome, QueueError>>,
}

impl QueuedChunkWrite {
    pub(crate) const fn is_duplicate(&self) -> bool {
        self.is_duplicate
    }

    pub(crate) async fn committed(self) -> Result<CacheChunkOutcome, QueueError> {
        self.done.await.map_err(|_| QueueError::ChannelClosed)?
    }
}

impl ChunkDataWriter {
    /// Spawn the background writer on a dedicated OS blocking thread so
    /// synchronous MDBX write transactions and `fdatasync` never stall Tokio
    /// async worker threads.
    pub(crate) fn spawn(
        db: DatabaseProvider,
        address: IrysAddress,
        geometry: Geometry,
        buffer_size: usize,
        runtime_handle: &tokio::runtime::Handle,
    ) -> Self {
        Self::spawn_inner(db, address, geometry, buffer_size, runtime_handle, None)
    }

    fn spawn_inner(
        db: DatabaseProvider,
        address: IrysAddress,
        geometry: Geometry,
        buffer_size: usize,
        _runtime_handle: &tokio::runtime::Handle,
        before_write: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let (tx, rx) = mpsc::channel(buffer_size.max(1));
        let pending_chunk_keys = Arc::new(DashSet::new());

        let writer = BackgroundWriter {
            rx,
            db,
            address,
            geometry,
            pending_chunk_keys: Arc::clone(&pending_chunk_keys),
            before_write,
        };
        if let Err(error) = std::thread::Builder::new()
            .name("chunk-cache-writer".to_string())
            .spawn(move || writer.run_blocking())
        {
            error!(
                ?error,
                "failed to spawn dedicated chunk-cache-writer thread; cache writes will fail with ChannelClosed"
            );
        }

        Self {
            tx,
            pending_chunk_keys,
            geometry,
        }
    }

    /// A writer that runs `before_write` after it builds the batch and before
    /// the cache transaction. Tests use it to drop a cache row in that window.
    #[cfg(test)]
    pub(super) fn spawn_with_before_write_for_test(
        db: DatabaseProvider,
        address: IrysAddress,
        geometry: Geometry,
        buffer_size: usize,
        runtime_handle: &tokio::runtime::Handle,
        before_write: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self::spawn_inner(
            db,
            address,
            geometry,
            buffer_size,
            runtime_handle,
            Some(before_write),
        )
    }

    /// A writer whose channel is already closed, so `queue_write` fails before
    /// any cache batch exists.
    #[cfg(test)]
    pub(super) fn closed_for_test() -> Self {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        Self {
            tx,
            pending_chunk_keys: Arc::new(DashSet::new()),
            geometry: Geometry::TESTING,
        }
    }

    /// Queue a validated chunk with its precomputed `signer_chunk_root` and
    /// return its exact batch-commit acknowledgement.
    ///
    /// Callers compute `signer_chunk_root` off-reactor alongside chunk proof
    /// verification (while the 256 KiB chunk is warm in L2 cache) so the
    /// dedicated MDBX writer thread stays purely I/O-bound and never stalls
    /// group commits on serial SHA-256 hashing.
    pub(crate) async fn queue_write(
        &self,
        chunk: Arc<UnpackedChunk>,
        signer_chunk_root: H256,
    ) -> Result<QueuedChunkWrite, QueueError> {
        let chunk_key = chunk.chunk_key(&self.geometry);
        let is_duplicate = !self.pending_chunk_keys.insert(chunk_key);
        let (done_tx, done_rx) = oneshot::channel();
        if self
            .tx
            .send(PendingChunkWrite {
                chunk,
                signer_chunk_root,
                done: done_tx,
            })
            .await
            .is_err()
        {
            self.pending_chunk_keys.remove(&chunk_key);
            return Err(QueueError::ChannelClosed);
        }
        Ok(QueuedChunkWrite {
            is_duplicate,
            done: done_rx,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(crate) enum QueueError {
    #[error("writer channel closed")]
    ChannelClosed,
    #[error("batch write failed")]
    WriteFailed,
}

struct BackgroundWriter {
    rx: mpsc::Receiver<PendingChunkWrite>,
    db: DatabaseProvider,
    address: IrysAddress,
    /// Derives each chunk's `data_commitment`, the cache key.
    geometry: Geometry,
    pending_chunk_keys: Arc<DashSet<ChunkKey>>,
    before_write: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl BackgroundWriter {
    fn run_blocking(mut self) {
        let mut batch: Vec<PendingChunkWrite> = Vec::with_capacity(MAX_BATCH_SIZE);

        while let Some(write) = self.rx.blocking_recv() {
            batch.push(write);
            while batch.len() < MAX_BATCH_SIZE {
                let Ok(write) = self.rx.try_recv() else { break };
                batch.push(write);
            }
            if let Err(e) = self.commit_batch(&mut batch) {
                error!("ChunkDataWriter auto-drain write failed: {:?}", e);
            }
        }
        debug!("ChunkDataWriter channel closed, committing remaining writes");
        if let Err(e) = self.commit_batch(&mut batch) {
            error!("ChunkDataWriter shutdown-drain write failed: {:?}", e);
        }
    }

    /// Commits one batch and reports each item's transaction outcome to its
    /// exact caller. A transaction failure still reaches every batch member.
    fn commit_batch(&self, batch: &mut Vec<PendingChunkWrite>) -> Result<(), QueueError> {
        if batch.is_empty() {
            return Ok(());
        }
        match self.write_batch(batch) {
            Ok(outcomes) => {
                debug_assert_eq!(
                    outcomes.len(),
                    batch.len(),
                    "cache outcome count must match batch size"
                );
                for (pending, outcome) in batch.drain(..).zip(outcomes) {
                    let _ = pending.done.send(Ok(outcome));
                }
                Ok(())
            }
            Err(error) => {
                for pending in batch.drain(..) {
                    let _ = pending.done.send(Err(error));
                }
                Err(error)
            }
        }
    }

    #[tracing::instrument(level = "trace", skip_all, fields(batch_size = batch.len()))]
    fn write_batch(
        &self,
        batch: &[PendingChunkWrite],
    ) -> Result<Vec<CacheChunkOutcome>, QueueError> {
        let chunk_keys: Vec<ChunkKey> = batch
            .iter()
            .map(|pending| pending.chunk.chunk_key(&self.geometry))
            .collect();

        // Tests use this point to drop a commitment after ingress read it
        // and before the cache transaction rechecks it.
        if let Some(before_write) = &self.before_write {
            before_write();
        }

        let result = self.db.update_cache_eyre(|tx| {
            let mut written = 0_usize;
            let mut outcomes = Vec::with_capacity(batch.len());
            for (pending, chunk_key) in batch.iter().zip(&chunk_keys) {
                let outcome = cache_chunk_verified(tx, &pending.chunk, &self.geometry)
                    .inspect_err(|e| {
                        error!(
                            "Failed to cache chunk {} of {}: {:?}",
                            chunk_key, pending.chunk.data_root, e
                        );
                    })?;
                if outcome == CacheChunkOutcome::DataRootGone {
                    debug!(
                        "Chunk {} of {} has no cache record; caller decides how to handle it",
                        chunk_key, pending.chunk.data_root
                    );
                } else {
                    if outcome == CacheChunkOutcome::Duplicate {
                        warn!(
                            "Duplicate chunk {} of {} in write-behind batch",
                            chunk_key, pending.chunk.data_root
                        );
                    } else {
                        written += 1;
                    }
                    store_signer_chunk_root(
                        tx,
                        pending.chunk.data_commitment(&self.geometry),
                        self.address,
                        pending.chunk.tx_offset,
                        pending.signer_chunk_root,
                    )?;
                }
                outcomes.push(outcome);
            }
            Ok((written, outcomes))
        });

        for chunk_key in &chunk_keys {
            self.pending_chunk_keys.remove(chunk_key);
        }

        result
            .map(|(written, outcomes)| {
                debug!(
                    "ChunkDataWriter committed batch of {} ({} written)",
                    batch.len(),
                    written
                );
                outcomes
            })
            .map_err(|e| {
                error!("ChunkDataWriter batch transaction failed: {:?}", e);
                QueueError::WriteFailed
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_database::{
        CacheChunkOutcome, DatabaseProviderTestExt as _, cached_chunk_by_chunk_offset,
        cached_ingress_chunk_root, complete_ingress_chunk_roots, db_cache::CachedDataRoot,
        tables::CachedDataRoots,
    };
    use irys_testing_utils::TempDirBuilder;
    use irys_types::DataRoot;
    use irys_types::{Base64, H256, TxChunkOffset, generate_signer_chunk_root};

    /// Queue identity includes the commitment and chunk index.
    /// The same dummy proof in this fixture does not merge two indices.
    #[tokio::test]
    async fn two_indices_with_identical_proof_bytes_are_both_queued() {
        // No consumer: entries stay pending, so the duplicate flag is deterministic.
        let (tx, _rx) = mpsc::channel(4);
        let writer = ChunkDataWriter {
            tx,
            pending_chunk_keys: Arc::new(DashSet::new()),
            geometry: Geometry::TESTING,
        };
        let chunk_at = |index: u32| {
            Arc::new(UnpackedChunk {
                data_root: DataRoot(H256([0x61; 32])),
                data_size: 16,
                data_path: Base64(vec![1, 2, 3]),
                bytes: Base64(vec![9_u8; 8]),
                tx_offset: TxChunkOffset::from(index),
            })
        };

        let first = writer.queue_write(chunk_at(0), H256::zero()).await.unwrap();
        let second = writer.queue_write(chunk_at(1), H256::zero()).await.unwrap();
        assert!(!first.is_duplicate());
        assert!(!second.is_duplicate());
        assert_eq!(writer.pending_chunk_keys.len(), 2);

        let repeat = writer.queue_write(chunk_at(1), H256::zero()).await.unwrap();
        assert!(repeat.is_duplicate());
    }

    #[test_log::test(tokio::test)]
    async fn validated_leaf_is_persisted_without_a_storage_assignment() -> eyre::Result<()> {
        let dir = TempDirBuilder::new().with_tracing().build();
        let db = DatabaseProvider::for_testing(dir.path(), &dir.path().join("cache"))?;
        let data_root = H256::random();
        let address = IrysAddress::random();
        let tx_offset = TxChunkOffset::from(0_u32);
        // The stored repeat-byte hash intentionally conflicts with the hash
        // generated from these bytes, forcing the whole auto-drained batch to fail.
        let chunk = Arc::new(UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 8,
            data_path: Base64::default(),
            bytes: Base64(vec![7_u8; 8]),
            tx_offset,
        });
        let data_key = chunk.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        let signer_chunk_root = generate_signer_chunk_root(
            &irys_types::data_tree::Geometry::TESTING,
            &chunk.bytes.0,
            address,
        )?;
        db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(
                data_key,
                CachedDataRoot {
                    data_size: 8,
                    block_set: vec![H256::random()],
                    ..Default::default()
                },
            )?;
            Ok(())
        })?;

        let writer = ChunkDataWriter::spawn(
            db.clone(),
            address,
            irys_types::data_tree::Geometry::TESTING,
            8,
            &tokio::runtime::Handle::current(),
        );
        let queued = writer.queue_write(chunk, signer_chunk_root).await?;
        assert!(!queued.is_duplicate());
        assert_eq!(
            queued.committed().await?,
            CacheChunkOutcome::Written,
            "the cache row is present, so the chunk is stored"
        );

        db.view_cache_eyre(|tx| {
            assert!(cached_chunk_by_chunk_offset(tx, data_key, tx_offset)?.is_some());
            let cached_leaf = cached_ingress_chunk_root(tx.inner(), data_key, address, tx_offset)?
                .expect("validated leaf must be stored without any storage assignment");
            assert_eq!(cached_leaf.signer_chunk_root, signer_chunk_root);
            let roots = complete_ingress_chunk_roots(tx.inner(), data_key, address, 8, 8)?
                .expect("complete roots");
            assert_eq!(roots.len(), 1);
            assert_eq!(roots[0].signer_chunk_root, signer_chunk_root);
            Ok(())
        })
    }

    #[test_log::test(tokio::test)]
    async fn every_write_in_a_failed_auto_drain_batch_receives_the_error() -> eyre::Result<()> {
        let dir = TempDirBuilder::new().with_tracing().build();
        let db = DatabaseProvider::for_testing(dir.path(), &dir.path().join("cache"))?;
        let data_root = H256::random();
        let address = IrysAddress::random();
        let tx_offset = TxChunkOffset::from(0_u32);
        let chunk = Arc::new(UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 8,
            data_path: Base64::default(),
            bytes: Base64(vec![7_u8; 8]),
            tx_offset,
        });
        let data_key = chunk.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(
                data_key,
                CachedDataRoot {
                    data_size: 8,
                    block_set: vec![H256::random()],
                    ..Default::default()
                },
            )?;
            store_signer_chunk_root(tx, data_key, address, tx_offset, H256::repeat_byte(9))?;
            Ok(())
        })?;

        let (command_tx, command_rx) = mpsc::channel(4);
        let pending_chunk_keys = Arc::new(DashSet::new());
        let background = BackgroundWriter {
            rx: command_rx,
            db: db.clone(),
            address,
            geometry: irys_types::data_tree::Geometry::TESTING,
            pending_chunk_keys,
            before_write: None,
        };
        let signer_chunk_root = generate_signer_chunk_root(
            &irys_types::data_tree::Geometry::TESTING,
            &chunk.bytes.0,
            address,
        )?;
        let (first_done_tx, first_done_rx) = oneshot::channel();
        let (second_done_tx, second_done_rx) = oneshot::channel();
        for done in [first_done_tx, second_done_tx] {
            command_tx
                .send(PendingChunkWrite {
                    chunk: Arc::clone(&chunk),
                    signer_chunk_root,
                    done,
                })
                .await?;
        }
        drop(command_tx);

        tokio::task::spawn_blocking(move || background.run_blocking()).await?;
        assert_eq!(first_done_rx.await?, Err(QueueError::WriteFailed));
        assert_eq!(second_done_rx.await?, Err(QueueError::WriteFailed));
        db.view_cache_eyre(|tx| {
            assert!(cached_chunk_by_chunk_offset(tx, data_key, tx_offset)?.is_none());
            assert_eq!(
                cached_ingress_chunk_root(tx.inner(), data_key, address, tx_offset)?
                    .expect("pre-existing leaf remains after rollback")
                    .signer_chunk_root,
                H256::repeat_byte(9)
            );
            Ok(())
        })
    }

    /// Reproducible benchmark for 256 KiB chunk ingress (verification +
    /// `ChunkDataWriter` MDBX batch commit + Tokio reactor jitter).
    /// Run with:
    /// `cargo test --profile test-release -p irys-actors bench_concurrent_256k_chunk_ingress -- --ignored --nocapture`
    #[ignore = "performance benchmark"]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bench_concurrent_256k_chunk_ingress() -> eyre::Result<()> {
        use irys_types::data_tree::verify_data_chunk;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::time::{Duration, Instant};

        const NUM_CHUNKS: usize = 256; // 64 MiB total
        let geometry = Geometry::MAINNET;
        let chunk_size = usize::try_from(geometry.chunk_size())?;
        let data_size = u64::try_from(NUM_CHUNKS * chunk_size)?;
        let raw_data: Vec<u8> = (0..NUM_CHUNKS * chunk_size)
            .map(|i| (i.wrapping_mul(31) ^ (i >> 8)) as u8)
            .collect();
        let tree = irys_data_tree::DataTree::from_bytes(geometry, &raw_data)?;
        let data_root = DataRoot(H256::from(*tree.data_root().as_bytes()));
        let address = IrysAddress::random();
        let chunks: Vec<Arc<UnpackedChunk>> = (0..NUM_CHUNKS)
            .map(|i| {
                let start = i * chunk_size;
                let proof = tree.chunk_proof(i as u32).expect("proof");
                Arc::new(UnpackedChunk {
                    data_root,
                    data_size,
                    data_path: Base64(proof.to_vec()),
                    bytes: Base64(raw_data[start..start + chunk_size].to_vec()),
                    tx_offset: TxChunkOffset::from(i as u32),
                })
            })
            .collect();
        let data_key = chunks[0].data_commitment(&geometry);

        // Standalone microbench of generate_signer_chunk_root (256 x 256 KiB).
        let t_leaf = Instant::now();
        let mut leaf_xor = 0_u8;
        for c in &chunks {
            let root = generate_signer_chunk_root(&geometry, &c.bytes.0, address)?;
            leaf_xor ^= root.0[0];
        }
        let leaf_ms = t_leaf.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "SIGNER_LEAF_256x256K: total={leaf_ms:.2} ms ({:.3} ms/chunk, xor={leaf_xor})",
            leaf_ms / NUM_CHUNKS as f64
        );

        for concurrency in [1_usize, 8, 32, 64] {
            let dir = TempDirBuilder::new().prefix("bench_chunk_ingress").build();
            let db = DatabaseProvider::for_testing(dir.path(), &dir.path().join("cache"))?;
            db.update_cache_eyre(|tx| {
                tx.put::<CachedDataRoots>(
                    data_key,
                    CachedDataRoot {
                        data_size,
                        block_set: vec![H256::random()],
                        ..Default::default()
                    },
                )?;
                Ok(())
            })?;
            let writer = Arc::new(ChunkDataWriter::spawn(
                db.clone(),
                address,
                geometry,
                256,
                &tokio::runtime::Handle::current(),
            ));

            // Probe Tokio reactor scheduling jitter while the burst runs.
            let stop_probe = Arc::new(AtomicBool::new(false));
            let max_jitter_us = Arc::new(AtomicU64::new(0));
            let stop_flag = Arc::clone(&stop_probe);
            let jitter_ref = Arc::clone(&max_jitter_us);
            let probe = tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(1));
                let mut prev = Instant::now();
                while !stop_flag.load(Ordering::Relaxed) {
                    interval.tick().await;
                    let now = Instant::now();
                    let elapsed_us = now.duration_since(prev).as_micros() as u64;
                    let jitter = elapsed_us.saturating_sub(1_000);
                    jitter_ref.fetch_max(jitter, Ordering::Relaxed);
                    prev = now;
                }
            });

            let sem = Arc::new(tokio::sync::Semaphore::new(concurrency));
            let started = Instant::now();
            let mut handles = Vec::with_capacity(NUM_CHUNKS);
            for chunk in &chunks {
                let permit = sem.clone().acquire_owned().await?;
                let writer = Arc::clone(&writer);
                let chunk = Arc::clone(chunk);
                handles.push(tokio::spawn(async move {
                    let _permit = permit;
                    verify_data_chunk(
                        &geometry,
                        data_key,
                        data_size,
                        chunk.tx_offset,
                        &chunk.bytes.0,
                        &chunk.data_path.0,
                    )
                    .expect("valid chunk");
                    let signer_chunk_root =
                        generate_signer_chunk_root(&geometry, &chunk.bytes.0, address)
                            .expect("signer chunk root");
                    let queued = writer
                        .queue_write(chunk, signer_chunk_root)
                        .await
                        .expect("queue");
                    let outcome = queued.committed().await.expect("commit");
                    assert_eq!(outcome, CacheChunkOutcome::Written);
                }));
            }
            for h in handles {
                h.await?;
            }
            let elapsed = started.elapsed();
            stop_probe.store(true, Ordering::Relaxed);
            probe.await?;
            let secs = elapsed.as_secs_f64();
            let mib_s = (NUM_CHUNKS as f64 * 0.25) / secs;
            let jitter_ms = max_jitter_us.load(Ordering::Relaxed) as f64 / 1000.0;
            eprintln!(
                "INGRESS_CACHE c={concurrency:>2}: total={:.2} ms throughput={mib_s:.1} MiB/s ({:.0} chunks/s) reactor_max_jitter={jitter_ms:.2} ms",
                secs * 1000.0,
                NUM_CHUNKS as f64 / secs
            );
        }
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn pruned_root_does_not_discard_other_writes_in_the_batch() -> eyre::Result<()> {
        let dir = TempDirBuilder::new().with_tracing().build();
        let db = DatabaseProvider::for_testing(dir.path(), &dir.path().join("cache"))?;
        let geometry = Geometry::TESTING;
        let address = IrysAddress::random();
        let tx_offset = TxChunkOffset::from(0_u32);
        let removed_chunk = Arc::new(UnpackedChunk {
            data_root: DataRoot(H256::random()),
            data_size: 8,
            data_path: Base64::default(),
            bytes: Base64(vec![7_u8; 8]),
            tx_offset,
        });
        let retained_chunk = Arc::new(UnpackedChunk {
            data_root: DataRoot(H256::random()),
            data_size: 8,
            data_path: Base64::default(),
            bytes: Base64(vec![8_u8; 8]),
            tx_offset,
        });
        let removed_key = removed_chunk.data_commitment(&geometry);
        let retained_key = retained_chunk.data_commitment(&geometry);
        db.update_cache_eyre(|tx| {
            for data_key in [removed_key, retained_key] {
                tx.put::<CachedDataRoots>(
                    data_key,
                    CachedDataRoot {
                        data_size: 8,
                        block_set: vec![H256::random()],
                        ..Default::default()
                    },
                )?;
            }
            Ok(())
        })?;

        // Fill the channel before starting the dedicated thread. With a live
        // writer the two sends can legitimately land in different batches.
        let (tx, rx) = mpsc::channel(8);
        let writer = ChunkDataWriter {
            tx,
            pending_chunk_keys: Arc::new(DashSet::new()),
            geometry,
        };
        let removed_root = generate_signer_chunk_root(&geometry, &removed_chunk.bytes.0, address)?;
        let retained_root =
            generate_signer_chunk_root(&geometry, &retained_chunk.bytes.0, address)?;
        let removed = writer.queue_write(removed_chunk, removed_root).await?;
        let retained = writer.queue_write(retained_chunk, retained_root).await?;
        let hook_db = db.clone();
        let background = BackgroundWriter {
            rx,
            db: db.clone(),
            address,
            geometry,
            pending_chunk_keys: Arc::clone(&writer.pending_chunk_keys),
            before_write: Some(Arc::new(move || {
                hook_db
                    .update_cache_eyre(|tx| {
                        tx.delete::<CachedDataRoots>(removed_key, None)?;
                        Ok(())
                    })
                    .expect("remove cached data root before writer transaction");
            })),
        };
        drop(writer);
        tokio::task::spawn_blocking(move || background.run_blocking()).await?;
        assert_eq!(removed.committed().await?, CacheChunkOutcome::DataRootGone);
        assert_eq!(retained.committed().await?, CacheChunkOutcome::Written);

        db.view_cache_eyre(|tx| {
            assert!(cached_chunk_by_chunk_offset(tx, retained_key, tx_offset)?.is_some());
            assert!(
                cached_ingress_chunk_root(tx.inner(), retained_key, address, tx_offset)?.is_some()
            );
            Ok(())
        })
    }
}
