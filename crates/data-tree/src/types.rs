//! One newtype per hash (spec §2). The newtypes stop accidental mix-ups in
//! function signatures. They do not stop a deliberate conversion through raw
//! bytes, which is a decode, not a proof.

use core::fmt;
use core::ops::Deref;

/// SHA-256 digest width in bytes (spec §3, §5).
pub const HASH_SIZE: usize = 32;

/// Width of `be32(c) ‖ R_c`: the first bytes of a chunk path, and each item of
/// a chunk-range part (spec §5).
pub const CHUNK_ROOT_ITEM_SIZE: usize = size_of::<u32>() + HASH_SIZE;

/// Width of the leading `be16(s)` on a single-segment proof (spec §5).
///
/// In-chunk siblings and chunk paths do not carry this prefix. A one-segment
/// range proof is the single-segment proof without these two bytes.
pub const SEGMENT_INDEX_LEN: usize = size_of::<u16>();

/// Characters in the lowercase hex form of one digest.
const HEX_LENGTH: usize = HASH_SIZE * 2;

macro_rules! proof_bytes {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct $name(Vec<u8>);

        impl $name {
            /// Decode proof bytes supplied by a test, vector, or generic trust boundary.
            pub fn from_untrusted_bytes(bytes: Vec<u8>) -> Self {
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

impl IngressPath {
    /// Wrap proof bytes produced inside this crate.
    pub(crate) fn from_generated(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

impl DataPath {
    /// Wrap proof bytes produced inside this crate.
    pub(crate) fn from_generated(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// Decode data-path bytes read from a database row.
    pub fn from_database(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// Decode data-path bytes carried by a transaction receipt.
    pub fn from_receipt(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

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
    DataRoot
);

impl DataRoot {
    pub(crate) const fn from_hash(hash: NodeHash) -> Self {
        Self(*hash.as_bytes())
    }
}

hash_id!(
    /// Identity of a v2 upload: the data-commitment tagged hash (spec §4).
    ///
    /// Verify a chunk or a segment only against an anchored commitment (spec §6).
    /// An anchored commitment is one taken from a source the verifier already
    /// trusts, for example a signature-checked header, and never one re-derived
    /// from an unauthenticated `(data_root, data_size)`. A commitment derived
    /// that way, under a chosen geometry, binds nothing. The attacker chooses the
    /// claimed size (smaller or larger) and the claimed index.
    ///
    /// The bytes that pass are always honest bytes of that tree, at their honest
    /// chunk index. They are never bytes from outside it. Spec §6 lists the exact
    /// sizes and indexes under which an honest proof also passes against a
    /// re-derived commitment. For a fixed honest root and geometry, checking the
    /// claimed last chunk guarantees the chunk count. Another path may leave the
    /// count ambiguous. Checking the claimed last data segment is sufficient to
    /// prove the size (spec §6, §9).
    ///
    /// Across geometries the commitment differs: the message binds `chunk_size`
    /// and `segments_per_chunk`.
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
