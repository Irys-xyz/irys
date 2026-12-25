//! Bounded drive transitions using symbolic equality labels for hashes and miners.
#[cfg(kani)]
mod proofs {
    use irys_drive_verdict::{
        Change, DriveAction, DriveVerdict, Epoch, Identity, Record, WaitReason, decide,
        refuse_foreign_drives,
    };

    #[kani::proof]
    #[kani::unwind(6)]
    fn refuse_any_foreign_drive() {
        let chain_id: u64 = kani::any();
        let genesis: u8 = kani::any();
        let miner: u8 = kani::any();
        let expected = Identity {
            chain_id: Some(chain_id),
            genesis_hash: Some(genesis),
            miner,
        };
        let mut drives = [None; 4];
        let mut first = None;
        for (index, slot) in drives.iter_mut().enumerate() {
            if kani::any() {
                let version: Option<u32> = kani::any();
                let id = Identity {
                    chain_id: kani::any(),
                    genesis_hash: kani::any(),
                    miner: kani::any(),
                };
                if version.is_some_and(|v| v > 2)
                    || id.chain_id.is_some_and(|c| c != chain_id)
                    || id.genesis_hash.is_some_and(|g| g != genesis)
                    || id.miner != miner
                {
                    first.get_or_insert(index);
                }
                *slot = Some((version, id));
            }
        }
        let result = refuse_foreign_drives(drives, &expected);
        assert_eq!(result.err().map(|(i, _)| i), first);
    }

    fn change() -> Change {
        match kani::any::<u8>() {
            0 => Change::Exact,
            1 => Change::Gain,
            2 => Change::Leave,
            _ => Change::Repack,
        }
    }

    fn record(hash: u8, index: Option<usize>) -> Record<u8> {
        Record {
            hash,
            complete_v2: kani::any(),
            trusted_height: kani::any(),
            target: index.map(|i| (i, change())),
        }
    }

    fn epoch() -> Epoch {
        Epoch {
            height: kani::any(),
            in_sync: kani::any(),
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn destructive_moves_require_authority() {
        let e = epoch();
        let r = record(1, kani::any::<bool>().then_some(0));
        let (d, _) = decide(&[Some(r)], &[0u8], e);
        let decision = &d[0];
        let newer = r.trusted_height.is_some_and(|h| h > e.height);
        if newer || (!e.in_sync && r.trusted_height.is_none()) {
            assert!(!decision.action.is_destructive());
        }
        if r.target.is_none() && !r.complete_v2 {
            assert_eq!(
                decision.verdict,
                DriveVerdict::Wait(WaitReason::NotProvablyReleased(1))
            );
        }
        if r.target.is_none() && (newer || !r.complete_v2 || r.trusted_height.is_none()) {
            assert_eq!(decision.action, DriveAction::Idle);
        }
        if matches!(decision.verdict, DriveVerdict::Wait(_)) {
            assert!(!decision.stamp_v2);
            assert_eq!(decision.action, DriveAction::Idle);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn unique_active_assignments() {
        let mut drives = [None; 4];
        for slot in &mut drives {
            let label: u8 = kani::any();
            *slot = match label {
                0..=3 => Some(record(label, Some(usize::from(label)))),
                4 => Some(record(label, None)),
                _ => None,
            };
        }
        let (decisions, unplaced) = decide(&drives, &[0u8, 1, 2, 3], epoch());
        assert_eq!(decisions.len(), 4);
        let mut seen = 0u8;
        for (id, d) in decisions.iter().enumerate() {
            if let Some(a) = d.action.assignment() {
                assert!(a < 4);
                assert_eq!(seen & (1 << a), 0);
                seen |= 1 << a;
            }
            if let Some(r) = drives[id]
                && r.target.is_some()
            {
                if let Some(a) = d.action.assignment() {
                    assert_eq!(a, r.hash);
                }
                for j in 0..id {
                    if drives[j].is_some_and(|p| p.hash == r.hash) {
                        let duplicate = DriveVerdict::Wait(WaitReason::DuplicateHolder(r.hash));
                        assert!(d.verdict == duplicate || decisions[j].verdict == duplicate);
                    }
                }
            }
        }
        for a in unplaced {
            assert_eq!(seen & (1 << a), 0);
            seen |= 1 << a;
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn unique_holders_ignore_order() {
        let e = epoch();
        let assignments = [0u8, 1, 2, 3];
        let drives = assignments.map(|id| Some(record(id, Some(usize::from(id)))));
        let (before, _) = decide(&drives, &assignments, e);
        // Every ordering of the four unique holders is compared with the
        // same canonical order, including disjoint swaps and longer cycles.
        let order: [u8; 4] = kani::any();
        let mut seen = 0u8;
        for id in order {
            kani::assume(id < 4);
            kani::assume(seen & (1 << id) == 0);
            seen |= 1 << id;
        }
        let reordered = order.map(|id| drives[usize::from(id)]);
        let (after, _) = decide(&reordered, &assignments, e);
        for (k, id) in order.into_iter().enumerate() {
            assert_eq!(before[usize::from(id)], after[k]);
        }
    }
}
