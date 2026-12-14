//! One newtype per hash (spec §2). The newtypes stop accidental mix-ups in
//! function signatures. They do not stop a deliberate conversion through raw
//! bytes, which is a decode, not a proof.

use core::fmt;
use core::ops::{Deref, DerefMut};

/// SHA-256 digest width in bytes (spec §3, §5). Proofs are a sequence of these.
pub const HASH_SIZE: usize = 32;

/// Characters in the lowercase hex form of one digest.
const HEX_LENGTH: usize = HASH_SIZE * 2;

macro_rules! proof_bytes {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Default)]
        pub struct $name(Vec<u8>);

        impl $name {
            /// Decode proof bytes at a trust boundary.
            pub fn from_bytes(bytes: Vec<u8>) -> Self {
                Self(bytes)
            }

            /// Borrow the encoded proof bytes.
            pub fn as_bytes(&self) -> &[u8] {
                &self.0
            }

            /// Return the unchanged encoded proof bytes.
            pub fn into_bytes(self) -> Vec<u8> {
                self.0
            }

            /// Borrow the encoded proof as a slice.
            pub fn as_slice(&self) -> &[u8] {
                self.as_bytes()
            }

            /// Split the encoded proof at `at`.
            pub fn split_off(&mut self, at: usize) -> Vec<u8> {
                self.0.split_off(at)
            }

            /// Append encoded proof bytes.
            pub fn extend_from_slice(&mut self, bytes: &[u8]) {
                self.0.extend_from_slice(bytes);
            }

            /// Append encoded bytes from an iterator.
            pub fn extend<I>(&mut self, bytes: I)
            where
                I: IntoIterator<Item = u8>,
            {
                self.0.extend(bytes);
            }

            /// Append one encoded byte.
            pub fn push(&mut self, byte: u8) {
                self.0.push(byte);
            }

            /// Shorten the encoded proof.
            pub fn truncate(&mut self, len: usize) {
                self.0.truncate(len);
            }

            /// Remove an encoded byte range.
            pub fn drain<R>(&mut self, range: R) -> std::vec::Drain<'_, u8>
            where
                R: std::ops::RangeBounds<usize>,
            {
                self.0.drain(range)
            }
        }

        impl AsRef<[u8]> for $name {
            fn as_ref(&self) -> &[u8] {
                self.as_bytes()
            }
        }

        impl Deref for $name {
            type Target = [u8];

            fn deref(&self) -> &Self::Target {
                self.as_bytes()
            }
        }

        impl DerefMut for $name {
            fn deref_mut(&mut self) -> &mut Self::Target {
                &mut self.0
            }
        }

        impl From<Vec<u8>> for $name {
            fn from(bytes: Vec<u8>) -> Self {
                Self::from_bytes(bytes)
            }
        }

        impl From<$name> for Vec<u8> {
            fn from(path: $name) -> Self {
                path.into_bytes()
            }
        }

        impl PartialEq<$name> for Vec<u8> {
            fn eq(&self, other: &$name) -> bool {
                self.as_slice() == other.as_bytes()
            }
        }

        impl PartialEq<Vec<u8>> for $name {
            fn eq(&self, other: &Vec<u8>) -> bool {
                self.as_bytes() == other.as_slice()
            }
        }

        impl IntoIterator for $name {
            type Item = u8;
            type IntoIter = std::vec::IntoIter<u8>;

            fn into_iter(self) -> Self::IntoIter {
                self.0.into_iter()
            }
        }
    };
}

proof_bytes!(
    /// A proof in the data tree. It cannot be used as an ingress-tree proof.
    DataPath
);

proof_bytes!(
    /// A proof in the signer-bound ingress tree.
    IngressPath
);

fn write_lower_hex(f: &mut fmt::Formatter<'_>, bytes: &[u8; HASH_SIZE]) -> fmt::Result {
    const HEX_ALPHABET: &[u8] = b"0123456789abcdef";
    let mut out = [0_u8; HEX_LENGTH];
    for (byte_index, byte) in bytes.iter().enumerate() {
        // High nibble, then low nibble.
        out[byte_index * 2] = HEX_ALPHABET[usize::from(byte >> 4)];
        out[byte_index * 2 + 1] = HEX_ALPHABET[usize::from(byte & 0x0f)];
    }
    // Every output byte is taken from the ASCII hex alphabet.
    let text = core::str::from_utf8(&out).expect("hex alphabet is ASCII");
    f.write_str(text)
}

macro_rules! hash_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        ///
        /// `Display` is lowercase hex of the 32 bytes, with no `0x` prefix.
        /// `Debug` is the type name and that hex in parentheses.
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name([u8; HASH_SIZE]);

        impl $name {
            /// Raw digest bytes.
            pub const fn as_bytes(&self) -> &[u8; HASH_SIZE] {
                &self.0
            }
        }

        impl From<[u8; HASH_SIZE]> for $name {
            fn from(bytes: [u8; HASH_SIZE]) -> Self {
                Self(bytes)
            }
        }

        impl AsRef<[u8]> for $name {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write_lower_hex(f, &self.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(stringify!($name))?;
                f.write_str("(")?;
                write_lower_hex(f, &self.0)?;
                f.write_str(")")
            }
        }
    };
}

hash_id!(
    /// Hash of a leaf or an internal node (spec §2, §3).
    NodeHash
);

hash_id!(
    /// Root over the data only. The builder is what produces one (spec §2, §4).
    ///
    /// There is no `From<NodeHash>`. The newtypes stop accidental mix-ups in
    /// function signatures. They do not stop a deliberate conversion through
    /// raw bytes, which is a decode, not a proof.
    DataTreeRoot
);

impl DataTreeRoot {
    pub(crate) const fn from_hash(hash: NodeHash) -> Self {
        Self(*hash.as_bytes())
    }
}

hash_id!(
    /// Size and geometry witness (spec §3).
    ///
    /// Tagged hash of `be64(data_size) ‖ be64(chunk_size) ‖ be16(segments_per_chunk)`.
    SizeWitness
);

hash_id!(
    /// Identity of a v2 upload: the data-commitment tagged hash (spec §4).
    ///
    /// Verify a chunk or a segment only against an anchored commitment (spec §6).
    /// An anchored commitment is one taken from a source the verifier already
    /// trusts, for example a signature-checked header, and never one re-derived
    /// from an unauthenticated `(data_tree_root, data_size)`. A commitment derived
    /// that way, under a chosen geometry, binds nothing. The witness is not a
    /// secret. The attacker chooses the claimed
    /// size (smaller or larger) and the claimed index, and writes
    /// `size_witness(G, claimed n)` as the proof's last hash.
    ///
    /// The bytes that pass are always honest bytes of that tree, at their honest
    /// chunk index. They are never bytes from outside it. The rules below are for that
    /// same geometry.
    ///
    /// A chunk proof for `(c, C)` passes as `(c', C')` against the re-derived
    /// commitment when, and only when, `c' = c`, the left/right step sequence of
    /// `(c, C')` equals that of `(c, C)` at every level, and `chunk_len(n', c)`
    /// equals `chunk_len(n, c)`. The chunk leaf hashes the index, so another
    /// index fails at the leaf. A proof of the rightmost chunk passes for no
    /// other size (spec §6, §9).
    ///
    /// A segment proof passes as `(c', j)` against the re-derived commitment when
    /// `c' = c`, the chunk-level left/right steps of `(c, C')` equal those of
    /// `(c, C)`, `segment_len(n', c, j)` equals `segment_len(n, c, j)`, and every
    /// in-chunk sibling at or past the claimed data-segment count is already
    /// `empty(ℓ)`. That count is `s' = ceil(chunk_len(n', c) / segment_size)`. At
    /// level `ℓ` the sibling subtree starts at `start = ((j >> ℓ) ^ 1) << ℓ`. That
    /// sibling is at or past the claimed data when `start ≥ s'`.
    /// `chunk_len(n', c)` need not equal `chunk_len(n, c)` when `j` is not the
    /// last data segment of the claim. As a size proof, with the chunk and
    /// segment indexes computed from the claimed size, a proof of the rightmost
    /// data segment passes for no other size (spec §6, §9).
    ///
    /// The data-commitment tagged hash for the claimed size equals the re-derived
    /// commitment, so the proof passes against it and fails against the anchored
    /// commitment. A proof that still carries the true witness fails earlier,
    /// before the climb: the last hash is not `size_witness(G, claimed n)`.
    ///
    /// Across geometries the commitment differs. `size_witness` binds `chunk_size`
    /// and `segments_per_chunk`, so the data-commitment tagged hash under `G'`
    /// is not the commitment under `G`. Equal steps and an equal `chunk_len` are
    /// not the accept rule under `G'`.
    ///
    /// Test geometry, same geometry. Chunk proofs: `n = 128`, chunk 0, passes as
    /// chunk 0 of `C' = 3` after the last hash is `size_witness(G, 96)`; `n = 96`,
    /// chunk 2, passes as nothing else (as chunk 1 of `n' = 64` it fails at the
    /// chunk leaf). Segment proof: `n = 56`, chunk 1, segment 0
    /// (`chunk_len = 24`) passes as that segment for every `n'` in `49..=64`
    /// (`chunk_len` 17 to 32). `n'` in `33..=48` does not pass.
    DataCommitment
);

hash_id!(
    /// Chunk identity key. Not a tree node (spec §3, §7).
    ChunkKey
);

hash_id!(
    /// Signer-bound root of one exact ingress chunk range (spec §12).
    IngressRoot
);

hash_id!(
    /// Witness binding an ingress root to its commitment, signer, geometry, and range (spec §12).
    IngressRangeWitness
);
