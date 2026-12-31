//! Bounded exhaustive proofs of partial ingress-proof grouping, ordering,
//! byte-crediting, and reward splitting in `crates/ingress-coverage`.
//!
//! Run `./verify.sh` in this crate. Every harness calls the production functions
//! directly, instantiating the generic `Id`/`S`/`K` equality/order parameters
//! with `u8` in place of `H256`, `IrysAddress` and `[u8; 32]` so CBMC avoids
//! 32-byte `memcmp` loops. `credit_keys` are symbolic because SHA-256 stays
//! outside Kani.

#[cfg(kani)]
mod proofs {
    use irys_data_tree::Geometry;
    use irys_ingress_coverage::{
        CoverageRequirement, ProofMeta, SlotRange, TxSpec, check_group_order, check_no_idle_proofs,
        coverage_rewards, coverage_segments, credit_tx, required_coverage, split_into_groups,
        touched_slot_ranges,
    };
    use ruint::Uint;

    fn any_proof_meta() -> ProofMeta<u8> {
        let tx_id: u8 = kani::any();
        let data_root: u8 = kani::any();
        kani::assume(tx_id < 3 && data_root < 2);
        ProofMeta {
            tx_id,
            data_root,
            data_size: kani::any(),
            chunk_start: kani::any(),
            chunk_end: kani::any(),
        }
    }

    fn any_tx_spec() -> TxSpec<u8> {
        let tx_id: u8 = kani::any();
        let data_root: u8 = kani::any();
        kani::assume(tx_id < 3 && data_root < 2);
        TxSpec {
            tx_id,
            data_root,
            data_size: kani::any(),
        }
    }

    fn any_signer() -> u8 {
        let tag: u8 = kani::any();
        kani::assume(tag < 3);
        tag
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn touched_slot_ranges_edge() {
        let submit_start: u64 = kani::any();
        let chunk_count: u32 = kani::any();
        assert!(
            touched_slot_ranges(submit_start, chunk_count, 0)
                .next()
                .is_none()
        );
        assert!(touched_slot_ranges(submit_start, 0, 8).next().is_none());

        kani::assume(chunk_count <= 3);
        let mut cursor = 0;
        for range in touched_slot_ranges(submit_start, chunk_count, 1) {
            assert_eq!(range.slot_index, submit_start + u64::from(cursor));
            assert_eq!(range.chunk_start, cursor);
            assert_eq!(range.chunk_end, cursor + 1);
            cursor = range.chunk_end;
        }
        let fits = u128::from(submit_start) + u128::from(chunk_count) <= u128::from(u64::MAX) + 1;
        assert_eq!(cursor, if fits { chunk_count } else { 0 });
    }

    #[kani::proof]
    #[kani::unwind(5)]
    #[kani::solver(bitwuzla)]
    fn touched_slot_ranges_mainnet() {
        const PARTITION_CHUNKS: u64 = 14_500_000;
        let submit_start: u64 = kani::any();
        let chunk_count: u32 = kani::any();
        kani::assume(u64::from(chunk_count) <= PARTITION_CHUNKS * 3);

        let mut cursor = 0;
        let mut slot = submit_start / PARTITION_CHUNKS;
        for range in touched_slot_ranges(submit_start, chunk_count, PARTITION_CHUNKS) {
            assert_eq!(range.slot_index, slot);
            assert_eq!(range.chunk_start, cursor);
            assert!(range.chunk_start < range.chunk_end);
            assert!(u64::from(range.chunk_end - range.chunk_start) <= PARTITION_CHUNKS);
            slot += 1;
            cursor = range.chunk_end;
        }
        assert_eq!(cursor, chunk_count);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn required_coverage_clamps_bounds() {
        let required_total: usize = kani::any();
        let configured: usize = kani::any();
        let counts = [
            kani::any::<usize>(),
            kani::any::<usize>(),
            kani::any::<usize>(),
        ];

        let req = required_coverage(required_total, configured, &counts);
        assert_eq!(req.required_count, required_total);
        assert_eq!(req.required_assignee_counts.len(), counts.len());
        for (i, &count) in counts.iter().enumerate() {
            let got = req.required_assignee_counts[i];
            assert!(got <= required_total);
            assert!(got <= configured);
            assert!(got <= count);
            assert_eq!(got, configured.min(count).min(required_total));
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn split_into_groups_partitions_input() {
        let geometry = Geometry::TESTING;
        let proofs = [any_proof_meta(), any_proof_meta(), any_proof_meta()];
        let txs = [any_tx_spec(), any_tx_spec()];
        let max_per_tx: usize = kani::any();
        kani::assume(max_per_tx <= 4);

        let Ok(groups) = split_into_groups::<u8, u8>(&proofs, &txs, &geometry, max_per_tx) else {
            return;
        };

        assert_eq!(groups.len(), txs.len());
        let mut cursor = 0_usize;
        for (i, group) in groups.iter().enumerate() {
            assert_eq!(group.tx_index, i);
            assert_eq!(group.start, cursor);
            assert!(group.start < group.end);
            assert!(group.end <= proofs.len());
            assert!(group.end - group.start <= max_per_tx);
            let chunk_count = geometry
                .chunk_count(txs[i].data_size)
                .expect("accepted tx has valid data_size");
            for proof in &proofs[group.start..group.end] {
                assert_eq!(proof.tx_id, txs[i].tx_id);
                assert_eq!(proof.data_root, txs[i].data_root);
                assert_eq!(proof.data_size, txs[i].data_size);
                assert!(proof.chunk_start < proof.chunk_end);
                assert!(proof.chunk_end <= chunk_count);
            }
            cursor = group.end;
        }
        assert_eq!(cursor, proofs.len());
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn check_group_order_strict_and_disjoint() {
        let proofs = [any_proof_meta(), any_proof_meta(), any_proof_meta()];
        for proof in &proofs {
            kani::assume(proof.chunk_start < proof.chunk_end);
        }
        let signers = [any_signer(), any_signer(), any_signer()];
        let max_per_signer: usize = kani::any();
        kani::assume(max_per_signer <= 3);

        let mut valid = true;
        for i in 1..proofs.len() {
            valid &=
                (proofs[i].chunk_start, signers[i]) > (proofs[i - 1].chunk_start, signers[i - 1]);
        }
        for i in 0..proofs.len() {
            let mut same = 0_usize;
            for j in 0..proofs.len() {
                if signers[i] == signers[j] {
                    same += 1;
                    if i < j {
                        valid &= proofs[i].chunk_end <= proofs[j].chunk_start;
                    }
                }
            }
            valid &= same <= max_per_signer;
        }
        assert_eq!(
            check_group_order(0, &proofs, &signers, max_per_signer).is_ok(),
            valid
        );
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn coverage_segments_partitions_range() {
        let chunk_count: u32 = kani::any();
        let proofs = [any_proof_meta()];
        let slots = [SlotRange {
            slot_index: 0,
            chunk_start: kani::any(),
            chunk_end: kani::any(),
        }];
        let mut cursor = 0;
        for (start, end) in coverage_segments(chunk_count, &proofs, &slots) {
            for boundary in [
                proofs[0].chunk_start,
                proofs[0].chunk_end,
                slots[0].chunk_start,
                slots[0].chunk_end,
            ] {
                assert!(boundary <= start || boundary >= end);
            }
            assert_eq!(start, cursor);
            assert!(start < end);
            cursor = end;
        }
        assert_eq!(cursor, chunk_count);
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn credit_tx_conservation_two_proofs() {
        let chunk_size = 32_u64;
        let data_size: u64 = kani::any();
        kani::assume(data_size >= 1 && data_size <= chunk_size * 2);
        let chunk_count = u32::try_from(data_size.div_ceil(chunk_size)).expect("fits u32");

        let proofs = [any_proof_meta(), any_proof_meta()];
        for proof in &proofs {
            kani::assume(proof.chunk_start < proof.chunk_end && proof.chunk_end <= chunk_count);
        }
        let signers = [any_signer(), any_signer()];
        let keys = [kani::any::<u8>(), kani::any::<u8>()];
        let required_count = 1_usize;
        let requirement = CoverageRequirement {
            required_count,
            required_assignee_counts: Vec::new(),
        };

        let Ok(credited) = credit_tx(
            0_u8,
            data_size,
            chunk_size,
            &proofs,
            &signers,
            &keys,
            &[],
            &[],
            &requirement,
        ) else {
            return;
        };

        assert_eq!(credited.len(), proofs.len());
        let mut total = 0_u128;
        let mut any_zero = false;
        for (i, &bytes) in credited.iter().enumerate() {
            total += u128::from(bytes);
            if bytes == 0 {
                any_zero = true;
            }
            let p_start = u64::from(proofs[i].chunk_start) * chunk_size;
            let p_end = u64::from(proofs[i].chunk_end)
                .saturating_mul(chunk_size)
                .min(data_size);
            if p_end > p_start {
                assert!(bytes <= p_end - p_start);
            } else {
                assert_eq!(bytes, 0);
            }
        }
        assert_eq!(
            total,
            u128::try_from(required_count).expect("fits u128") * u128::from(data_size)
        );
        assert_eq!(
            check_no_idle_proofs::<u8, u8>(0, &credited).is_err(),
            any_zero
        );
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn coverage_rewards_conservation_u64() {
        let credited = [kani::any::<u64>(), kani::any::<u64>(), kani::any::<u64>()];
        let required_count: usize = kani::any();
        kani::assume(required_count <= 3);
        let data_size: u64 = kani::any();
        let pool_raw: u64 = kani::any();
        let pool = Uint::<64, 1>::from_limbs([pool_raw]);

        let Ok(rewards) = coverage_rewards(&credited, required_count, data_size, pool) else {
            return;
        };

        assert_eq!(rewards.len(), credited.len());
        let mut sum = 0_u128;
        for (i, reward) in rewards.iter().enumerate() {
            let val = reward.as_limbs()[0];
            if credited[i] == 0 {
                assert_eq!(val, 0);
            }
            sum += u128::from(val);
        }
        assert_eq!(sum, u128::from(pool_raw));
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn coverage_rewards_first_credited_remainder() {
        let credited = kani::any::<[u8; 3]>().map(|value| u64::from(value & 3));
        let total = credited[0] + credited[1] + credited[2];
        kani::assume(total > 0);
        let pool = u64::from(kani::any::<u8>());
        let rewards = coverage_rewards(&credited, 1, total, Uint::<64, 1>::from_limbs([pool]))
            .expect("small products and a positive exact total");
        let shares = credited.map(|weight| pool * weight / total);
        let remainder = pool - shares[0] - shares[1] - shares[2];
        assert!(remainder < 3);
        let mut pending = remainder;
        for i in 0..3 {
            let extra = if credited[i] != 0 {
                std::mem::take(&mut pending)
            } else {
                0
            };
            assert_eq!(rewards[i].as_limbs()[0], shares[i] + extra);
        }
    }

    #[kani::proof]
    #[kani::unwind(9)]
    fn credit_tx_assignee_priority() {
        let size = u64::from(kani::any::<u8>()) + 1;
        let proof = ProofMeta {
            tx_id: 0_u8,
            data_root: 0,
            data_size: size,
            chunk_start: 0,
            chunk_end: 1,
        };
        let slot = SlotRange {
            slot_index: 0,
            chunk_start: 0,
            chunk_end: 1,
        };
        let assignee: u8 = kani::any();
        let required_count = if kani::any() { 1 } else { 2 };
        let requirement = CoverageRequirement {
            required_count,
            required_assignee_counts: vec![1],
        };
        let result = credit_tx(
            0,
            size,
            Geometry::MAINNET.chunk_size(),
            &[proof; 2],
            &[0, 1],
            &kani::any::<[u8; 2]>(),
            &[slot],
            &[&[assignee]],
            &requirement,
        );
        if assignee > 1 {
            assert!(matches!(
                result,
                Err(
                    irys_ingress_coverage::CoverageRuleError::AssigneeRuleNotMet {
                        found: 0,
                        required: 1,
                        ..
                    }
                )
            ));
        } else {
            let credit =
                result.expect("both proofs cover the slot and one belongs to the assignee");
            assert_eq!(credit[usize::from(assignee)], size);
            assert_eq!(
                credit[0] + credit[1],
                if required_count == 1 { size } else { 2 * size }
            );
        }
    }
}
