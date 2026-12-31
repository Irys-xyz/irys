//! Exhaustive checks on the production Fission arithmetic.
#[cfg(kani)]
mod proofs {
    use irys_fission_math::{
        Epoch, Legacy, PoaError, Resize, ValidationError, is_activation_block,
        min_ingress_proof_anchor_height, min_signing_anchor_height, next_block_can_include_anchor,
        poa_fields_are_canonical,
    };

    const RESIZE: Resize = Resize {
        partition_chunks: 14_500_000,
        recall_chunks: 80,
        target_ingress_bytes_per_second: 20_000_000,
        entropy_packing_iterations: 66_000_000,
        activation_difficulty: None,
    };
    const LEGACY: Legacy = Legacy {
        echo_configured: true,
        partition_chunks: 75_534_400,
        recall_chunks: 400,
        max_vdf_steps: 190_000,
        adjustment_interval: 2_000,
        entropy_packing_iterations: 1_000_000,
    };
    const EPOCH: Epoch = Epoch {
        blocks: 7_200,
        block_time: 12,
        chunk_size: 262_144,
    };

    fn byte() -> u64 {
        u64::from(kani::any::<u8>())
    }

    #[kani::proof]
    #[kani::unwind(34)]
    fn fixed_difficulty_rejects_near_maximum() {
        let limbs: [u64; 4] = kani::any();
        let resize = Resize {
            activation_difficulty: Some(limbs),
            ..RESIZE
        };
        let factor = LEGACY.recall_chunks / RESIZE.recall_chunks;
        let min_gap = u128::from(factor).saturating_mul(2);
        let min_gap_u64 = u64::try_from(min_gap).expect("mainnet factor keeps 2*factor in u64");
        let too_close = limbs[1] == u64::MAX
            && limbs[2] == u64::MAX
            && limbs[3] == u64::MAX
            && limbs[0] > u64::MAX - min_gap_u64;
        let expected = if too_close {
            Err(ValidationError::MaximumDifficulty { min_gap, factor })
        } else {
            Ok(())
        };
        assert_eq!(resize.validate(&LEGACY, &EPOCH), expected);
    }

    #[kani::proof]
    fn validation_guarantees_positive_reserve_and_safe_divisors() {
        let resize = Resize {
            partition_chunks: byte(),
            recall_chunks: byte(),
            target_ingress_bytes_per_second: byte(),
            entropy_packing_iterations: kani::any(),
            activation_difficulty: None,
        };
        let legacy = Legacy {
            echo_configured: kani::any(),
            partition_chunks: kani::any(),
            recall_chunks: byte(),
            max_vdf_steps: kani::any(),
            adjustment_interval: kani::any(),
            entropy_packing_iterations: kani::any(),
        };
        let epoch = Epoch {
            blocks: byte(),
            block_time: byte(),
            chunk_size: byte(),
        };
        if resize.validate(&legacy, &epoch).is_ok() {
            assert!(legacy.echo_configured && legacy.adjustment_interval != 0);
            assert!(
                resize.partition_chunks > 0 && resize.partition_chunks <= legacy.partition_chunks
            );
            assert!(resize.recall_chunks > 0 && legacy.recall_chunks / resize.recall_chunks >= 1);
            assert!(resize.entropy_packing_iterations > 0);
            assert!(resize.entropy_packing_iterations >= legacy.entropy_packing_iterations);
            assert!(resize.reserve_chunks(&epoch).expect("validated reserve") >= 1);
        }
    }

    #[kani::proof]
    fn mainnet_reserve_rounds_up_for_every_positive_rate() {
        let rate: u64 = kani::any();
        kani::assume(rate != 0);
        let resize = Resize {
            target_ingress_bytes_per_second: rate,
            ..RESIZE
        };
        let chunks = u128::from(
            resize
                .reserve_chunks(&EPOCH)
                .expect("86,400 seconds is below the chunk size"),
        );
        let bytes = u128::from(rate) * u128::from(EPOCH.blocks) * u128::from(EPOCH.block_time);
        let size = u128::from(EPOCH.chunk_size);
        assert!(chunks > 0);
        assert!(chunks * size >= bytes);
        assert!((chunks - 1) * size < bytes);
    }

    #[kani::proof]
    #[kani::solver(kissat)]
    fn additional_slots_cover_reservations_minimally() {
        let resize = Resize {
            partition_chunks: byte(),
            target_ingress_bytes_per_second: byte(),
            ..RESIZE
        };
        let epoch = Epoch {
            blocks: 1,
            block_time: 1,
            chunk_size: byte(),
        };
        kani::assume(resize.partition_chunks != 0 && epoch.chunk_size != 0);
        let reserved = byte();
        let allocated = byte();
        let extra = resize
            .additional_slots(reserved, allocated, &epoch)
            .expect("byte inputs fit");
        let total = reserved + resize.reserve_chunks(&epoch).expect("byte inputs fit");
        assert!((allocated + extra) * resize.partition_chunks >= total);
        if extra != 0 {
            assert!((allocated + extra - 1) * resize.partition_chunks < total);
        }
    }

    #[kani::proof]
    #[kani::solver(kissat)]
    fn preserved_floor_covers_old_inventory_minimally() {
        let resize = Resize {
            partition_chunks: byte(),
            ..RESIZE
        };
        let old = byte();
        let count = byte();
        kani::assume(resize.partition_chunks > 0 && resize.partition_chunks <= old);
        let floor = resize
            .preserved_id_floor(count, old)
            .expect("byte inputs fit");
        assert!(floor * resize.partition_chunks >= count * old);
        if floor != 0 {
            assert!((floor - 1) * resize.partition_chunks < count * old);
        }
    }

    #[kani::proof]
    fn activation_requires_epoch_and_timestamp() {
        let epoch = byte();
        kani::assume(epoch > 0);
        let height = u64::from(kani::any::<u16>());
        let timestamp = kani::any();
        let fork = kani::any();
        assert_eq!(
            is_activation_block(epoch, height, timestamp, fork),
            height % epoch == 0 && timestamp >= fork
        );
    }

    #[kani::proof]
    fn anchor_survives_migration_and_next_block() {
        let tip: u64 = kani::any();
        let migration = u64::from(kani::any::<u32>());
        let expiry = u64::from(kani::any::<u16>());
        kani::assume(tip >= migration && expiry > migration + 1);
        let anchor = tip - migration;
        assert!(next_block_can_include_anchor(tip, anchor, expiry));
        if expiry > 2 * migration {
            assert!(anchor >= min_signing_anchor_height(tip, migration, expiry));
        }
    }

    #[kani::proof]
    fn anchor_floor_matches_inclusive_expiry() {
        let tip: u64 = kani::any();
        let anchor: u64 = kani::any();
        let expiry: u64 = kani::any();
        let floor = min_ingress_proof_anchor_height(tip.saturating_add(1), expiry);
        assert_eq!(
            next_block_can_include_anchor(tip, anchor, expiry),
            anchor >= floor
        );
    }

    #[kani::proof]
    fn canonical_paths_require_ledger_and_nonempty_pair() {
        let tx: Option<usize> = kani::any();
        let data: Option<usize> = kani::any();
        let ledger = kani::any();
        let result = poa_fields_are_canonical(tx, data, ledger);
        let absent = tx.is_none() && data.is_none();
        let paired = tx.is_some() && data.unwrap_or_default() > 0;
        assert_eq!(result.is_ok(), absent || (ledger && paired));
        assert_eq!(result == Err(PoaError::MissingLedger), !absent && !ledger);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn scaled_difficulty_preserves_inclusive_winners() {
        let low: u64 = kani::any();
        let difficulty = [low, u64::MAX, u64::MAX, u64::MAX];
        let scaled = RESIZE.scaled_activation_difficulty(difficulty, LEGACY.recall_chunks);
        let winners = u128::from(u64::MAX - low) + 1;
        let low_half = u128::from(scaled[0]) | (u128::from(scaled[1]) << 64);
        assert_eq!(scaled[3], u64::MAX);
        assert_eq!(scaled[2], u64::MAX);
        assert_eq!(u128::MAX - low_half, winners * 5 - 1);
    }
}
