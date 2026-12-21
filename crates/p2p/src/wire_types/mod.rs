//! Wire types for the V2 gossip protocol.
//!
//! Most gossip payloads share their byte-stable JSON representation directly
//! with canonical `irys_types` DTOs (pinned by golden JSON snapshots in
//! `gossip_fixture_tests.rs`). Only payloads whose gossip wire format differs
//! from the canonical HTTP/storage representation live as sovereign structs
//! here:
//!
//! - [`BlockIndexItemV2`] / [`LedgerIndexItem`] (`block_index.rs`) — omits
//!   `num_ledgers` and enforces positional ledger ordering on the wire.
//! - [`HandshakeRequestV2`] / [`HandshakeResponseV2`] / [`PeerAddress`] /
//!   [`RethPeerInfo`] (`handshake.rs`) — ignores unknown fields on the wire
//!   while canonical `irys_types::{PeerAddress, RethPeerInfo}` retain
//!   `#[serde(deny_unknown_fields)]` for strict TOML config parsing.
//! - [`NodeInfoV2`] (`node_info.rs`) — serializes `peerCount` as a string and
//!   omits HTTP-only metadata fields.
//!
//! **Adding a new wire type:**
//! 1. If its serde shape differs from `irys_types`, define it here with `From`
//!    / `TryFrom` impls and a roundtrip test in `tests.rs`.
//! 2. Add a `fixture_tests!` entry in `gossip_fixture_tests.rs`.
//!
//! Step 2 is enforced by `all_wire_types_have_fixture_coverage`, which parses
//! every source file in this directory with `syn` and verifies each public
//! type appears in the test sources.

mod block_index;
mod handshake;
mod node_info;

#[cfg(test)]
pub(crate) mod test_helpers;
#[cfg(test)]
mod tests;

pub(crate) use block_index::*;
pub(crate) use handshake::*;
pub(crate) use node_info::*;

// Canonical `irys_types` DTOs whose JSON serialization is byte-identical to
// the V2 gossip wire format (pinned by `gossip_fixture_tests.rs`).
// Both block header versions and strict data transaction input (including
// duplicate-key rejection and required metadataFormat) use canonical serde.
#[cfg(test)]
pub(crate) use irys_types::{
    BlockBody, CommitmentTransaction, CommitmentTypeV1, CommitmentTypeV2, IngressProof,
    IrysTransactionResponse,
    v2::{GossipDataRequestV2, GossipDataV2},
};
pub(crate) use irys_types::{
    DataTransactionHeader, GossipRequestV2, IrysBlockHeader, UnpackedChunk, v2::ChunkAnnouncement,
};

// Envelope/response types defined in `crate::types` and serialized directly
// into gossip HTTP responses.
pub(crate) use crate::types::{
    GossipResponse, HandshakeRequirementReason, RejectionReason, rejected_v2_json,
};
