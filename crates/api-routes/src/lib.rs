//! The one place the node's HTTP route layout is written down.
#![expect(
    non_snake_case,
    reason = "path parameter names are camelCase on the wire"
)]

pub mod problem;

/// An HTTP method a catalog route serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Method {
    Get,
    Head,
    Post,
    Put,
    Delete,
    Patch,
}

impl Method {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
            Self::Patch => "PATCH",
        }
    }
}

impl std::fmt::Display for Method {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One surface of the route catalog.
pub trait Route: Copy + std::fmt::Debug + 'static {
    const ALL: &'static [Self];
    fn template(self) -> &'static str;
    fn methods(self) -> &'static [Method];
    fn operation_id(self, method: Method) -> Option<&'static str>;
    fn passthrough(self) -> Option<&'static str>;
    fn head_exempt(self) -> Option<&'static str>;
}

macro_rules! routes {
    (
        $(#[$enum_meta:meta])*
        pub enum $name:ident {
            $(
                $(#[$variant_meta:meta])*
                $variant:ident => $template:literal
                { $($method:ident $(= $operation_id:literal)?),+ $(,)? }
                $(, passthrough = $passthrough:literal)?
                $(, no_head = $no_head:literal)?
                $(, fn $constructor:ident($($argument:ident : $argument_type:ty),+ $(,)?))?
                ;
            )+
        }
    ) => {
        $(#[$enum_meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name {
            $($(#[$variant_meta])* $variant,)+
        }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            #[must_use]
            pub const fn template(self) -> &'static str {
                match self { $(Self::$variant => $template,)+ }
            }

            #[must_use]
            pub const fn methods(self) -> &'static [Method] {
                match self {
                    $(Self::$variant => routes!(@methods $($no_head)? ; $($method),+),)+
                }
            }

            #[must_use]
            pub const fn operation_id(self, method: Method) -> Option<&'static str> {
                match (self, method) {
                    $($((Self::$variant, Method::$method) => routes!(@optional $($operation_id)?),)+)+
                    _ => None,
                }
            }

            #[must_use]
            pub const fn documented_operation_id(self, method: Method) -> &'static str {
                match self.operation_id(method) {
                    Some(operation_id) => operation_id,
                    None => panic!("route method is not a documented operation"),
                }
            }

            #[must_use]
            pub const fn passthrough(self) -> Option<&'static str> {
                match self { $(Self::$variant => routes!(@optional $($passthrough)?),)+ }
            }

            #[must_use]
            pub const fn head_exempt(self) -> Option<&'static str> {
                match self { $(Self::$variant => routes!(@optional $($no_head)?),)+ }
            }

            $($(
                #[doc = concat!("Build the request path for `", $template, "`.")]
                #[must_use]
                pub fn $constructor($($argument: $argument_type),+) -> String {
                    format!($template)
                }
            )?)+
        }

        impl Route for $name {
            const ALL: &'static [Self] = Self::ALL;
            fn template(self) -> &'static str { Self::template(self) }
            fn methods(self) -> &'static [Method] { Self::methods(self) }
            fn operation_id(self, method: Method) -> Option<&'static str> {
                Self::operation_id(self, method)
            }
            fn passthrough(self) -> Option<&'static str> { Self::passthrough(self) }
            fn head_exempt(self) -> Option<&'static str> { Self::head_exempt(self) }
        }

        $($(const _: () = assert!(!$passthrough.is_empty(), "passthrough reason is empty");)?)+
        $($(const _: () = assert!(!$no_head.is_empty(), "no_head reason is empty");)?)+
    };
    (@optional) => { None };
    (@optional $value:literal) => { Some($value) };
    (@methods $reason:literal ; $($method:ident),+) => {{
        routes!(@no_head_check $($method)*);
        &[$(Method::$method),+]
    }};
    (@no_head_check Head $($rest:ident)*) => { compile_error!("a no_head route also declares Head") };
    (@no_head_check $method:ident $($rest:ident)*) => { routes!(@no_head_check $($rest)*) };
    (@no_head_check) => { () };
    (@methods ; $($method:ident),+) => { routes!(@scan [$($method)*] $($method)*) };
    (@scan [$($all:ident)*] Head $($rest:ident)*) => { &[$(Method::$all),*] };
    (@scan [$($all:ident)*] $method:ident $($rest:ident)*) => {
        routes!(@scan [$($all)*] $($rest)*)
    };
    (@scan [$($all:ident)*]) => { routes!(@insert [] $($all)*) };
    (@insert [$($output:ident)*] Get $($rest:ident)*) => {
        &[$(Method::$output,)* Method::Get, Method::Head, $(Method::$rest),*]
    };
    (@insert [$($output:ident)*] $method:ident $($rest:ident)*) => {
        routes!(@insert [$($output)* $method] $($rest)*)
    };
    (@insert [$($output:ident)*]) => { &[$(Method::$output),*] };
}

routes! {
    /// Routes served on the public listener.
    pub enum PublicRoute {
        Index => "/" { Get };
        InfoRoot => "/v1/" { Get };
        Info => "/v1/info" { Get = "getNodeInfo" };
        Health => "/health" { Get = "getHealth" };
        Readyz => "/readyz" { Get = "getReadiness" };
        Block => "/v1/blocks/{block}" { Get = "getBlock" }, fn block(block: &str);
        BlockFull => "/v1/blocks/{block}/full" { Get = "getBlockFull" }, fn block_full(block: &str);
        Blocks => "/v1/blocks" { Get = "getBlocks" };
        BlockTreeForks => "/v1/block-tree/forks" { Get = "getBlockTreeForks" };
        CommitmentTx => "/v1/commitment-txs" { Post = "submitCommitmentTx" };
        Chunk => "/v1/chunks" { Post = "submitChunk" };
        ChunkByDataCommitmentOffset => "/v1/chunks/data-commitment/{ledgerId}/{dataCommitment}/{offset}"
            { Get = "getChunkByDataCommitmentOffset" },
            fn chunk_by_data_commitment_offset(ledgerId: u32, dataCommitment: &str, offset: u64);
        ChunkByLedgerOffset => "/v1/chunks/ledger/{ledgerId}/{ledgerOffset}"
            { Get = "getChunkByLedgerOffset" },
            fn chunk_by_ledger_offset(ledgerId: u32, ledgerOffset: u64);
        ExecutionRpc => "/v1/execution-rpc" { Post = "executionRpc" },
            passthrough = "the reth JSON-RPC response is forwarded unchanged";
        Genesis => "/v1/genesis" { Get = "getGenesis" };
        NetworkConfig => "/v1/network/config" { Get = "getNetworkConfig" };
        NetworkPeers => "/v1/network/peers" { Get = "getNetworkPeers" };
        Tip => "/v1/tip" { Get = "getTip" };
        PriceStake => "/v1/prices/commitment/stake" { Get = "getStakePrice" };
        PriceUnstake => "/v1/prices/commitment/unstake" { Get = "getUnstakePrice" };
        PricePledge => "/v1/prices/commitment/pledge/{userAddress}"
            { Get = "getPledgePrice" }, fn price_pledge(userAddress: &str);
        PriceUnpledge => "/v1/prices/commitment/unpledge/{userAddress}"
            { Get = "getUnpledgePrice" }, fn price_unpledge(userAddress: &str);
        Price => "/v1/prices/{ledgerId}/{size}" { Get = "getPrice" },
            fn price(ledgerId: u32, size: u64);
        Tx => "/v1/txs" { Post = "submitTx" };
        TxById => "/v1/txs/{txId}" { Get = "getTx" }, fn tx_by_id(txId: &str);
        TxStatus => "/v1/txs/{txId}/status" { Get = "getTxStatus" }, fn tx_status(txId: &str);
        TxPromotionStatus => "/v1/txs/{txId}/promotion-status" { Get = "getTxPromotionStatus" },
            fn tx_promotion_status(txId: &str);
        TxIngressStatus => "/v1/txs/{txId}/ingress-status" { Get = "getTxIngressStatus" },
            fn tx_ingress_status(txId: &str);
        TxLocalDataStartOffset => "/v1/txs/{txId}/local/data-start-offset"
            { Get = "getTxLocalDataStartOffset" }, fn tx_local_data_start_offset(txId: &str);
        Anchor => "/v1/anchor" { Get = "getAnchor" };
        Balance => "/v1/balances/{address}" { Get = "getBalance" }, fn balance(address: &str);
        LedgerMinerSummary => "/v1/ledgers/{ledgerId}/miners/{minerAddress}/summary"
            { Get = "getLedgerMinerSummary" }, fn ledger_miner_summary(ledgerId: u32, minerAddress: &str);
        LedgerMinerAssignments => "/v1/ledgers/{ledgerId}/miners/{minerAddress}/assignments"
            { Get = "getLedgerMinerAssignments" }, fn ledger_miner_assignments(ledgerId: u32, minerAddress: &str);
        MinerAssignments => "/v1/miners/{minerAddress}/assignments"
            { Get = "getMinerAssignments" }, fn miner_assignments(minerAddress: &str);
        LedgerOffsetTx => "/v1/ledgers/{ledgerId}/offsets/{offset}/tx"
            { Get = "getTxByLedgerOffset" }, fn ledger_offset_tx(ledgerId: u32, offset: u64);
        LedgerSlotTx => "/v1/ledgers/{ledgerId}/slots/{slotIndex}/offsets/{offset}/tx"
            { Get = "getTxBySlotOffset" },
            fn ledger_slot_tx(ledgerId: u32, slotIndex: u32, offset: u64);
        LedgerTxs => "/v1/ledgers/{ledgerId}/txs" { Get = "getTxsByLedgerOffsetRange" },
            fn ledger_txs(ledgerId: u32);
        LedgerSlotTxs => "/v1/ledgers/{ledgerId}/slots/{slotIndex}/txs"
            { Get = "getTxsBySlotOffsetRange" }, fn ledger_slot_txs(ledgerId: u32, slotIndex: u32);
        EpochCurrent => "/v1/epochs/current" { Get = "getCurrentEpoch" };
        EpochCurrentPartitionAssignments => "/v1/epochs/current/partition-assignments"
            { Get = "getCurrentEpochPartitionAssignments" };
        EpochLatest => "/v1/epochs/latest" { Get = "getEpochLatest" };
        EpochLedgerSummary => "/v1/epochs/latest/ledgers/{ledgerId}"
            { Get = "getEpochLedgerSummary" }, fn epoch_ledger_summary(ledgerId: u32);
        LedgerSlot => "/v1/epochs/latest/ledgers/{ledgerId}/slots/{slotIndex}"
            { Get = "getLedgerSlot" }, fn ledger_slot(ledgerId: u32, slotIndex: u32);
        StorageCapacity => "/v1/storage/capacity" { Get = "getStorageCapacity" };
        StorageIntervals => "/v1/storage/ledgers/{ledgerId}/slots/{slotIndex}/intervals/{chunkType}"
            { Get = "getStorageIntervals" },
            fn storage_intervals(ledgerId: u32, slotIndex: u32, chunkType: &str);
        StorageCounts => "/v1/storage/ledgers/{ledgerId}/slots/{slotIndex}/counts"
            { Get = "getStorageCounts" }, fn storage_counts(ledgerId: u32, slotIndex: u32);
        PartitionIntervals => "/v1/storage/partitions/{partitionHash}/intervals/{chunkType}"
            { Get = "getPartitionIntervals" },
            fn partition_intervals(partitionHash: &str, chunkType: &str);
        StoragePersisted => "/v1/storage/ledgers/{ledgerId}/slots/{slotIndex}/persisted"
            { Post = "submitPersistedOffsets" }, fn storage_persisted(ledgerId: u32, slotIndex: u32);
        MempoolStatus => "/v1/mempool/status" { Get = "getMempoolStatus" };
        MempoolTxs => "/v1/mempool/txs" { Get = "getMempoolTxs" };
        MiningInfo => "/v1/mining/info" { Get = "getMiningInfo" };
        Supply => "/v1/supply" { Get = "getSupply" };
        // No operation id: the document is not an operation inside itself.
        OpenApi => "/openapi.json" { Get };
    }
}

routes! {
    /// Compatibility routes for callers of the previous release.
    pub enum LegacyRoute {
        Block => "/v1/block/{block}" { Get };
        BlockFull => "/v1/block/{block}/full" { Get };
        BlockIndex => "/v1/block-index" { Get };
        Tx => "/v1/tx" { Post };
        TxById => "/v1/tx/{txId}" { Get };
        TxStatus => "/v1/tx/{txId}/status" { Get };
        TxPromotionStatus => "/v1/tx/{txId}/promotion-status" { Get };
        TxLocalDataStartOffset => "/v1/tx/{txId}/local/data-start-offset" { Get };
        Chunk => "/v1/chunk" { Post };
        Price => "/v1/price/{ledgerId}/{size}" { Get };
        LedgerOffsetTx => "/v1/ledger/{ledgerId}/offset/{offset}/tx" { Get };
        PeerList => "/v1/peer-list" { Get };
        Ready => "/v1/ready" { Get };
    }
}

routes! {
    /// Routes mounted only when the internal API is enabled.
    pub enum InternalRoute {
        BlocksStream => "/internal/blocks/stream" { Get },
            no_head = "the response is an unbounded event stream";
        BlocksEvents => "/internal/blocks/events" { Get };
        BlockByHeight => "/internal/blocks/{height}" { Get }, fn block_by_height(height: u64);
        BlocksRange => "/internal/blocks" { Get };
        ChunksRange => "/internal/chunks" { Get };
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{InternalRoute, LegacyRoute, Method, PublicRoute, Route};

    fn assert_surface<R: Route>(routes: &[R]) {
        let templates: BTreeSet<_> = routes.iter().map(|route| route.template()).collect();
        assert_eq!(
            templates.len(),
            routes.len(),
            "route templates must be unique"
        );

        let operation_ids: Vec<_> = routes
            .iter()
            .flat_map(|route| {
                route
                    .methods()
                    .iter()
                    .filter_map(|method| route.operation_id(*method))
            })
            .collect();
        let unique_operation_ids: BTreeSet<_> = operation_ids.iter().copied().collect();
        assert_eq!(unique_operation_ids.len(), operation_ids.len());

        for route in routes {
            assert!(
                !route.methods().is_empty(),
                "{} has no method",
                route.template()
            );
            let methods: BTreeSet<_> = route.methods().iter().copied().collect();
            assert_eq!(methods.len(), route.methods().len());
            if route.methods().contains(&Method::Get) && route.head_exempt().is_none() {
                assert!(route.methods().contains(&Method::Head));
            }
        }
    }

    #[test]
    fn public_route_catalog_is_well_formed() {
        assert_surface(PublicRoute::ALL);
    }

    #[test]
    fn internal_route_catalog_is_well_formed() {
        assert_surface(InternalRoute::ALL);
        assert_eq!(
            InternalRoute::BlocksStream.head_exempt(),
            Some("the response is an unbounded event stream")
        );
    }

    #[test]
    fn legacy_route_catalog_is_well_formed() {
        assert_surface(LegacyRoute::ALL);
        assert!(LegacyRoute::ALL.iter().all(|route| {
            route
                .methods()
                .iter()
                .all(|method| route.operation_id(*method).is_none())
        }));
    }

    #[test]
    fn ledger_epoch_and_storage_routes_use_the_plural_numeric_contract() {
        assert_eq!(
            PublicRoute::LedgerMinerSummary.template(),
            "/v1/ledgers/{ledgerId}/miners/{minerAddress}/summary"
        );
        assert_eq!(
            PublicRoute::MinerAssignments.template(),
            "/v1/miners/{minerAddress}/assignments"
        );
        assert_eq!(
            PublicRoute::LedgerOffsetTx.template(),
            "/v1/ledgers/{ledgerId}/offsets/{offset}/tx"
        );
        assert_eq!(
            PublicRoute::LedgerSlotTxs.template(),
            "/v1/ledgers/{ledgerId}/slots/{slotIndex}/txs"
        );
        assert_eq!(PublicRoute::EpochCurrent.template(), "/v1/epochs/current");
        assert_eq!(
            PublicRoute::StorageIntervals.template(),
            "/v1/storage/ledgers/{ledgerId}/slots/{slotIndex}/intervals/{chunkType}"
        );
        assert_eq!(
            PublicRoute::PartitionIntervals.template(),
            "/v1/storage/partitions/{partitionHash}/intervals/{chunkType}"
        );
        assert_eq!(
            LegacyRoute::LedgerOffsetTx.template(),
            "/v1/ledger/{ledgerId}/offset/{offset}/tx"
        );
    }

    #[test]
    fn execution_rpc_is_post_only_passthrough() {
        assert_eq!(PublicRoute::ExecutionRpc.methods(), &[Method::Post]);
        assert!(PublicRoute::ExecutionRpc.passthrough().is_some());
    }

    #[test]
    fn probes_are_unversioned_and_removed_routes_are_legacy_only() {
        assert_eq!(PublicRoute::Health.template(), "/health");
        assert_eq!(PublicRoute::Readyz.template(), "/readyz");
        assert_eq!(LegacyRoute::Ready.template(), "/v1/ready");
        assert_eq!(LegacyRoute::PeerList.template(), "/v1/peer-list");
        assert!(
            !PublicRoute::ALL
                .iter()
                .any(|route| matches!(route.template(), "/v1/ready" | "/v1/peer-list"))
        );
    }
}
