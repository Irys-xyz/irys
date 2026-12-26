# Storage module indexes

Each submodule keeps its index in `rocks/` (RocksDB v1). RocksDB v1 is the
only submodule index engine; the node's consensus and cache databases remain
on MDBX.

If a submodule directory still contains a legacy `db/mdbx.dat` without a
complete `rocks/` directory, open refuses to start so a node that skipped
the MDBX-to-RocksDB migration release cannot silently open an empty index
over unmigrated rows. Start an earlier migration-capable release first, or
clear that submodule directory to resync from scratch.

## First open

Open sets the logical size of `chunks.dat` and does not allocate blocks.
ext4 returns `EFBIG` when the file is larger than 16 TiB - 4 KiB. A
mainnet partition is 18.01 TiB, so that file does not fit. The built-in
testnet consensus (`consensus = "Testnet"`) opens that same 18.01 TiB
file. 12.37 TiB is only the Custom scaffold in `testnet_config.toml`
(`num_chunks_in_partition = 51872000`). A live testnet node does not load
that scaffold. Open refuses. `EFBIG` is not a free-space error. Format the
drive with XFS, or use another filesystem whose maximum file size is at
least 18.01 TiB. That limit applies to mainnet and to the built-in
testnet. When the file fits, the open reserves a short or holey
`chunks.dat` to the full partition (`fallocate` mode 0). A 4.0.8 file is
sparse, so the reserve runs, and on a large file that reserve can
dominate the first open. `EOPNOTSUPP` leaves the file sparse. Any other
`fallocate` error fails the open.

Startup reads every configured drive's `packing_params.toml` before it
opens any. A missing file is a fresh, empty drive. A file that cannot be
read or parsed, or that is foreign (a newer file version, another chain
id, another genesis hash, or another packing address), stops startup with
an error that names the drive path and the reason. No drive is skipped:
fix or clear that drive, or remove its path from
`.irys_submodules.toml`, and start again.

The partition hash and packing address do not replace the chain id and
genesis hash. A partition hash that is not assigned to this miner can be a
partition released on this chain, or a drive from another chain. The first
is wiped and used again. The second must not be wiped. Only a recorded
chain identity proves the first. The trusted assigned height is a height on
one chain, so it is valid only with that identity. Two chains that share
history share partition hashes, and the genesis hash too when they share
genesis. The chain id is an entropy input, so only it separates such a
drive: its bytes would unpack wrong on this chain. The genesis hash
separates a chain reset that keeps the same chain id. The chain id is
checked at open, before the node knows the genesis hash.

A drive whose packing file was written before format v2 (a v1 file)
records no chain and no trusted assigned height. While this miner is
assigned the partition the file records, the drive keeps it, and the first
in-sync epoch whose block is in the block index rewrites the file as v2
(an epoch orphaned before it is indexed stamps nothing). When that partition is no longer
assigned to this miner, the node cannot prove that the drive was released
on this chain, so it never wipes the drive: the drive stays idle and keeps
its bytes. The log shows the verdict `wait`. Its reason names the recorded
partition and says it is not provably released on this chain. An unassigned
v2 file with no trusted assigned height also waits. To use such a drive
again, remove everything in its directory and restart: the node then sees
a fresh, empty drive.

Open never changes what a drive holds. Startup opens every drive parked:
the recorded assignment is kept in the packing file but not taken, so
the drive mines nothing. A parked open is not read-only: normal recovery
and reconciliation still run and may update the labels and the index (for
example, removing tx coverage over `Uninitialized` spans). The storage
module service then applies the startup verdict from the first assignment
update, through the same code
as every later epoch. An open given an assignment the file does not
record is refused, and so is a module whose submodule packing files do
not all record the same partition, ledger and slot (a file that records
none, or a missing one, beside a recorded one counts). A crash during a
full wipe is still finished at open from its reset marker.

The service keeps the stored bytes when the drive keeps its partition on
the same ledger slot, and when capacity gains a ledger. Leaving a ledger
(another ledger, another slot, or capacity) keeps the partition's
entropy. Entropy depends on the packing address, partition hash, chunk
offset, chain id, packing iteration count and chunk size. Ledger and slot
are not inputs. `Entropy` spans keep their bytes and checksum-only rows.
Every other span is rewritten to `Uninitialized`, and the old slot's tx
coverage and data-root placements are dropped, before the file
names the new slot. No reset marker is written: a crash before the file
names the new slot restarts with the old slot recorded. The next startup
verdict repeats the exit when its epoch still asks for another slot. When
it asks for the recorded slot again, the drive keeps that slot, and what
the interrupted exit already did stays done: the spans it rewrote stay `Uninitialized`
and the rows it dropped are not restored (the data is packed and synced
again). Only the `Uninitialized` spans are packed. A different partition
clears the whole index and rewrites every interval to `Uninitialized`.
The `chunks.dat` bytes stay until a later pack overwrites them.

A drive is never moved off a ledger slot, or released, on an epoch older
than the assignment its packing file records: the verdict waits for a
later epoch. Gaining a slot is not held back the same way. When a reorg
makes an older epoch canonical again and that epoch puts a capacity
partition back on a ledger slot, the drive takes the slot at once: that
destroys nothing (data is written over entropy only where data goes),
and the canonical chain says the slot is this drive's. When a store
records a trusted assigned height, it keeps the higher of the existing
height and the epoch height. The trusted height never decreases, so the
guard keeps working after a restart.

A store that does not wait for the block index (gaining a ledger, or a
placement on a drive that records no partition) can record the height of
an epoch that is not indexed yet. If a reorg then drops that epoch block,
the drive waits until the new fork reaches the same epoch height. Epoch
heights are fixed, so the new fork's epoch block is at that height and
the height guard clears there. A slot exit or a release that epoch asks
for then also waits until that block is in the block index.

A slot exit, a release, or a reset that replaces a recorded partition
runs only once its epoch block is in the block index, so a restart
restores that epoch and asks for the same move. Until then the drive is
parked and the update is applied again once migration indexes the block.
Known gap, tied to finality: an indexed block stays inside the reorg
window until it leaves the block tree (`block_tree_depth` blocks; 100 on
mainnet, while migration is 6 blocks behind the tip). A partition
recovery of 7 to 100 blocks that truncates the index below an epoch a
drive already applied does not undo that move. The packing file keeps
that epoch's assigned height, so the drive parks until an epoch at or
above it, and the canonical slot's data, already uninitialized or wiped,
must be fetched again. A restart after such a recovery restores the
truncated index, not the epoch the drive moved under.

While the node runs, a drive I/O error on a path that changes what a
drive holds (storing an assignment or the packing params, the v2 stamp,
a release wipe, a full reset, the keep-entropy slot exit, a term-slot
expiry) logs the module id, its path, the operation and the error, and
aborts the process at once: nothing can write to a drive after it.
Nothing is retried. The abort leaves the drive as a crash at that point
would. For a single-submodule drive the next start brings it to a
consistent state: a full wipe's reset marker is finished at open, and
the startup verdict repeats the slot exit (old slot still recorded) or
adopts the new slot (the rename already happened). A module with several
submodules writes each submodule's `packing_params.toml` in turn: a
fault between two of those writes leaves them recording different
assignments, and open refuses the module without reconciling it. Follow
the procedure in that error: restore mutually consistent submodule
metadata from a known-good state, or clear the whole module. Chunk data paths (mining reads,
packing writes, sync and serving reads, checksum checks) are not
changed by this.

Mining recall reads
`chunks.dat` with `O_DIRECT` (`storage.recall_direct_io`, default true).
A direct read of a range that still has dirty buffered pages returns the
new bytes. Linux writes that range back before the direct read (XFS and
ext4 iomap). On a filesystem that accepts `O_DIRECT` and does not write
dirty pages back first, a recall can hash bytes that are not the latest
write. An open that returns `EINVAL` or `EOPNOTSUPP` logs one
warning and keeps the buffered descriptor. Any other errno
fails module open. Durable points wait up to
`min_durable_interval_ms` (250), and `intervals.json` completion
rewrites wait up to `intervals_persist_secs` (30), once the disk lane
can run. A mining recall holds that lane until its `pread` returns.
`storage.recall_io_priority` (default true) controls that hold: when
false, a recall does not hold the disk and packing, data sync, and
serving share it with the recall preads.
A write-ahead `Interrupted` mark is still written before the `pwrite`.
`NodeConfig::testing()` sets `recall_direct_io`
false and both of those intervals to 0. A config that sets only
`num_writes_before_sync` still takes the other defaults.

A fresh RocksDB index is RocksDB v1. The marker in `rocks/SCHEMA` is
`irys-submodule-index rocksdb 1`. The metadata schema row is
`irys-submodule-index rocksdb 1 data-commitment-keys`. An old metadata row
that holds the file marker is upgraded only when the index has no data
rows. Any other marker is refused; restore the directory from a backup or
reset the storage module.

Feature flags are a metadata row of 24 bytes: three little-endian u64
bitsets, `compat`, then `ro_compat`, then `incompat`. A missing row
means all zeros. Once RocksDB chunk intervals are written, this release
sets `ROCKS_V1_INCOMPAT_CHUNK_INTERVALS` (`incompat` bit 0, `1 << 0`)
and retires legacy `intervals.json` / `mid_write_intervals.json` files;
older binaries that do not understand bit 0 refuse to open the index. An
unknown `incompat` bit refuses every open. The error names the bits and
says this binary is too old. An unknown `ro_compat` bit refuses a
writable open and still allows a read-only open. An unknown `compat` bit
is ignored.

Open reads the on-disk column-family list and opens every family. A
family this binary does not know is opened with auto compaction
disabled, so this process does not rewrite that family's SSTs. The node
does not read, write, or drop it, and logs the name once. A writable
open refuses a family whose stored options set a prefix extractor.
Recovery would flush that family's WAL with default table options and
drop the extractor. A read-only open does not flush, so it still opens.

A later change that old binaries can ignore sets a `compat` or
`ro_compat` bit and keeps the RocksDB v1 file marker. The metadata schema
row identifies the key layout. This release uses the
`data-commitment-keys` row while the file stays RocksDB v1.

An existing database must already contain every RocksDB v1 family. Open
does not create a missing family. Restore the directory or reset the
storage module. A new directory creates all families.

RocksDB v1 stores placements in `PlacementIntervals` and offset rows in
`ChunkMetaByOffset`. An offset row holds the data proof when one is stored,
and the CRC32C of the packed chunk when one was written. The data proof
is a data tree v2 chunk proof: `be32(c) ‖ R_c`, then the sibling hashes
from that chunk leaf to the data tree root. The length is 36 bytes plus a
multiple of 32. It holds no chunk hash. `ChunkOffsetsByContentHash`
is retired: it stays empty (see below). A checksum with no proof is an entropy row. It is not a data
chunk.

RocksDB v1 metadata values are raw. The packing value is 41 bytes:
version `1`, the 20-byte packing address, iterations as a big-endian
`u32`, chunk size as a big-endian `u64`, and chain id as a big-endian
`u64`. The reset marker and the checksum-complete flag are the raw
byte `01`. The node writes the packing record on open.

The checksum, a flags byte and a format byte are a trailer after
the proof, not a header: neighbouring proofs share their upper siblings,
and block compression keeps more of that sharing
when each value starts with the proof (measured at 1–3 bytes per chunk less than a header; see
`encode_offset_meta`). The measurement predates the 36-byte prefix. RocksDB v1 does not store the tx path. Mining
derives that path from the consensus database.

## RocksDB v1 format

One RocksDB directory per submodule. The comparator is bytewise. Numeric
fields below are big-endian except the Metadata key and the CRC32C word.
Baseline compression is LZ4. Baseline block size is 64 KiB. Baseline uses
a two-level index. A bloom, when present, is a full filter at 10 bits per
key. Partitioned filters are on in the baseline when that family has a
bloom. Blob files are off in the baseline. The offset family still runs
blob GC so an older blob file can be rewritten inline.

`rocks/SCHEMA` stores `irys-submodule-index rocksdb 1\n` (31 bytes,
newline included). Metadata key 1 stores
`irys-submodule-index rocksdb 1 data-commitment-keys\n` (52 bytes,
newline included).

A full scan of a family that has a prefix extractor sets
`total_order_seek`. A prefix lookup leaves that flag off and sets
`prefix_same_as_start`.

### ChunkMetaByOffset

Key: partition offset, `u32`, 4 bytes.

Value: the proof bytes when the proof flag is set, then the CRC32C `u32`
little-endian when the checksum flag is set, then `flags u8`, then
`format u8 = 1`. Flag `0x01` means a proof is present. Flag `0x02` means
the CRC32C word is present. Any other flag bit, or a format byte other
than 1, fails decode. A stored CRC of 0 is a real checksum. Unknown is
the checksum flag being unset. A checksum-only row is 6 bytes. A proof
with a checksum is `proof_len + 6`. A proof without a checksum is
`proof_len + 2`. An empty proof, or bytes before a checksum-only trailer,
is not a row. Both fields absent deletes the row.

No prefix extractor. Bloom is off in the baseline. It is on when the
offset-family bloom or the all-family bloom is selected.

### PlacementIntervals

Key: inclusive start, `u32`, 4 bytes.

Value: 96 bytes. `end u32` at 0, `data_root` 32 bytes at 4, `tx_start i32`
at 36, `data_size u64` at 40, `ledger u32` at 48, `block_height u64` at
52, `tx_index u32` at 60, and `data_commitment` 32 bytes at 64.
`u32::MAX` and `u64::MAX` read back as unset for the ledger, the height,
and the tx index.

No prefix extractor. Bloom is off unless every family has a bloom.

### DataRootPlacements

Key: `data_commitment`, 32 bytes, then the interval start `u32`. The key is
36 bytes and has no separator. The family keeps its old on-disk name.

Value: 48 bytes. `end u32` at 0, `tx_start i32` at 4, `data_size u64` at
8, and `data_root` 32 bytes at 16.

Prefix extractor `rocksdb.FixedPrefix.32`. A lookup seeks the 32-byte
data commitment. It sets `prefix_same_as_start` and does not set
`total_order_seek`. A full scan sets `total_order_seek`. The prefix bloom
is always on at 10 bits per prefix. `whole_key_filtering` is false. The
memtable prefix bloom ratio is 0.1.

### PendingBodyMigrations

Retired. `DataSyncService` is the sole `Entropy -> Data` owner, so nothing
writes or reads this family. It is still opened so existing RocksDB v1
directories keep their layout and open cleanly. Writable opens durably clear
any stale pre-upgrade rows left in this family (read-only opens never mutate
disk). `audit_index` reports any row in it as a finding.

No prefix extractor. Bloom is off unless every family has a bloom.

### ChunkOffsetsByContentHash

Retired. A data tree v2 chunk proof holds no chunk hash, so nothing
writes or reads this family. It is still opened with the options below,
so an existing directory keeps its layout and opens. `audit_index`
reports any row in it as a finding.

Key: content hash, 32 bytes, then the partition offset `u32`. 36 bytes.

Value: empty.

Prefix extractor `rocksdb.FixedPrefix.32`. Memtable prefix bloom ratio
0.1. `whole_key_filtering` is false. The bloom is always on, 10 bits per
prefix. A lookup of one hash sets `prefix_same_as_start` and does not set
`total_order_seek`. A scan of every hash sets `total_order_seek`.

### Metadata

Key: `u32` little-endian, 4 bytes. This is not the big-endian `u32` used
by the other families.

| Key | Name | Value |
| --- | --- | --- |
| 1 | schema | Raw marker, 52 bytes: `irys-submodule-index rocksdb 1 data-commitment-keys\n`. |
| 2 | reset | Raw byte `01`. Readers test presence. Delete removes the key. |
| 3 | partition hash | Raw 32 bytes. Absent until the module is assigned. `clear` deletes this key. |
| 4 | packing record | 41 bytes: version `1`, packing address (20), iterations (`u32` big-endian), chunk size (`u64` big-endian), chain id (`u64` big-endian). Written on first open. Open checks it against the parameters valid for this module. |
| 5 | checksum scan complete | Raw byte `01`. Absent means unset. Reset deletes this key. `clear` does not. |
| 6 | feature flags | 24 bytes: `compat`, `ro_compat`, `incompat`, each a little-endian `u64`. Absent means all zeros. |

Reads are point gets of a known key. An unknown key is not scanned. No
prefix extractor. Bloom is off unless every family has a bloom.

### Feature flags

Metadata key 6, described above. RocksDB v1 sets no bits. Open refuses an
unknown `incompat` bit, refuses a writable open on an unknown `ro_compat`
bit, and ignores an unknown `compat` bit.

### default

Empty. Created so open does not attach a private cache. Same options as
Metadata, so no prefix extractor. Not a schema table.

### Ceilings

Partition offsets are `u32`. A key cannot name an offset above
`2^32 - 1`. A writer that builds a partition offset from a wider integer
uses `try_from` and returns an error.

`tx_start` is `i32`. It is a value field on the placement and the data-root
row. A start that does not fit in `i32` is an error.
A negative start means the tx began before this module. Big-endian order
places a negative `tx_start` after every non-negative value. No scan
orders by that field.

A placement extent is `[tx_start, tx_start + ceil(data_size / chunk_size) - 1]`.
The chunk count and a partition offset used in that comparison must fit
in `i32`. A value that does not fit is an error.

`data_size` is `u64` and is not narrowed on encode. `ledger` and
`tx_index` use `u32::MAX` as unset, so a stored id must not be that
value. `block_height` uses `u64::MAX` as unset.

An inclusive offset span is deleted and bounded as a half-open range.
The exclusive end is `end + 1`. When `end` is `u32::MAX`, the end key is
the 4-byte max key plus a trailing `0`, which sorts after every 4-byte
offset.

### Incomplete directories

A first open that crashes after RocksDB creates `CURRENT` and before it
writes `SCHEMA` has no `CONVERTING` file. Delete that `rocks/` directory
and start the node again.

A directory whose `rocks/SCHEMA` is the RocksDB v1 marker and that has no
`rocks/CURRENT` is not a new database. `CURRENT` names the manifest. Open
refuses that directory and does not create an empty index. Restore
`CURRENT`, then start the node. Any other marker is an unrecognised layout.
Open does not rewrite it.

## Corrupt intervals.json

Stop the node. Each submodule directory has an `intervals.json`. It
records which offsets are `Data`, `Entropy`, `Uninitialized`, or
`Interrupted`. Open fails when that file cannot be parsed, and the error
names the path.

Move that `intervals.json` aside. Clear this submodule directory
(index, intervals.json, chunks.dat) and start the node. The module packs again.
Do not write `Data` back by hand. A span the node cannot trust is
`Uninitialized`, and open drops presence rows that are not under `Data`.

## RocksDB Tuning & Fast-Path Operations

Each submodule runs its own RocksDB instance sharing one process-wide block
cache (`database.rocksdb_block_cache_bytes`, default `1 GiB`), one shared
`WriteBufferManager` (`database.rocksdb_write_buffer_bytes`, default `512 MiB`),
and shared flush/compaction thread pools (`database.rocksdb_flush_threads`,
`database.rocksdb_compaction_threads`).

### Per-Column-Family Memtable Sizing

Defined in `crates/database/src/submodule/rocks.rs` (`column_options`):

| Column Family | `write_buffer_size` | `max_write_buffer_number` | Why |
| --- | --- | --- | --- |
| `ChunkMetaByOffset` (`Cf::OffsetMeta`) | `64 MiB` | `3` | High-volume multi-KiB chunk proofs + CRCs. 3 buffers absorb burst ingest while a flush runs on HDD without hitting a hard write stop. |
| `PlacementIntervals` (`Cf::Interval`) | `4 MiB` | `2` | Low-volume (96 B/tx) and read with `SeekForPrev` (`floor_raw`, `scan_placement_spans`). A 64 MiB buffer lets 100k–500k slot-exit tombstones linger unflushed, making `SeekForPrev` walk `InlineSkipList::FindLessThan` in `O(T log N)`. |
| `DataRootPlacements` (`Cf::DataRoots`) | `4 MiB` | `2` | Uses `memtable_prefix_bloom_ratio = 0.1`. At `4 MiB`, the bloom arena is `~410 KiB`/DB (~16 MiB across 40 submodules) instead of `6.4 MiB`/DB (~256 MiB, half the shared `WriteBufferManager`). |
| `Metadata` (`Cf::Metadata`) | `1 MiB` | `2` | Tiny metadata rows + coalesced chunk-type intervals. Small buffer bounds fallback scan tombstone depth. |
| `PendingBodyMigrations`, `ChunkOffsetsByContentHash` | `256 KiB` | `2` | Retired/empty families kept only for on-disk layout compatibility. |

### Range-Tombstone Hygiene

`RocksWrite::delete_offset_range` and `delete_presence_ranges_one` both enforce
`RANGE_TOMBSTONE_KEY_LIMIT` (`64` keys): spans with `<= 64` visible keys emit
point deletes instead of `DeleteRange`, preventing `FragmentedRangeTombstoneList`
accumulation on `ChunkMetaByOffset` iterators (which run on every mining recall).

### Fast-Path Symptom → Config Guide

| Observed Symptom (`rocks/LOG` or metrics) | Likely Cause | Knob to Change | Where |
| --- | --- | --- | --- |
| 100% CPU in `DBIter::SeekForPrev` / `InlineSkipList::FindLessThan` | Unflushed tombstones in a reverse-seek CF (`Metadata` or `Interval`) | Lower that CF's `write_buffer_size` or avoid `SeekForPrev` on hot paths | `column_options()` in `crates/database/src/submodule/rocks.rs` |
| Constant tiny flushes across many submodules (`Flush(GB)` high, small L0 SSTs) | Shared `WriteBufferManager` pinned near 7/8 trigger by per-DB memtable arenas | Raise `database.rocksdb_write_buffer_bytes` (default `512 MiB`) or shrink low-volume CF `write_buffer_size` | `config.toml` `[database]` / `column_options()` |
| Write stalls (`Stopping writes because we have N immutable memtables`) under heavy ingest | Flush pool saturated while `ChunkMetaByOffset` fills active buffer | Raise `database.rocksdb_flush_threads` (default `2` → `4`) and/or `OFFSET_META_MAX_WRITE_BUFFERS` (`3` → `4`) | `config.toml` `[database]` / `rocks.rs` |
| Slow startup WAL replay or multi-GiB `*.log` files in `rocks/` | Unflushed low-volume CFs pinning old WAL segments (`max_total_wal_size = 0`, RocksDB automatic limit) | Set `RocksTuning::max_total_wal_size` (e.g. `64 MiB`–`256 MiB` in bytes) | `RocksTuning` in `crates/database/src/submodule/rocks.rs` |
| High L0 read amplification on random `get_offset_meta` / `has_offset_meta` | Overlapping L0 SSTs in `ChunkMetaByOffset` without bloom filters | Enable `RocksTuning::data_path_bloom = true` (baseline `partition_filters` is already enabled) | `RocksTuning` in `crates/database/src/submodule/rocks.rs` |
| Mining recall read latency spikes during compaction | RocksDB compaction saturating HDD IOPS | Cap `RocksTuning::background_jobs` (e.g. `1`) or set `database.rocksdb_rate_limit_bytes_per_sec` | `RocksTuning` / `database.rocksdb_compaction_threads` / `database.rocksdb_rate_limit_bytes_per_sec` |
