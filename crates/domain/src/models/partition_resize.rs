//! Finalized, prefix-preserving storage migration. The journal precedes truncation;
//! reopening a module completes an interrupted migration before accepting writes.
use super::*;
use irys_types::partition_resize::PartitionResizeState;
use serde::{Deserialize, Serialize};

const RESIZE_JOURNAL: &str = "partition_resize.json";

fn resize_journal_path(config: &Config, path: &Path) -> PathBuf {
    submodule_dir(config, path).join(RESIZE_JOURNAL)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResizeJournal {
    version: u32,
    chain_id: u64,
    activation_height: u64,
    activation_hash: H256,
    old_chunks: u64,
    pub(super) retained_chunks: u64,
}

impl ResizeJournal {
    pub(super) fn new(state: &PartitionResizeState, chain_id: u64) -> Self {
        Self {
            version: 1,
            chain_id,
            activation_height: state.activation_height,
            activation_hash: state.activation_hash,
            old_chunks: state.reference_partition_chunks,
            retained_chunks: state.params.partition_chunks,
        }
    }

    pub(super) fn validate(&self, config: &Config) -> Result<()> {
        ensure!(
            self.version == 1,
            "unsupported partition resize journal version"
        );
        ensure!(
            self.chain_id == config.consensus.chain_id,
            "partition resize journal belongs to another chain"
        );
        ensure!(
            self.old_chunks == config.consensus.num_chunks_in_partition,
            "partition resize journal has different original geometry"
        );
        // Height 0 is valid: Fission can activate at genesis.
        ensure!(
            self.activation_height
                .is_multiple_of(config.consensus.epoch.num_blocks_in_epoch),
            "invalid partition resize activation height"
        );
        ensure!(
            config
                .consensus
                .hardforks
                .fission
                .is_some_and(|r| r.partition_chunks == self.retained_chunks),
            "storage resize journal does not match the configured partition-resize geometry"
        );
        Ok(())
    }
}

impl StorageModule {
    pub fn partition_chunks(&self) -> u64 {
        self.partition_chunks.load(Ordering::Acquire)
    }

    /// Logical geometry may roll back before finality; physical geometry may
    /// not, so after finality the physical bound clamps the logical one: a
    /// chain view that predates the finalized activation must still be able
    /// to start and resync. Ledger mapping waits for matching widths.
    pub fn set_partition_chunks(&self, chunks: u64) -> Result<()> {
        ensure!(
            chunks > 0 && chunks <= self.config.consensus.num_chunks_in_partition,
            "invalid logical partition size"
        );
        let retained = self.retained_chunks.load(Ordering::Acquire);
        let bound = chunks.min(retained);
        // Unchanged widths are the hot path: two atomics, no assignment lock.
        if self.canonical_partition_chunks.load(Ordering::Acquire) == chunks
            && self.partition_chunks.load(Ordering::Acquire) == bound
        {
            return Ok(());
        }
        // The write lock covers the swap and the bump. A reader that holds
        // the read lock sees either the old pair or the new pair, never a
        // new width at the old generation.
        let mut state = self.assignment_state.write().unwrap();
        let canonical_prev = self
            .canonical_partition_chunks
            .swap(chunks, Ordering::AcqRel);
        let previous = self.partition_chunks.swap(bound, Ordering::AcqRel);
        if bound > previous {
            // A branch without the activation became canonical. The suffix
            // hidden by the smaller bound was never packed; the storage-module
            // service picks it up with `take_regrown_suffix`.
            self.regrown_from.fetch_min(previous, Ordering::AcqRel);
        }
        if canonical_prev != chunks || previous != bound {
            state.bump();
        }
        Ok(())
    }

    /// The suffix re-exposed since the last call, clipped to the bound now in
    /// force. `None` when the bound has not grown, or shrank back over it.
    pub fn take_regrown_suffix(&self) -> Option<Interval<PartitionChunkOffset>> {
        let from = self.regrown_from.swap(u64::MAX, Ordering::AcqRel);
        let end = self.partition_chunks().checked_sub(1)?;
        if from > end {
            return None;
        }
        Some(ii(
            PartitionChunkOffset(u32::try_from(from).ok()?),
            PartitionChunkOffset(u32::try_from(end).ok()?),
        ))
    }

    /// `false` past the logical partition end or the retained physical end.
    /// Writers check this under `pending_writes`, which the truncation holds
    /// while it moves the bound.
    pub(super) fn offset_in_partition(&self, offset: PartitionChunkOffset) -> bool {
        let offset = u64::from(offset.0);
        offset < self.partition_chunks() && offset < self.retained_chunks.load(Ordering::Acquire)
    }

    /// Ascending spans clipped to the logical partition. A module at its
    /// configured size returns the spans unchanged.
    pub(super) fn clamp_spans_to_partition(
        &self,
        spans: Vec<Interval<PartitionChunkOffset>>,
    ) -> Vec<Interval<PartitionChunkOffset>> {
        let chunks = self.partition_chunks();
        if chunks >= self.config.consensus.num_chunks_in_partition {
            return spans;
        }
        let limit = u32::try_from(chunks).unwrap_or(u32::MAX);
        spans
            .into_iter()
            .filter(|span| span.start().0 < limit)
            .map(|span| {
                ii(
                    span.start(),
                    PartitionChunkOffset(span.end().0.min(limit - 1)),
                )
            })
            .collect()
    }

    /// `submodule` clipped to the retained physical prefix. `None` when a
    /// finalized resize truncated it away entirely.
    pub(super) fn retained_span(
        &self,
        submodule: Interval<PartitionChunkOffset>,
    ) -> Option<Interval<PartitionChunkOffset>> {
        let retained = self.retained_chunks.load(Ordering::Acquire);
        if u64::from(submodule.start().0) >= retained {
            return None;
        }
        let last = u32::try_from(retained - 1).unwrap_or(u32::MAX);
        Some(ii(
            submodule.start(),
            PartitionChunkOffset(submodule.end().0.min(last)),
        ))
    }

    fn resize_journal(&self) -> Result<PathBuf> {
        let (_, submodule) = self
            .submodules
            .first_key_value()
            .ok_or_eyre("module has no submodules")?;
        Ok(resize_journal_path(&self.config, &submodule.path))
    }

    pub(super) fn read_resize_journal(
        info: &StorageModuleInfo,
        config: &Config,
    ) -> Result<Option<ResizeJournal>> {
        let (_, path) = info
            .submodules
            .iter()
            .min_by_key(|(range, _)| *range.start())
            .ok_or_eyre("module has no submodules")?;
        let path = resize_journal_path(config, path);
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let journal: ResizeJournal = serde_json::from_slice(&bytes)?;
        journal.validate(config)?;
        Ok(Some(journal))
    }

    /// Caller must establish finality. The record binds every retry to that
    /// activation; recovery uses the same record committed before truncation.
    /// Returns whether this call completed a migration rather than finding it done.
    pub fn finalize_partition_resize(&self, state: &PartitionResizeState) -> Result<bool> {
        let changed = self
            .resume_partition_resize(ResizeJournal::new(state, self.config.consensus.chain_id))?;
        self.set_partition_chunks(state.params.partition_chunks)?;
        Ok(changed)
    }

    pub(super) fn resume_partition_resize(&self, journal: ResizeJournal) -> Result<bool> {
        journal.validate(&self.config)?;
        let mut completed = self.resize_complete.lock().unwrap();
        if let Some(previous) = *completed {
            ensure!(
                previous == journal,
                "partition was resized for a different activation"
            );
            return Ok(false);
        }
        self.truncate_finalized_partition(journal)?;
        *completed = Some(journal);
        Ok(true)
    }

    /// Caller must establish that the activation block is finalized on this branch.
    ///
    /// Same lock order as [`Self::reset`]: `sync_in_progress` for the whole
    /// call, then `pending_writes`, then the interval map. Holding
    /// `sync_in_progress` keeps a durable point, and the lane flush that takes
    /// it, from writing between the bound move and the truncate. Interval
    /// files are written here, not through the lane, for the same reason.
    fn truncate_finalized_partition(&self, record: ResizeJournal) -> Result<()> {
        let chunks = record.retained_chunks;
        ensure!(
            chunks > 0 && chunks <= self.retained_chunks.load(Ordering::Acquire),
            "invalid physical partition shrink"
        );
        // The logical width change takes the assignment lock and bumps. This
        // function takes `sync_in_progress` next, and that lock is taken after
        // the assignment lock, so truncation does not take the assignment lock.
        // Truncation never writes the logical widths. The logical change owns
        // them, under the assignment lock, with a bump.
        let logical = self.partition_chunks.load(Ordering::Acquire);
        let canonical = self.canonical_partition_chunks.load(Ordering::Acquire);
        ensure!(
            logical == chunks && canonical == chunks,
            "physical truncation requires logical widths {logical} and {canonical} to already equal {chunks}"
        );
        let bound = PartitionChunkOffset(u32::try_from(chunks)?);
        let _sync = self.lock_sync();
        let journal_path = self.resize_journal()?;
        match fs::read(&journal_path) {
            Ok(bytes) => ensure!(
                serde_json::from_slice::<ResizeJournal>(&bytes)? == record,
                "partition resize journal has a different activation"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let mut journal = get_atomic_file(journal_path)?;
        journal.write_all(&serde_json::to_vec(&record)?)?;
        journal.commit()?;

        // Move the bound under the pending lock writers check it under, and
        // bump the generation so a packed write that captured the old one
        // does not commit. Queued bytes past the bound are dropped.
        {
            let mut pending = self.pending_writes.write().unwrap();
            self.index_write_generation.fetch_add(1, Ordering::SeqCst);
            self.retained_chunks.store(chunks, Ordering::Release);
            pending.chunks.retain(|offset, _| *offset < bound);
            pending.occupancy.retain(|offset, _| *offset < bound);
            pending.priorities.retain(|offset, _| *offset < bound);
            pending.queued_at.retain(|offset, _| *offset < bound);
            pending.pwrite_at.retain(|offset, _| *offset < bound);
            pending.proofs.retain(|offset, _| *offset < bound);
            pending.written_ahead.retain(|offset, _| *offset < bound);
            self.entropy_cache.lock().unwrap().clear();
        }
        recover_mutex(&self.crc_suspects).retain(|offset| *offset < bound);
        recover_mutex(&self.crc_repairs).retain(|offset| *offset < bound);
        self.fail_queued_sweeps();
        if self.crc_gap_offset.load(Ordering::SeqCst) >= chunks {
            self.clear_crc_gap();
            self.crc_scan_done.store(false, Ordering::SeqCst);
        }

        // Persist prefix status before cutting bytes. A crash at either point
        // is completed from the journal on reopen, without resetting packing.
        {
            let mut intervals = self.intervals.write().unwrap();
            let _ = intervals
                .cut(ii(bound, PartitionChunkOffset(u32::MAX)))
                .collect::<Vec<_>>();
        }
        // Publish the epoch with the mask clear, as `reset` does, so a rewrite
        // that snapshotted the pre-cut map does not restore the suffix.
        {
            let mut disk = self.lock_interval_disk();
            self.interval_image_epoch.fetch_add(1, Ordering::SeqCst);
            disk.mask = IntervalMask::new();
            disk.dirty.clear();
        }
        self.persist_intervals_authoritative(true)?;
        let chunk_size = self.config.consensus.chunk_size;
        for (range, submodule) in self.submodules.iter() {
            // A submodule wholly past the bound keeps an empty interval file:
            // an empty slice would otherwise be stored as `Uninitialized`.
            if range.start() >= bound {
                let path = recover_mutex(&submodule.intervals_file).clone();
                let empty = StorageIntervals::new();
                let mut file = get_atomic_file(&path)?;
                file.write_all(serde_json::to_string(&empty)?.as_bytes())?;
                file.commit()?;
                Self::splice_interval_slice(&mut self.lock_interval_disk().written, *range, &empty);
            }
            // Presence, checksum, and coverage rows past the bound name bytes
            // that are about to be cut.
            if range.end() >= bound {
                let suffix = [(range.start().max(bound), range.end())];
                submodule.db.drop_presence_in_ranges(&suffix)?;
                submodule
                    .db
                    .drop_uninitialized_coverage(&suffix, chunk_size)?;
            }
            let keep = chunks
                .saturating_sub(u64::from(range.start().0))
                .min(u64::from(range.end().0) - u64::from(range.start().0) + 1);
            let _exclusive = submodule.file.lock().unwrap();
            let file = submodule.file.file();
            let length = keep
                .checked_mul(chunk_size)
                .ok_or_eyre("partition byte length overflow")?;
            // Sparse/partially packed files must not grow during a shrink.
            if file.metadata()?.len() > length {
                file.set_len(length)?;
            }
            file.sync_all()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_testing_utils::TempDirBuilder;
    use irys_types::{NodeConfig, UnixTimestamp, hardfork_config::Fission};

    #[test]
    fn partition_resize_preserves_prefix_and_resumes_interrupted_shrink() -> Result<()> {
        for interrupted in [false, true] {
            let dir = TempDirBuilder::new().prefix("partition_resize").build();
            let mut node = NodeConfig::testing();
            node.base_directory = dir.path().to_path_buf();
            let c = node.consensus.get_mut();
            c.chunk_size = 32;
            c.num_chunks_in_partition = 10;
            c.hardforks.fission = Some(Fission {
                activation_timestamp: UnixTimestamp::from_secs(0),
                partition_chunks: 4,
                recall_chunks: 1,
                target_ingress_bytes_per_second: 1,
                minimum_partition_ids: 0,
                entropy_packing_iterations: c.entropy_packing_iterations,
                activation_difficulty: None,
            });
            let config = Config::new_with_random_peer_id(node);
            let state = PartitionResizeState {
                params: config.consensus.hardforks.fission.unwrap(),
                activation_height: config.consensus.epoch.num_blocks_in_epoch,
                activation_hash: H256::repeat_byte(7),
                sampling_origin: 2,
                preserved_id_floor: 3,
                reference_partition_chunks: 10,
            };
            let info = StorageModuleInfo {
                id: 0,
                partition_assignment: Some(irys_types::partition::PartitionAssignment {
                    partition_hash: H256::repeat_byte(1),
                    miner_address: config.node_config.miner_address(),
                    ledger_id: Some(DataLedger::Submit.into()),
                    slot_index: Some(1),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &config.consensus,
                    ),
                }),
                submodules: vec![
                    (partition_chunk_offset_ii!(0, 2), "a".into()),
                    (partition_chunk_offset_ii!(3, 6), "b".into()),
                    (partition_chunk_offset_ii!(7, 9), "c".into()),
                ],
            };
            let module = StorageModule::new(&info, &config)?;
            module.set_partition_chunks(4)?;
            assert_eq!(module.reset()?, partition_chunk_offset_ii!(0, 3));
            module.set_partition_chunks(10)?;
            for offset in 0..10 {
                assert!(module.write_chunk(
                    PartitionChunkOffset(offset),
                    vec![offset as u8; 32],
                    ChunkType::Entropy
                ));
            }
            module.force_sync_pending_chunks()?;
            let packing = fs::read(dir.path().join("a").join(PACKING_PARAMS_FILE_NAME))?;
            module.set_partition_chunks(4)?;
            // Before finality a reorg can restore the full packed extent.
            module.set_partition_chunks(10)?;
            assert_eq!(
                module.read_chunks(partition_chunk_offset_ii!(9, 9))?.len(),
                1
            );
            if interrupted {
                // Simulate death after journal commit but before interval/file truncation.
                fs::write(
                    module.resize_journal()?,
                    serde_json::to_vec(&ResizeJournal::new(&state, config.consensus.chain_id))?,
                )?;
            } else {
                // A previously queued packing write cannot regrow the tail.
                assert!(module.write_chunk(
                    PartitionChunkOffset(9),
                    vec![99; 32],
                    ChunkType::Entropy
                ));
                // Finality applies the logical width before the physical cut.
                module.set_partition_chunks(4)?;
                module.finalize_partition_resize(&state)?;
                assert!(!module.write_chunk(
                    PartitionChunkOffset(9),
                    vec![99; 32],
                    ChunkType::Entropy
                ));
                module.force_sync_pending_chunks()?;
                // After finality the physical bound clamps a pre-activation view.
                module.set_partition_chunks(10)?;
                assert_eq!(module.partition_chunks(), 4);
            }
            drop(module);
            let reopened = StorageModule::new(&info, &config)?;
            reopened.finalize_partition_resize(&state)?;
            let mut other = state;
            other.activation_hash = H256::repeat_byte(8);
            assert!(reopened.finalize_partition_resize(&other).is_err());
            assert_eq!(reopened.partition_assignment(), info.partition_assignment);
            assert_eq!(reopened.partition_chunks(), 4);
            assert_eq!(
                reopened.get_intervals(ChunkType::Entropy),
                vec![partition_chunk_offset_ii!(0, 3)]
            );
            let chunks = reopened.read_chunks(partition_chunk_offset_ii!(0, 3))?;
            for offset in 0..4 {
                assert_eq!(
                    chunks.get(&PartitionChunkOffset(offset)).unwrap().0,
                    vec![offset as u8; 32]
                );
            }
            for (path, length) in [("a", 96), ("b", 32), ("c", 0)] {
                assert_eq!(
                    fs::metadata(dir.path().join(path).join("chunks.dat"))?.len(),
                    length
                );
            }
            assert_eq!(
                fs::read(dir.path().join("a").join(PACKING_PARAMS_FILE_NAME))?,
                packing
            );
            assert!(reopened.contains_offset(LedgerChunkOffset::from(4)));
            assert!(!reopened.contains_offset(LedgerChunkOffset::from(8)));
            reopened.set_partition_chunks(10)?;
            assert!(reopened.get_storage_module_ledger_offsets().is_err());
            assert!(
                reopened
                    .make_range_partition_relative(LedgerChunkRange(ledger_chunk_offset_ie!(4, 8)))
                    .is_err()
            );
            assert!(
                reopened
                    .make_offset_partition_relative(LedgerChunkOffset::from(4))
                    .is_err()
            );
            assert!(!reopened.contains_offset(LedgerChunkOffset::from(4)));
            assert!(!reopened.contains_offset(LedgerChunkOffset::from(10)));
            assert!(reopened.offset_in_partition(PartitionChunkOffset(3)));
            assert!(!reopened.offset_in_partition(PartitionChunkOffset(4)));
            reopened.set_partition_chunks(4)?;
            assert_eq!(
                reopened.get_storage_module_ledger_offsets()?.0,
                ledger_chunk_offset_ie!(4, 8)
            );
            reopened.set_partition_chunks(10)?;
            assert!(!reopened.finalize_partition_resize(&state)?);
            assert_eq!(
                reopened.get_storage_module_ledger_offsets()?.0,
                ledger_chunk_offset_ie!(4, 8)
            );
        }
        Ok(())
    }

    #[test]
    fn fresh_module_opened_after_finalized_resize_allocates_only_resized_prefix() -> Result<()> {
        let dir = TempDirBuilder::new()
            .prefix("partition_resize_fresh")
            .build();
        let mut node = NodeConfig::testing();
        node.base_directory = dir.path().to_path_buf();
        let c = node.consensus.get_mut();
        c.chunk_size = 32;
        c.num_chunks_in_partition = 10;
        c.hardforks.fission = Some(Fission {
            activation_timestamp: UnixTimestamp::from_secs(0),
            partition_chunks: 4,
            recall_chunks: 1,
            target_ingress_bytes_per_second: 1,
            minimum_partition_ids: 0,
            entropy_packing_iterations: c.entropy_packing_iterations,
            activation_difficulty: None,
        });
        let config = Config::new_with_random_peer_id(node);
        let state = PartitionResizeState {
            params: config.consensus.hardforks.fission.unwrap(),
            activation_height: config.consensus.epoch.num_blocks_in_epoch,
            activation_hash: H256::repeat_byte(7),
            sampling_origin: 2,
            preserved_id_floor: 3,
            reference_partition_chunks: 10,
        };
        let info = StorageModuleInfo {
            id: 0,
            partition_assignment: None,
            submodules: vec![
                (partition_chunk_offset_ii!(0, 2), "a".into()),
                (partition_chunk_offset_ii!(3, 6), "b".into()),
                (partition_chunk_offset_ii!(7, 9), "c".into()),
            ],
        };
        let module = StorageModule::new_with_finalized_resize(&info, &config, Some(state))?;
        assert_eq!(module.partition_chunks(), 4);
        assert_eq!(
            module.get_intervals(ChunkType::Uninitialized),
            vec![partition_chunk_offset_ii!(0, 3)]
        );
        assert!(dir.path().join("a").join(RESIZE_JOURNAL).exists());
        for (path, length) in [("a", 96), ("b", 32), ("c", 0)] {
            assert_eq!(
                fs::metadata(dir.path().join(path).join("chunks.dat"))?.len(),
                length
            );
        }
        // Finalizing again is a no-op; a conflicting activation is rejected.
        assert!(!module.finalize_partition_resize(&state)?);
        drop(module);
        let mut other = state;
        other.activation_hash = H256::repeat_byte(8);
        assert!(StorageModule::new_with_finalized_resize(&info, &config, Some(other)).is_err());
        Ok(())
    }

    /// Physical truncation stores the retained width and cuts files. It must
    /// refuse while the logical widths still name the pre-shrink partition,
    /// and it must keep today's prefix once those widths already name the target.
    #[test]
    fn truncation_refuses_until_logical_widths_match() -> Result<()> {
        let dir = TempDirBuilder::new()
            .prefix("partition_resize_widths")
            .build();
        let mut node = NodeConfig::testing();
        node.base_directory = dir.path().to_path_buf();
        let c = node.consensus.get_mut();
        c.chunk_size = 32;
        c.num_chunks_in_partition = 10;
        c.hardforks.fission = Some(Fission {
            activation_timestamp: UnixTimestamp::from_secs(0),
            partition_chunks: 4,
            recall_chunks: 1,
            target_ingress_bytes_per_second: 1,
            minimum_partition_ids: 0,
            entropy_packing_iterations: c.entropy_packing_iterations,
            activation_difficulty: None,
        });
        let config = Config::new_with_random_peer_id(node);
        let state = PartitionResizeState {
            params: config.consensus.hardforks.fission.unwrap(),
            activation_height: config.consensus.epoch.num_blocks_in_epoch,
            activation_hash: H256::repeat_byte(7),
            sampling_origin: 2,
            preserved_id_floor: 3,
            reference_partition_chunks: 10,
        };
        let info = StorageModuleInfo {
            id: 0,
            partition_assignment: Some(irys_types::partition::PartitionAssignment {
                partition_hash: H256::repeat_byte(1),
                miner_address: config.node_config.miner_address(),
                ledger_id: Some(DataLedger::Submit.into()),
                slot_index: Some(1),
                packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
            }),
            submodules: vec![
                (partition_chunk_offset_ii!(0, 2), "a".into()),
                (partition_chunk_offset_ii!(3, 6), "b".into()),
                (partition_chunk_offset_ii!(7, 9), "c".into()),
            ],
        };
        let module = StorageModule::new(&info, &config)?;
        for offset in 0..10 {
            eyre::ensure!(
                module.write_chunk(
                    PartitionChunkOffset(offset),
                    vec![offset as u8; 32],
                    ChunkType::Entropy
                ),
                "fixture failed to queue offset {offset}"
            );
        }
        module.force_sync_pending_chunks()?;

        let logical = module.partition_chunks();
        let canonical = module.canonical_partition_chunks.load(Ordering::Acquire);
        let retained = module.retained_chunks.load(Ordering::Acquire);
        let mut files = [0_u64; 3];
        for (index, name) in ["a", "b", "c"].into_iter().enumerate() {
            files[index] = fs::metadata(dir.path().join(name).join("chunks.dat"))?.len();
        }

        let refused = module.finalize_partition_resize(&state);
        eyre::ensure!(
            refused.as_ref().is_err_and(|error| {
                error
                    .to_string()
                    .contains("physical truncation requires logical widths")
            }),
            "truncation without a logical shrink must refuse, got {refused:?}"
        );
        eyre::ensure!(
            module.partition_chunks() == logical
                && module.canonical_partition_chunks.load(Ordering::Acquire) == canonical
                && module.retained_chunks.load(Ordering::Acquire) == retained,
            "a refused truncation changed the widths"
        );
        eyre::ensure!(
            module.resize_complete.lock().unwrap().is_none(),
            "a refused truncation recorded the resize as complete"
        );
        eyre::ensure!(
            !module.resize_journal()?.exists(),
            "a refused truncation wrote the resize journal"
        );
        for (index, name) in ["a", "b", "c"].into_iter().enumerate() {
            let length = fs::metadata(dir.path().join(name).join("chunks.dat"))?.len();
            eyre::ensure!(
                length == files[index],
                "a refused truncation changed {name} from {} bytes to {length}",
                files[index]
            );
        }
        eyre::ensure!(
            module.read_chunks(partition_chunk_offset_ii!(9, 9))?.len() == 1,
            "a refused truncation dropped the suffix"
        );

        module.set_partition_chunks(4)?;
        eyre::ensure!(
            module.finalize_partition_resize(&state)?,
            "truncation after the logical shrink must complete"
        );
        eyre::ensure!(
            module.partition_chunks() == 4
                && module.canonical_partition_chunks.load(Ordering::Acquire) == 4
                && module.retained_chunks.load(Ordering::Acquire) == 4,
            "widths after the logical shrink and truncation are not the target"
        );
        eyre::ensure!(
            module.get_intervals(ChunkType::Entropy) == vec![partition_chunk_offset_ii!(0, 3)],
            "truncation did not keep only the prefix interval: {:?}",
            module.get_intervals(ChunkType::Entropy)
        );
        for (name, length) in [("a", 96_u64), ("b", 32), ("c", 0)] {
            eyre::ensure!(
                fs::metadata(dir.path().join(name).join("chunks.dat"))?.len() == length,
                "{name} is not {length} bytes after truncation"
            );
        }
        let prefix = module.read_chunks(partition_chunk_offset_ii!(0, 0))?;
        eyre::ensure!(
            prefix
                .get(&PartitionChunkOffset(0))
                .is_some_and(|chunk| chunk.0 == vec![0_u8; 32]),
            "truncation changed the retained prefix"
        );
        Ok(())
    }

    /// A drive packed under the legacy size, with no resize journal, opened on
    /// a chain whose genesis is activation block E: the activation is already
    /// final, so the open writes the journal and keeps only the packed prefix.
    #[test]
    fn packed_drive_without_journal_is_resized_by_genesis_activation() -> Result<()> {
        let dir = TempDirBuilder::new()
            .prefix("partition_resize_genesis")
            .build();
        let mut node = NodeConfig::testing();
        node.base_directory = dir.path().to_path_buf();
        let c = node.consensus.get_mut();
        c.chunk_size = 32;
        c.num_chunks_in_partition = 10;
        c.hardforks.fission = Some(Fission {
            activation_timestamp: UnixTimestamp::from_secs(0),
            partition_chunks: 4,
            recall_chunks: 1,
            target_ingress_bytes_per_second: 1,
            minimum_partition_ids: 0,
            entropy_packing_iterations: c.entropy_packing_iterations,
            activation_difficulty: None,
        });
        let config = Config::new_with_random_peer_id(node);
        let state = PartitionResizeState {
            params: config.consensus.hardforks.fission.unwrap(),
            activation_height: 0,
            activation_hash: H256::repeat_byte(7),
            sampling_origin: 1,
            preserved_id_floor: 3,
            reference_partition_chunks: 10,
        };
        let info = StorageModuleInfo {
            id: 0,
            partition_assignment: Some(irys_types::partition::PartitionAssignment {
                partition_hash: H256::repeat_byte(1),
                miner_address: config.node_config.miner_address(),
                ledger_id: None,
                slot_index: None,
                packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
            }),
            submodules: vec![
                (partition_chunk_offset_ii!(0, 4), "a".into()),
                (partition_chunk_offset_ii!(5, 9), "b".into()),
            ],
        };
        let module = StorageModule::new(&info, &config)?;
        for offset in 0..10 {
            assert!(module.write_chunk(
                PartitionChunkOffset(offset),
                vec![offset as u8; 32],
                ChunkType::Entropy
            ));
        }
        module.force_sync_pending_chunks()?;
        drop(module);
        assert!(!dir.path().join("a").join(RESIZE_JOURNAL).exists());

        let module = StorageModule::new_with_finalized_resize(&info, &config, Some(state))?;
        assert_eq!(module.partition_chunks(), 4);
        assert_eq!(
            module.get_intervals(ChunkType::Entropy),
            vec![partition_chunk_offset_ii!(0, 3)]
        );
        let chunks = module.read_chunks(partition_chunk_offset_ii!(0, 3))?;
        for offset in 0..4 {
            assert_eq!(
                chunks.get(&PartitionChunkOffset(offset)).unwrap().0,
                vec![offset as u8; 32]
            );
        }
        for (path, length) in [("a", 128), ("b", 0)] {
            assert_eq!(
                fs::metadata(dir.path().join(path).join("chunks.dat"))?.len(),
                length
            );
        }
        drop(module);
        let journal = StorageModule::read_resize_journal(&info, &config)?
            .expect("the open wrote the journal");
        assert_eq!(
            journal,
            ResizeJournal::new(&state, config.consensus.chain_id)
        );
        // A restart finds the migration done.
        let reopened = StorageModule::new_with_finalized_resize(&info, &config, Some(state))?;
        assert!(!reopened.finalize_partition_resize(&state)?);
        assert_eq!(reopened.partition_chunks(), 4);
        Ok(())
    }
}
