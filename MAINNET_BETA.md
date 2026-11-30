# Irys Mainnet Beta 
_Node Deployment Guide_
# Requirements
High level overview of the Irys Node Software requirements
## Operating System
The Irys node software is built for and tested on __Linux__, specifically on __Ubuntu 22/24.04__.

While the source may be compiled for other targets, MacOS or Windows, it is entirely untested on those platforms.
## CPU
The Irys node uses multiple CPU cores; more cores mean better performance on compute-heavy tasks. One core is dedicated to computing the VDF hashes used in mining. You’ll want a high-performance core (ideally with SHA extensions) to stay competitive with the network and mine efficiently.

**Note:** the Irys node will pin core 0 for its VDF calculations. This is expected to take up 100% of this core, almost constantly.

We recommend CPUs like the __AMD Ryzen 9 3900__ or __AMD EPYC 4344P__ as both have high enough single core performance.
## GPU
Irys supports GPU-based packing to speed up the preparation of storage for the protocol. Currently, this requires an NVIDIA CUDA-capable GPU, and packing speed scales with the number of CUDA cores. This has been tested on __NVIDIA 3090__ and __5090__ cards, and all modern NVIDIA GPUs should work.
## Storage
Miners provide storage to the network in the form of partitions. These partitions are optimized to take advantage of __22TB HDDs__.  The read speeds required to mine a partition are capped at ~100MB/s, well within the range of HDD transfer speeds so by design there is no advantage to deploying SSD storage.

The minimum amount of storage a miner can provide to the protocol is a full 22TB partition with the ability to pledge multiple partitions to the protocol.

We recommend formatting your drives with XFS - it has demonstrated the best characteristics (fast I/O, low space overhead) out of the suitable mainline file systems.

A mainnet partition is one file of 18.01 TiB. ext4's maximum file size is 16 TiB - 4 KiB, so that file does not fit. The node `set_len`s `chunks.dat` to the partition length before it opens the index, and that `set_len` returns `EFBIG` on ext4. The index is not migrated. `EFBIG` does not mean the disk is full. Use XFS, or another filesystem that can hold at least 18.01 TiB in one file.
# Building from source
First download the source for the latest tagged release at https://github.com/Irys-xyz/irys/releases (tagged mainnet-\*, DO NOT use the testnet-\* tagged releases!)
## Dependencies
* clang & a C/C++ build toolchain (the GPU packing kernel is written in CUDA C++, and some dependencies build C code)
* pkg-config

To build and enable NVIDIA GPU accelerated matrix packing you must have the latest CUDA toolkit (12.6+) and gcc-13 as well as g++ 13

See `.devcontainer/setup.sh` for more information.
## Compiling
Once you’ve installed the dependencies you can compile the build with

`cargo build --bin irys --release`

**Note:** the default configuration is to aggressively optimize for the machine (CPU & GPU) the compiler is operating on. For this reason, we heavily recommend compiling the binary on each distinct machine (non-identical CPU & GPU) instead of passing around the built binary
## Compile feature flags
`telemetry` - enables exporting of opentelemetry log & span collection.
*  Use the canonical `OTEL_EXPORTER_OTLP_ENDPOINT` env var to configure the opentelemetry endpoint to send both spans and logs to.

`nvidia` - enables CUDA accelerated packing. 

**Note:** GPU packing currently takes priority over CPU packing for bulk packing operations - future work will enable the node to use both simultaneously.

**Note:** Multiple GPUs are currently unsupported - ensure your highest performance card shows up as the first entry in `nvidia-smi` 
## Node Configuration
When it starts the Irys node will load its configuration from `./config.toml`, you can copy the template mainnet configuration from `crates/config/templates/mainnet_config.toml` and rename it  in the directory where you will run the executable.
Additionally, you can specify the full path to the configuration using the `CONFIG` env var.

Note that the “consensus” values that are in some of the other template configs are absent in the mainnet template. This is intentional as the “consensus” values for mainnet are hard coded into the node software itself.  It’s very important that all nodes operating on the network use the same set of hard coded consensus values.

```toml
 consensus = "Mainnet"
 node_mode = "Miner"
 sync_mode = "Full"
 base_directory = ".irys"
 mining_key = "0000000000000000000000000000000000000000000000000000000000000001"
 initial_stake_and_pledge_whitelist = []
 reward_address = "0x0000000000000000000000000000000000000000"
 stake_pledge_drives = false
 genesis_peer_discovery_timeout_millis = 10000
```

The main things to configure in this section of the template are `mining_key`, `reward_address`, `base_directory`

* `mining_key` is the hex encoded bytes of your node's private key which will be used for signing the blocks your node produces.
* `reward_address` is the hex encoded actress of the account that will receive the block rewards for any blocks your node produces. In most cases this will be the account address of your `mining_key` but it can be any valid account address you wish to receive the block rewards.
* `base_directory` is the path to the folder you want irys to store all it’s state in (consensus data)
**Note:** Irys will not store any protocol data in this folder, instead it will symlink to locations provided in the `submodules.toml` (see [Storage Configuration](#storage-configuration))

Next, you will notice a set of entries for "trusted peers" that look like the following:
```toml
# mainnet-node-1 (GENESIS)
[[trusted_peers]]
gossip = "194.164.87.66:9009"
api = "194.164.87.66:80"

[trusted_peers.execution]
peering_tcp_addr = "194.164.87.66:9010"

# mainnet-node-2
[[trusted_peers]]
gossip = "157.180.51.67:9009"
api = "157.180.51.67:8080"

[trusted_peers.execution]
peering_tcp_addr = "157.180.51.67:9010"

...
```

These are Irys-operated nodes that you can rely on to discover healthy peers and bootstrap your node onto the network.

Do not add random nodes to the trusted peers list. You generally shouldn’t remove the existing entries either, though the node can run without them if necessary.

Next is the section for configuring networking:
```toml
 [gossip]
 public_ip = "127.0.0.1"
 public_port = 8081
 bind_ip = "0.0.0.0"
 bind_port = 8081

 [http]
 public_ip = "127.0.0.1"
 public_port = 8080
 bind_ip = "0.0.0.0"
 bind_port = 8080

 [reth.network]
 use_random_ports = false
 public_ip = "127.0.0.1"
 public_port = 30303
 bind_ip = "0.0.0.0"
 bind_port = 30303
```
The Irys node exposes three web services, each on its own port:
* `[http]` for user transactions and node discovery
* `[gossip]` for peer handshakes and p2p communication
* `[reth.network]` for Reth peering (EVM P2P)
They should share the same IP, but each must run on a unique port to avoid conflicts.

**Note:** Reverse proxies are not currently supported, they will cause your node to have difficulty joining the network.

```toml
 [packing.local]
 cpu_packing_concurrency = 4
 gpu_packing_batch_size = 1024
```

The `[packing.local]` config controls how the node uses CPU and GPU resources for packing/unpacking chunks.

__CPU__ packing is faster per-chunk, ideal for validating chunks from other miners. Also used in syncing with the network initially.

__GPU__ packing is slower per core but can process thousands of chunks in parallel, making it best for bulk packing when packing a fresh partition for use in mining.
  * `cpu_packing_concurrency` sets how many CPU cores are used for parallel chunk operations.
  * `gpu_packing_batch_size` sets how many chunks are sent to the GPU at once. Typically this value is aligned with your GPU’s CUDA core count. If you don’t have a GPU, this value is ignored.

```toml
[vdf]
# parallel_verification_thread_limit = 4
```

 `parallel_verification_thread_limit` controls the maximum number of threads to use when validating VDF steps in blocks. Leave it commented out and it defaults to two below your core count — one core held back for the VDF thread, one for the rest of the node — never below 1, so a bigger host gets faster on its own. Set it only to pin a specific value. VDF validation is very CPU intensive, especially when syncing with the chain for the first time. The limit applies to each of the two verification thread pools — block prevalidation and full block validation — so a node doing both at once can use up to twice this many threads. The pools stay separate so prevalidation cannot be delayed behind a validation batch. The default and any value you pin are capped at the consensus `num_checkpoints_in_vdf_step`: the checkpoint pass gives one checkpoint to each thread, so threads beyond that count have nothing to do.

```toml
[[oracles]]
```
<!-- TODO: update below & config template once mainnet is updated with https://github.com/Irys-xyz/irys/pull/1046 -->
The `[[oracles]]` sections control the $IRYS price oracles your node will consult when producing a block. By default, the `mock` oracle is specified, but we support both Coingecko and Coinmarketcap as price sources - simply fill out the api_key and other configuration parameters and then uncomment the block to activate the oracle. Multiple oracles are supported, and the node will use the most recent price info out of all of them.

## Storage Configuration
To participate in mining on Irys you must provide drives for your assigned partitions to be stored on. Once provided and pledged the protocol will assign a partition hash which your node will use to pack your partition. Once packed the Irys node software will begin to mine the storage and you will be able to earn block rewards for any blocks you produce.

To tell the Irys Node Software what drives to use for partitions you must first configure them in the `<base directory>/irys_submodules.toml` (where `base_directory` is the one in your `config.toml`) - this file has a simple format:

```toml
submodule_paths = [
 "/mnt/storage_modules/submodule_0",
 "/mnt/storage_modules/submodule_1",
 "/mnt/storage_modules/submodule_2",
]
```

The irys node will automatically create symlinks to the specified mount points in the `<base_dir>/storage_modules` folder. 

Ensure the user running the executable has read-write permissions for drive.
# Running the node
Once you’ve configured the `./config.toml` file and `<base dir>/irys_submodules.toml` file, it’s time to run the node.

`cargo run --bin irys --release`

OR run the executable directly: 

`target/release/irys`

**Important:** you must run the node under a supervisor that automatically restarts it on exit (e.g. `systemd` with `Restart=always`, Docker with `--restart=unless-stopped`, or equivalent). This is a requirement, not a recommendation. Without one, the node stays offline after any crash until you manually restart it, falls behind the network, and stops earning rewards.

On any unrecoverable local fault — a failed DB read, a poisoned lock, a verifier thread panic, an internal arithmetic bug, etc. — the node exits the process immediately. There is no occurrence threshold, no retry, and no in-process recovery: a single unrecoverable fault ends the process and the supervisor must bring it back up.

**Behavioural change:** earlier releases logged these local faults and kept running. This release exits on the same conditions. If you are upgrading and do not already have an auto-restart supervisor in place, add one before running this build.

**Why:** when the node hits a local fault during block validation, it cannot tell whether the peer's block was actually valid or invalid — the failure was inside the node, not in the block. Marking the block either way risks forking off the network with silent data-level errors, so the safe response is to abort and let the supervisor restart the node clean from a known-good state.
## Auto Stake and Pledge
By default your mining address needs to be staked before your storage modules can be pledged and mined. When you are ready to do this, and your node has synchronised to the network head, change the `stake_pledge_drives` config value in `./config.toml` to `true` and restart your node. If you have the funds in your miners account the node will automatically stake your mining address and pledge any storage modules you’ve configured for mining on Irys.
## Logs
The node supports the conventional `RUST_LOG` environment variable to configure logging. By default, the logging level is set to `info`. Note that levels “below” info (`debug`, `trace`) are very high volume, but debug is recommended if you can support it, as it means we'll be able to diagnose any issues you’re having faster.
## Full node (non-mining)
A full node that tracks the current network state without participating in mining follows the same setup as a mining node with two exceptions:

1. Since the node will not provide storage, the `irys_submodules.toml` file should remain empty.
2. The `stake_pledge_drives` parameter in `.config.toml` should be set to `false`.

# Snapshots
A snapshot is a portable, content-addressed archive of an Irys node's chain state. It bundles the Irys consensus DB, the Reth execution DB, the Reth `static_files/`, the block index, and the genesis files into a single `.tar.zst` archive. A lagging node can be brought up to the snapshot's height without going through P2P sync.

Snapshots intentionally exclude node-identity material (mining key, peer list, JWT, discovery secret) and storage-module packing (chunks are XOR-packed with the source miner's address — non-portable). The importing node must supply its own `config.toml` and `irys_submodules.toml`; because packed chunks are bound to the source miner's address, the importing node packs its own storage modules from its `irys_submodules.toml` on first boot rather than restoring the source node's modules.

## Exporting a snapshot
The node should be stopped before exporting against its data directory. The tool can also run against a running node thanks to MDBX's MVCC, but a stopped node guarantees a clean tip and a consistent Reth `db/`↔`static_files/` pair — against a running node those two are copied at slightly different instants and can skew.

```sh
irys-cli snapshot export \
  --output /tmp/snapshot.tar.zst
```

The `--data-dir` is read from `config.toml`'s `base_directory` by default. Override with `--data-dir <path>` if needed. The schema and chain ID embedded in the archive are validated on import.

Flags:

- `--include-caches` — keep `CachedDataRoots`, `CachedChunksIndex`, `CachedChunks`, `IngressProofs` in the export. Off by default; these tables are rebuildable from canonical state.
- `--no-compact` — skip MDBX page compaction during the copy. Produces a larger archive faster.
- `--no-throttle-mvcc` — skip MVCC throttling. Faster but may stall a busy writer; only use against a stopped node.

## Importing a snapshot
The target data directory must be empty (or absent) unless `--force` is passed.

```sh
irys-cli snapshot import \
  --input /tmp/snapshot.tar.zst \
  --data-dir /var/lib/irys/.irys
```

The import flow validates the archive's `format_version`, `chain_id`, and `irys_schema_version`, refuses an archive containing more than one root manifest, verifies SHA-256 checksums on every declared file, sanity-opens both the staged consensus and Reth DBs before touching the target, then places state into `data-dir/`. An older `irys_schema_version` requires `--force` (migrations run on first boot); a schema newer than this binary is never importable, even with `--force`.

After import, populate `config.toml` with a fresh mining key, ensure `irys_submodules.toml` lists your storage drives, and start the node normally. On first boot the node packs its own storage modules from that configuration (the source node's packed chunks are not portable).

## Snapshot contents
| Layer | Included | Notes |
| --- | --- | --- |
| `irys_consensus_data/` (MDBX) | yes | `PeerListItems` always cleared; cache tables cleared unless `--include-caches`. |
| `reth/db/` (MDBX) | yes | All execution state. |
| `reth/static_files/` | yes | Header / receipt segments. |
| `block_index/` | yes | If present (some versions migrate this into the consensus DB). |
| `.irys_genesis.json` / `.irys_genesis_commitments.json` | yes | If present. |
| `reth/jwt.hex`, `reth/discovery-secret` | **no** | Node-local identity. |
| `reth/known-peers.json`, `reth/reth.toml`, `reth/blobstore/`, `reth/logs/`, `reth/invalid_block_hooks/` | **no** | Node-local or rebuildable. |
| `config.toml`, `irys_submodules.toml` | **no** | Per-node operator config. |
| Storage modules (packed chunks) | **no** | Bound to source miner's address; not portable. |
