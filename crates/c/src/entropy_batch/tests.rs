use super::{CHUNK_SIZE, ChunkId, CpuPackingImpl, Scratch};
use crate::capacity_single;
use irys_types::IrysAddress;
use rstest::rstest;
use sha2::{Digest as _, Sha256};

/// Distinct inputs per chunk, including a large offset and a zero chain id.
fn ids(n: usize) -> Vec<ChunkId> {
    (0..n)
        .map(|k| ChunkId {
            mining_address: core::array::from_fn(|i| (i + k) as u8),
            partition_hash: core::array::from_fn(|i| 0xa0_u8.wrapping_add((i * 3 + k) as u8)),
            chain_id: if k % 3 == 0 { 0 } else { 1270 + k as u64 },
            partition_offset: if k % 5 == 4 {
                u64::MAX - k as u64
            } else {
                7 + 13 * k as u64
            },
        })
        .collect()
}

fn reference(id: &ChunkId, iterations: u32) -> Vec<u8> {
    let mut out = Vec::new();
    capacity_single::compute_entropy_chunk_portable(
        IrysAddress::from(id.mining_address),
        id.partition_offset as std::ffi::c_ulong,
        id.partition_hash,
        iterations,
        CHUNK_SIZE,
        &mut out,
        id.chain_id,
    );
    out
}

/// Every implementation this CPU can run matches `compute_entropy_chunk` for every chunk of a
/// batch, across Phase 1 only, the first Phase 2 step, a full Phase 2 pass and several wraps.
#[rstest]
#[case(0)]
#[case(8192)]
#[case(8193)]
#[case(16_385)]
#[case(24_577)]
#[case(100_000)]
fn every_available_impl_matches_compute_entropy_chunk(#[case] iterations: u32) {
    for kind in CpuPackingImpl::ALL {
        if !kind.available() {
            eprintln!("{kind} is not available on this CPU; skipped");
            continue;
        }
        let ids = ids(kind.batch());
        let mut out = vec![Vec::new(); kind.batch()];
        kind.compute(&ids, iterations, &mut out, &mut Scratch::default());
        for (k, (id, chunk)) in ids.iter().zip(&out).enumerate() {
            assert!(
                *chunk == reference(id, iterations),
                "{kind} chunk {k} differs at {iterations} iterations"
            );
        }
    }
}

/// The known answer from `capacity_single` (generated from the former C implementation), via
/// every implementation, in every lane.
#[test]
fn every_available_impl_reproduces_the_known_answer() {
    let id = ChunkId {
        mining_address: core::array::from_fn(|i| i as u8 + 1),
        partition_hash: core::array::from_fn(|i| 0xa0_u8.wrapping_add(i as u8)),
        chain_id: 1270,
        partition_offset: 7,
    };
    let expected = "d85987446fde6858f0a264f1c4dd5302a4c681a39163d7ac772a419db3d32db4";
    for kind in CpuPackingImpl::ALL.into_iter().filter(|k| k.available()) {
        let ids = vec![id; kind.batch()];
        let mut out = vec![Vec::new(); kind.batch()];
        kind.compute(&ids, 100_000, &mut out, &mut Scratch::default());
        for (lane, chunk) in out.iter().enumerate() {
            let digest: String = Sha256::digest(chunk)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            assert_eq!(digest, expected, "{kind} lane {lane}");
        }
    }
}

/// `compute_any` packs any count: whole batches, then the rest one chunk at a time. Reused
/// scratch and buffers do not leak between calls.
#[test]
fn compute_any_handles_partial_batches_and_reuse() {
    let iterations = 9_000;
    let mut scratch = Scratch::default();
    for kind in CpuPackingImpl::ALL.into_iter().filter(|k| k.available()) {
        for count in [1, kind.batch() + 3] {
            let ids = ids(count);
            let mut out = vec![vec![0xEE; 5]; count];
            kind.compute_any(&ids, iterations, &mut out, &mut scratch);
            for (k, (id, chunk)) in ids.iter().zip(&out).enumerate() {
                assert!(
                    *chunk == reference(id, iterations),
                    "{kind} chunk {k} of {count} differs"
                );
            }
        }
    }
}

#[test]
fn names_round_trip() {
    for kind in CpuPackingImpl::ALL {
        assert_eq!(CpuPackingImpl::from_name(kind.name()), Some(kind));
    }
    assert_eq!(CpuPackingImpl::from_name("auto"), None);
}

/// The config's TOML names are the implementation names, and every one maps.
#[test]
fn config_names_match_impl_names() {
    #[derive(serde::Deserialize)]
    struct Wrapper {
        cpu_packing_impl: irys_types::CpuPackingImplConfig,
    }
    let parse = |name: &str| {
        toml::from_str::<Wrapper>(&format!("cpu_packing_impl = \"{name}\""))
            .unwrap_or_else(|e| panic!("{name}: {e}"))
            .cpu_packing_impl
    };
    for kind in CpuPackingImpl::ALL {
        assert_eq!(CpuPackingImpl::from_config(parse(kind.name())), Some(kind));
    }
    assert_eq!(CpuPackingImpl::from_config(parse("auto")), None);
}
