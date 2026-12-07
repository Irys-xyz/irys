use irys_types::ingress::IngressProof;
use irys_types::{BlockHash, H256, IrysAddress};
use std::collections::{HashMap, HashSet};

/// Ingress proofs parked because their anchor is unknown or not canonical.
///
/// Keyed by [`IngressProof::id`] (signature hash). Indexed by anchor so a
/// newly imported block can drain only the proofs waiting on it.
#[derive(Debug)]
pub(crate) struct PendingIngressProofs {
    by_id: HashMap<H256, (IngressProof, IrysAddress, Option<u64>, u64)>,
    by_anchor: HashMap<BlockHash, HashSet<H256>>,
    by_signer_count: HashMap<IrysAddress, usize>,
    max_entries: usize,
}

impl PendingIngressProofs {
    pub(crate) fn new(max_entries: usize) -> Self {
        Self {
            by_id: HashMap::new(),
            by_anchor: HashMap::new(),
            by_signer_count: HashMap::new(),
            max_entries: max_entries.max(1),
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.by_id.len()
    }

    #[cfg(test)]
    pub(crate) fn signer_count(&self, signer: IrysAddress) -> usize {
        self.by_signer_count.get(&signer).copied().unwrap_or(0)
    }

    /// Insert or replace a parked proof.
    ///
    /// Returns `false` if this is a new id and either the total or per-signer
    /// capacity is full. Replacing an existing id always succeeds.
    pub(crate) fn put(
        &mut self,
        proof: IngressProof,
        signer: IrysAddress,
        signer_cap: usize,
        anchor_height: Option<u64>,
        parked_at_height: u64,
    ) -> bool {
        let id = proof.id();
        let new_anchor = proof.anchor;
        if let Some((
            existing,
            existing_signer,
            existing_anchor_height,
            existing_parked_at_height,
        )) = self.by_id.get(&id)
        {
            debug_assert_eq!(*existing_signer, signer, "a proof id has one signer");
            let existing_signer = *existing_signer;
            let existing_anchor = existing.anchor;
            let (anchor_height, parked_at_height) = if existing_anchor == new_anchor {
                (
                    anchor_height.or(*existing_anchor_height),
                    parked_at_height.min(*existing_parked_at_height),
                )
            } else {
                (anchor_height, parked_at_height)
            };
            if existing_anchor != new_anchor {
                self.unindex(id, existing_anchor);
                self.index(id, new_anchor);
            }
            self.by_id.insert(
                id,
                (proof, existing_signer, anchor_height, parked_at_height),
            );
            return true;
        }
        if self.by_id.len() >= self.max_entries
            || self.by_signer_count.get(&signer).copied().unwrap_or(0) >= signer_cap
        {
            return false;
        }
        self.index(id, new_anchor);
        self.by_id
            .insert(id, (proof, signer, anchor_height, parked_at_height));
        *self.by_signer_count.entry(signer).or_default() += 1;
        true
    }

    /// Drop expired entries, then remove and return every proof parked for `anchor`.
    pub(crate) fn take_for_anchor(
        &mut self,
        anchor: BlockHash,
        canonical_tip_height: u64,
        anchor_expiry_depth: u64,
    ) -> Vec<IngressProof> {
        let minimum_anchor_height = canonical_tip_height.saturating_sub(anchor_expiry_depth);
        let expired: Vec<_> = self
            .by_id
            .iter()
            .filter_map(
                |(id, (_, _, anchor_height, parked_at_height))| match anchor_height {
                    Some(height) if *height < minimum_anchor_height => Some(*id),
                    None if *parked_at_height < minimum_anchor_height => Some(*id),
                    _ => None,
                },
            )
            .collect();
        for id in expired {
            self.remove(id);
        }

        let ids: Vec<_> = self
            .by_anchor
            .get(&anchor)
            .into_iter()
            .flatten()
            .copied()
            .collect();
        ids.into_iter().filter_map(|id| self.remove(id)).collect()
    }

    fn index(&mut self, id: H256, anchor: BlockHash) {
        self.by_anchor.entry(anchor).or_default().insert(id);
    }

    fn unindex(&mut self, id: H256, anchor: BlockHash) {
        if let Some(ids) = self.by_anchor.get_mut(&anchor) {
            ids.remove(&id);
            if ids.is_empty() {
                self.by_anchor.remove(&anchor);
            }
        }
    }

    fn remove(&mut self, id: H256) -> Option<IngressProof> {
        let (proof, signer, _, _) = self.by_id.remove(&id)?;
        self.unindex(id, proof.anchor);
        if let Some(count) = self.by_signer_count.get_mut(&signer) {
            *count -= 1;
            if *count == 0 {
                self.by_signer_count.remove(&signer);
            }
        }
        Some(proof)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_types::config::MempoolNodeConfig;
    use irys_types::ingress::IngressProofV2;
    use irys_types::{IrysAddress, IrysSignature, Signature};

    fn dummy_proof(sig_seed: u64, anchor: H256) -> IngressProof {
        let mut r_s = [0_u8; 64];
        r_s[0] = sig_seed as u8;
        r_s[32] = (sig_seed >> 8) as u8;
        IngressProof::V2(IngressProofV2 {
            signature: IrysSignature::new(Signature::from_bytes_and_parity(&r_s, false)),
            data_tree_root: irys_types::DataTreeRoot(H256::zero()),
            data_size: 1,
            chunk_start: 0,
            chunk_end: 1,
            proof: H256::zero(),
            chain_id: 0,
            anchor,
        })
    }

    #[test]
    fn put_rejects_when_at_capacity() {
        let mut cache = PendingIngressProofs::new(2);
        let a = H256::from([1_u8; 32]);
        let signer = IrysAddress::repeat_byte(1);
        assert!(cache.put(dummy_proof(1, a), signer, usize::MAX, Some(0), 0));
        assert!(cache.put(dummy_proof(2, a), signer, usize::MAX, Some(0), 0));
        assert!(!cache.put(
            dummy_proof(3, a),
            IrysAddress::repeat_byte(2),
            usize::MAX,
            Some(0),
            0
        ));
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn replacing_existing_id_does_not_consume_capacity() {
        let mut cache = PendingIngressProofs::new(1);
        let a = H256::from([1_u8; 32]);
        let first = dummy_proof(1, a);
        let replacement = first.clone();
        let id = first.id();
        let signer = IrysAddress::repeat_byte(1);
        assert!(cache.put(first, signer, 1, Some(0), 0));
        assert_eq!(replacement.id(), id);
        assert!(cache.put(replacement, signer, 1, Some(0), 0));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.take_for_anchor(a, 0, 0).len(), 1);
    }

    #[test]
    fn take_for_anchor_leaves_other_anchors() {
        let mut cache = PendingIngressProofs::new(8);
        let a = H256::from([1_u8; 32]);
        let b = H256::from([2_u8; 32]);
        let signer = IrysAddress::repeat_byte(1);
        assert!(cache.put(dummy_proof(1, a), signer, usize::MAX, Some(0), 0));
        assert!(cache.put(dummy_proof(2, a), signer, usize::MAX, Some(0), 0));
        assert!(cache.put(dummy_proof(3, b), signer, usize::MAX, Some(0), 0));

        let drained = cache.take_for_anchor(a, 0, 0);
        assert_eq!(drained.len(), 2);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.take_for_anchor(b, 0, 0).len(), 1);
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn unknown_anchor_expires_after_the_anchor_window() {
        let mut cache = PendingIngressProofs::new(8);
        let anchor = H256::from([1_u8; 32]);
        let signer = IrysAddress::repeat_byte(1);
        assert!(cache.put(dummy_proof(1, anchor), signer, usize::MAX, None, 10));
        assert!(cache.put(dummy_proof(1, anchor), signer, usize::MAX, None, 14));

        assert!(
            cache
                .take_for_anchor(H256::from([2_u8; 32]), 14, 4)
                .is_empty()
        );
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.signer_count(signer), 1);

        assert!(
            cache
                .take_for_anchor(H256::from([2_u8; 32]), 15, 4)
                .is_empty()
        );
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.signer_count(signer), 0);
    }

    #[test]
    fn staked_only_signer_is_limited_to_default_cap() {
        let config = MempoolNodeConfig::default();
        let cap = config.max_pending_ingress_proofs_per_signer;
        assert_eq!(cap, 8);
        let mut cache = PendingIngressProofs::new(config.max_pending_ingress_proofs);
        let anchor = H256::from([1_u8; 32]);
        let first_signer = IrysAddress::repeat_byte(1);
        for seed in 0..cap {
            assert!(cache.put(
                dummy_proof(seed as u64, anchor),
                first_signer,
                cap,
                Some(0),
                0
            ));
        }
        assert!(!cache.put(
            dummy_proof(cap as u64, anchor),
            first_signer,
            cap,
            Some(0),
            0,
        ));

        assert!(cache.put(
            dummy_proof((cap + 1) as u64, anchor),
            IrysAddress::repeat_byte(2),
            cap,
            Some(0),
            0,
        ));
        assert_eq!(cache.len(), cap + 1);

        assert_eq!(cache.take_for_anchor(anchor, 0, 0).len(), cap + 1);
        assert!(cache.put(
            dummy_proof((cap + 2) as u64, anchor),
            first_signer,
            cap,
            Some(0),
            0,
        ));
    }

    #[test]
    fn submit_assigned_signer_is_limited_to_default_cap() {
        let config = MempoolNodeConfig::default();
        let cap = config.max_pending_ingress_proofs_per_submit_assigned_signer;
        assert_eq!(cap, 64);
        let mut cache = PendingIngressProofs::new(config.max_pending_ingress_proofs);
        let anchor = H256::from([1_u8; 32]);
        let signer = IrysAddress::repeat_byte(1);

        for seed in 0..cap {
            assert!(cache.put(dummy_proof(seed as u64, anchor), signer, cap, Some(0), 0));
        }
        assert!(!cache.put(dummy_proof(cap as u64, anchor), signer, cap, Some(0), 0));
        assert_eq!(cache.len(), cap);
    }

    #[test]
    fn each_put_uses_the_current_signer_cap() {
        let mut cache = PendingIngressProofs::new(4);
        let anchor = H256::from([1_u8; 32]);
        let signer = IrysAddress::repeat_byte(1);

        assert!(cache.put(dummy_proof(1, anchor), signer, 1, Some(0), 0));
        assert!(cache.put(dummy_proof(2, anchor), signer, 2, Some(0), 0));
        assert!(!cache.put(dummy_proof(3, anchor), signer, 1, Some(0), 0));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.signer_count(signer), 2);
    }
}
