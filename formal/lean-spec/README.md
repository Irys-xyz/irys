# Unbounded protocol proofs

Run `formal/lean-spec/verify.sh` with Lean and Lake 4.35.0 on PATH. The
project uses only the bundled standard library. From this directory,
`lake build` also checks the three state machines. Warnings fail the build.

These are mathematical models. The adjacent Kani suites separately check
production Rust under finite bounds.

| Theorem | Production code | Guarantee and assumptions |
| --- | --- | --- |
| `Rewards.coverage_rewards` | `crates/ingress-coverage/src/rewards.rs:34–111` | For any pool and any list whose total credit is positive, floor shares plus the leftover paid to the first credited proof sum to the pool. The leftover is strictly smaller than the list length. The checked Rust path also requires the expected total to match and all intermediates to fit. |
| `Difficulty.inclusive` | `crates/fission-math/src/lib.rs:238–252` | For every 256-bit threshold and positive integral scale factor, inclusive winners become the scaled count capped at 2^256. Zero represents the whole space. The model includes wrapping negation and checked product overflow. |
| `Tree.size_unique` | `crates/data-tree/src/hash.rs:70–94,235`, `crates/data-tree/src/verify.rs:442–454` | Two accepted openings agree on root, size and geometry assuming no collision on the tagged node and size inputs. Typed constructors represent the distinct tags and fixed-width fields. The theorem makes no assertion about the concrete digest algorithm. |
| `Tree.streaming_rfc` and `Tree.streaming_equivalent` | `crates/data-tree/src/ingress.rs:76–103,128–151` | For any nonempty sequence of precomputed chunk leaves, binary carries and the low-to-high fold yield the RFC 6962 range root. Attaching the same range witness preserves equality. |

`Tree.RFC` specifies a singleton or a concatenation with left length 2^k
and right length in 1..2^k. This uniquely fixes the split as the greatest
power of two strictly below the total. The frontier keeps the occupied
levels in increasing order. The invariant tracks the original leaf sequence,
including the order of both children. `Tree.rfc_unique` proves that any two
RFC derivations give the same root. No collision assumption is needed for
the fold theorem.
