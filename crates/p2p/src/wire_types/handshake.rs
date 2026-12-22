use irys_types::{H256, IrysAddress, IrysPeerId, IrysSignature, ProtocolVersion};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

/// Permissive wire DTO for [`irys_types::RethPeerInfo`].
///
/// Canonical `irys_types::RethPeerInfo` enforces `#[serde(deny_unknown_fields)]`
/// for strict TOML config parsing, whereas gossip handshakes and peer-list
/// responses must ignore unknown fields for forward compatibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RethPeerInfo {
    pub peering_tcp_addr: SocketAddr,
    #[serde(default)]
    pub peer_id: reth::transaction_pool::PeerId,
}

impl From<irys_types::RethPeerInfo> for RethPeerInfo {
    fn from(v: irys_types::RethPeerInfo) -> Self {
        Self {
            peering_tcp_addr: v.peering_tcp_addr,
            peer_id: v.peer_id,
        }
    }
}

impl From<RethPeerInfo> for irys_types::RethPeerInfo {
    fn from(v: RethPeerInfo) -> Self {
        Self {
            peering_tcp_addr: v.peering_tcp_addr,
            peer_id: v.peer_id,
        }
    }
}

/// Permissive wire DTO for [`irys_types::PeerAddress`].
///
/// Canonical `irys_types::PeerAddress` enforces `#[serde(deny_unknown_fields)]`
/// for strict TOML config parsing, whereas gossip handshakes and
/// `/gossip/v2/peer-list` responses must ignore unknown fields for forward
/// compatibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerAddress {
    pub gossip: SocketAddr,
    pub api: SocketAddr,
    pub execution: RethPeerInfo,
}

impl From<irys_types::PeerAddress> for PeerAddress {
    fn from(v: irys_types::PeerAddress) -> Self {
        Self {
            gossip: v.gossip,
            api: v.api,
            execution: v.execution.into(),
        }
    }
}

impl From<PeerAddress> for irys_types::PeerAddress {
    fn from(v: PeerAddress) -> Self {
        Self {
            gossip: v.gossip,
            api: v.api,
            execution: v.execution.into(),
        }
    }
}

/// Permissive wire DTO for [`irys_types::HandshakeRequestV2`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeRequestV2 {
    pub version: Version,
    pub protocol_version: ProtocolVersion,
    pub mining_address: IrysAddress,
    pub peer_id: IrysPeerId,
    pub chain_id: u64,
    pub address: PeerAddress,
    pub timestamp: u64,
    pub user_agent: Option<String>,
    pub consensus_config_hash: H256,
    pub signature: IrysSignature,
}

impl From<irys_types::HandshakeRequestV2> for HandshakeRequestV2 {
    fn from(v: irys_types::HandshakeRequestV2) -> Self {
        Self {
            version: v.version,
            protocol_version: v.protocol_version,
            mining_address: v.mining_address,
            peer_id: v.peer_id,
            chain_id: v.chain_id,
            address: v.address.into(),
            timestamp: v.timestamp,
            user_agent: v.user_agent,
            consensus_config_hash: v.consensus_config_hash,
            signature: v.signature,
        }
    }
}

impl From<HandshakeRequestV2> for irys_types::HandshakeRequestV2 {
    fn from(v: HandshakeRequestV2) -> Self {
        Self {
            version: v.version,
            protocol_version: v.protocol_version,
            mining_address: v.mining_address,
            peer_id: v.peer_id,
            chain_id: v.chain_id,
            address: v.address.into(),
            timestamp: v.timestamp,
            user_agent: v.user_agent,
            consensus_config_hash: v.consensus_config_hash,
            signature: v.signature,
        }
    }
}

/// Permissive wire DTO for [`irys_types::HandshakeResponseV2`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeResponseV2 {
    pub version: Version,
    pub protocol_version: ProtocolVersion,
    pub peers: Vec<PeerAddress>,
    pub timestamp: u64,
    pub message: Option<String>,
    pub consensus_config_hash: H256,
}

impl From<irys_types::HandshakeResponseV2> for HandshakeResponseV2 {
    fn from(v: irys_types::HandshakeResponseV2) -> Self {
        Self {
            version: v.version,
            protocol_version: v.protocol_version,
            peers: v.peers.into_iter().map(Into::into).collect(),
            timestamp: v.timestamp,
            message: v.message,
            consensus_config_hash: v.consensus_config_hash,
        }
    }
}

impl From<HandshakeResponseV2> for irys_types::HandshakeResponseV2 {
    fn from(v: HandshakeResponseV2) -> Self {
        Self {
            version: v.version,
            protocol_version: v.protocol_version,
            peers: v.peers.into_iter().map(Into::into).collect(),
            timestamp: v.timestamp,
            message: v.message,
            consensus_config_hash: v.consensus_config_hash,
        }
    }
}
