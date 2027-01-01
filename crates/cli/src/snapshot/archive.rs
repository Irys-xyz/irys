use eyre::Context as _;
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{BufReader, BufWriter, Read as _, Write as _},
    path::{Component, Path},
};

use super::manifest::{MANIFEST_FILENAME, ManifestFile, SnapshotManifest};

const ZSTD_COMPRESSION_LEVEL: i32 = 3;
const HASH_BUFFER_BYTES: usize = 64 * 1024;
/// Upper bound on manifest size in bytes. A real manifest is well under 1 MiB
/// even for archives with thousands of files; 16 MiB is a comfortable cap that
/// prevents a crafted archive from forcing an unbounded allocation before any
/// checksum or compatibility guard runs.
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

/// Walk `staging_dir`, hashing every regular file (excluding `manifest.json`)
/// and producing a sorted file list suitable for embedding in a `SnapshotManifest`.
pub(crate) fn build_file_list(staging_dir: &Path) -> eyre::Result<Vec<ManifestFile>> {
    let mut entries: Vec<ManifestFile> = Vec::new();
    walk(staging_dir, staging_dir, &mut entries)?;
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<ManifestFile>) -> eyre::Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            walk(root, &path, out)?;
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(root)
                .expect("path is under root")
                .to_string_lossy()
                .replace('\\', "/");
            if rel == MANIFEST_FILENAME {
                continue;
            }
            let (size_bytes, sha256_hex) = hash_file(&path)?;
            out.push(ManifestFile {
                path: rel,
                size_bytes,
                sha256_hex,
            });
        }
    }
    Ok(())
}

/// Stream `reader` through SHA-256, returning `(byte_count, lowercase_hex_digest)`.
/// Shared by export-side manifest building and import-side checksum verification
/// so both sides hash bytes identically.
pub(crate) fn hash_reader<R: std::io::Read>(mut reader: R) -> eyre::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; HASH_BUFFER_BYTES];
    let mut total: u64 = 0;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total
            .checked_add(u64::try_from(n).expect("read len fits in u64"))
            .ok_or_else(|| eyre::eyre!("file size overflow while hashing"))?;
    }
    Ok((total, hex::encode(hasher.finalize())))
}

fn hash_file(path: &Path) -> eyre::Result<(u64, String)> {
    let reader = BufReader::new(
        File::open(path).with_context(|| format!("opening {} for hashing", path.display()))?,
    );
    hash_reader(reader).with_context(|| format!("hashing {}", path.display()))
}

/// Pack `staging_dir` (which must already contain `manifest.json`) into a
/// zstd-compressed tarball at `output` atomically via a sibling temp file,
/// `sync_all`, and rename so a failed pack never truncates a prior file.
pub(crate) fn pack(staging_dir: &Path, output: &Path) -> eyre::Result<()> {
    if !staging_dir.join(MANIFEST_FILENAME).is_file() {
        eyre::bail!(
            "staging dir {} is missing {}",
            staging_dir.display(),
            MANIFEST_FILENAME
        );
    }
    let parent = match output.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let mut tmp = tempfile::NamedTempFile::new_in(parent).with_context(|| {
        format!(
            "creating temporary snapshot file in {} for {}",
            parent.display(),
            output.display()
        )
    })?;
    {
        let encoder = zstd::Encoder::new(BufWriter::new(tmp.as_file_mut()), ZSTD_COMPRESSION_LEVEL)
            .context("initializing zstd encoder")?;
        let mut tar_builder = tar::Builder::new(encoder);
        tar_builder.follow_symlinks(false);
        tar_builder
            .append_dir_all(".", staging_dir)
            .with_context(|| format!("packing {} into tar", staging_dir.display()))?;
        let encoder = tar_builder.into_inner().context("finalizing tar")?;
        let mut writer = encoder.finish().context("finalizing zstd")?;
        writer.flush().context("flushing snapshot output")?;
    }
    tmp.as_file()
        .sync_all()
        .with_context(|| format!("syncing temporary snapshot for {}", output.display()))?;
    tmp.persist(output)
        .map_err(|e| eyre::Report::new(e.error))
        .with_context(|| format!("persisting snapshot output to {}", output.display()))?;
    Ok(())
}

/// Decompress and untar `archive` into `target_dir`, rejecting unsafe entry
/// paths (`RootDir`, `Prefix`, `ParentDir`), non-regular/non-directory entries
/// (symlinks, hardlinks, special files), and duplicate regular-file paths
/// before unpacking each entry. Then read and return the manifest.
pub(crate) fn unpack(archive: &Path, target_dir: &Path) -> eyre::Result<SnapshotManifest> {
    std::fs::create_dir_all(target_dir)
        .with_context(|| format!("creating target dir {}", target_dir.display()))?;
    let f =
        File::open(archive).with_context(|| format!("opening snapshot {}", archive.display()))?;
    let decoder = zstd::Decoder::new(BufReader::new(f)).context("initializing zstd decoder")?;
    let mut tar = tar::Archive::new(decoder);
    let mut seen_files: BTreeSet<String> = BTreeSet::new();
    for entry in tar
        .entries()
        .with_context(|| format!("reading entries from {}", archive.display()))?
    {
        let mut entry = entry?;
        let entry_path = entry.path()?.into_owned();
        let entry_type = entry.header().entry_type();
        let is_file = entry_type.is_file() || entry_type.is_gnu_sparse();
        if !(is_file || entry_type.is_dir()) {
            eyre::bail!(
                "archive {} contains unsupported entry type {:?} at {}",
                archive.display(),
                entry_type,
                entry_path.display()
            );
        }
        let normalized = validate_archive_entry_path(&entry_path, archive)?;
        if is_file {
            if normalized.is_empty() {
                eyre::bail!(
                    "archive {} contains file entry with empty normalized path {}",
                    archive.display(),
                    entry_path.display()
                );
            }
            if !seen_files.insert(normalized.clone()) {
                eyre::bail!(
                    "archive {} contains duplicate file entry {normalized:?}",
                    archive.display()
                );
            }
        }
        entry.unpack_in(target_dir).with_context(|| {
            format!(
                "extracting {} to {}",
                entry_path.display(),
                target_dir.display()
            )
        })?;
    }
    read_manifest_from_dir(target_dir)
}

/// Read the manifest from an already-extracted snapshot directory.
pub(crate) fn read_manifest_from_dir(dir: &Path) -> eyre::Result<SnapshotManifest> {
    let path = dir.join(MANIFEST_FILENAME);
    let metadata =
        std::fs::metadata(&path).with_context(|| format!("stat manifest {}", path.display()))?;
    if metadata.len() > MAX_MANIFEST_BYTES {
        eyre::bail!(
            "manifest {} is {} bytes, exceeds {MAX_MANIFEST_BYTES}-byte cap",
            path.display(),
            metadata.len()
        );
    }
    let contents = std::fs::read_to_string(&path)
        .with_context(|| format!("reading manifest {}", path.display()))?;
    serde_json::from_str(&contents).with_context(|| format!("parsing manifest {}", path.display()))
}

/// Stream just the manifest entry out of an archive without extracting other files.
/// Useful for verifying compatibility before committing to a full extraction.
///
/// Walks every entry and accepts exactly one root-level manifest
/// (`./manifest.json` or `manifest.json`):
/// * Nested manifests (`foo/manifest.json`) are ignored — a crafted archive
///   cannot smuggle a decoy under a nested path.
/// * Two or more root manifests are rejected outright. `tar::Archive::unpack`
///   overwrites by default (last entry wins on disk) while a first-match read
///   would see the first entry, so a duplicate could present one manifest for
///   the preflight compatibility gate and a different one for placement. The
///   only way preflight and `unpack()` provably agree is to refuse archives
///   that contain more than one root manifest.
pub(crate) fn read_manifest_from_archive(archive: &Path) -> eyre::Result<SnapshotManifest> {
    let f =
        File::open(archive).with_context(|| format!("opening snapshot {}", archive.display()))?;
    let decoder = zstd::Decoder::new(BufReader::new(f)).context("initializing zstd decoder")?;
    let mut tar = tar::Archive::new(decoder);
    let mut manifest_json: Option<String> = None;
    for entry in tar.entries()? {
        let mut entry = entry?;
        let entry_path = entry.path()?.into_owned();
        let is_root_manifest = is_root_manifest_path(&entry_path);
        if is_root_manifest && manifest_json.is_some() {
            eyre::bail!(
                "archive {} contains more than one root {MANIFEST_FILENAME}; refusing to \
                 import (a duplicate manifest can present one manifest for the preflight \
                 compatibility check and another for file placement)",
                archive.display()
            );
        }
        validate_archive_entry_path(&entry_path, archive)?;
        if !is_root_manifest {
            continue;
        }
        let mut buf = String::new();
        // Read at most MAX_MANIFEST_BYTES + 1 — if the read returns more than
        // the cap, the entry is oversized. Bounding here protects against a
        // crafted archive whose manifest entry advertises (or actually emits)
        // gigabytes of bytes.
        let read = (&mut entry)
            .take(MAX_MANIFEST_BYTES + 1)
            .read_to_string(&mut buf)?;
        if u64::try_from(read).expect("read len fits in u64") > MAX_MANIFEST_BYTES {
            eyre::bail!(
                "archive {} root {MANIFEST_FILENAME} exceeds {MAX_MANIFEST_BYTES}-byte cap",
                archive.display()
            );
        }
        manifest_json = Some(buf);
    }
    let buf = manifest_json.ok_or_else(|| {
        eyre::eyre!(
            "{MANIFEST_FILENAME} not found at archive root in {}",
            archive.display()
        )
    })?;
    serde_json::from_str(&buf).context("parsing manifest from archive")
}

/// Reject any tar entry path that contains `RootDir`, `Prefix`, or `ParentDir`,
/// returning the normalized relative path built from `Normal` components.
fn validate_archive_entry_path(path: &Path, archive: &Path) -> eyre::Result<String> {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::RootDir | Component::Prefix(_) | Component::ParentDir => {
                eyre::bail!(
                    "archive {} contains unsafe entry path {} (root, prefix, and `..` \
                     components are rejected)",
                    archive.display(),
                    path.display()
                );
            }
        }
    }
    Ok(parts.join("/"))
}

/// Match any tar entry path that `tar::Entry::unpack_in` would resolve to the
/// root `manifest.json` file.
///
/// `tar::Entry::unpack_in` strips `Prefix`, `RootDir`, and `CurDir` components
/// and skips any path containing `ParentDir`. Mirroring those exact rules here
/// guarantees that entries such as `/manifest.json`, `///manifest.json`, or
/// `/./manifest.json` cannot bypass the duplicate-manifest guard.
fn is_root_manifest_path(path: &Path) -> bool {
    let mut single_normal: Option<&std::ffi::OsStr> = None;
    for comp in path.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => continue,
            Component::ParentDir => return false,
            Component::Normal(name) => {
                if single_normal.is_some() {
                    return false;
                }
                single_normal = Some(name);
            }
        }
    }
    matches!(single_normal, Some(name) if name == MANIFEST_FILENAME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::manifest::SNAPSHOT_FORMAT_VERSION;
    use irys_testing_utils::utils::TempDirBuilder;
    use proptest::prelude::*;
    use std::collections::HashSet;

    fn write_manifest(staging: &Path, manifest: &SnapshotManifest) -> eyre::Result<()> {
        std::fs::write(
            staging.join(MANIFEST_FILENAME),
            serde_json::to_string_pretty(manifest)?,
        )?;
        Ok(())
    }

    fn write_tree(root: &Path, files: &[(String, Vec<u8>)]) {
        for (rel, content) in files {
            let full = root.join(rel);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).expect("create parent dir");
            }
            std::fs::write(&full, content).expect("write file");
        }
    }

    proptest! {
        #[test]
        fn pack_unpack_roundtrip_preserves_content(
            files in proptest::collection::vec(
                (
                    "[a-z]{1,8}(/[a-z]{1,8}){0,3}",
                    proptest::collection::vec(any::<u8>(), 0..2048),
                ),
                1..6,
            )
        ) {
            // Dedupe paths, drop any that would collide with the manifest filename,
            // and drop any pair where one path is an ancestor of another (would create
            // a file/directory conflict on the filesystem).
            let mut seen = HashSet::new();
            let deduped: Vec<(String, Vec<u8>)> = files
                .into_iter()
                .filter(|(p, _)| p != MANIFEST_FILENAME && seen.insert(p.clone()))
                .collect();
            let paths: Vec<String> = deduped.iter().map(|(p, _)| p.clone()).collect();
            let unique: Vec<(String, Vec<u8>)> = deduped
                .into_iter()
                .filter(|(p, _)| {
                    !paths.iter().any(|other| {
                        other != p
                            && (other.starts_with(&format!("{p}/"))
                                || p.starts_with(&format!("{other}/")))
                    })
                })
                .collect();
            prop_assume!(!unique.is_empty());

            let src = TempDirBuilder::new().build();
            let dst = TempDirBuilder::new().build();
            let archive_dir = TempDirBuilder::new().build();
            let archive_path = archive_dir.path().join("snap.tar.zst");

            write_tree(src.path(), &unique);

            let file_list = build_file_list(src.path()).unwrap();
            let manifest = SnapshotManifest {
                format_version: SNAPSHOT_FORMAT_VERSION,
                chain_id: 42,
                genesis_block_hash: irys_types::H256::repeat_byte(0xAA),
                irys_schema_version: 3,
                irys_tip_height: None,
                reth_tip_height: None,
                includes_caches: false,
                created_at_unix_secs: 0,
                created_by: "proptest".to_owned(),
                files: file_list,
            };
            write_manifest(src.path(), &manifest).unwrap();

            pack(src.path(), &archive_path).unwrap();
            let read_back = unpack(&archive_path, dst.path()).unwrap();
            prop_assert_eq!(&read_back, &manifest);

            for (rel, content) in &unique {
                let got = std::fs::read(dst.path().join(rel)).unwrap();
                prop_assert_eq!(&got, content);
            }
        }
    }

    #[test]
    fn read_manifest_from_archive_returns_same_manifest() {
        let src = TempDirBuilder::new().build();
        let archive_dir = TempDirBuilder::new().build();
        let archive_path = archive_dir.path().join("snap.tar.zst");

        let tree = vec![
            ("irys/.irys_genesis.json".to_owned(), b"{}".to_vec()),
            ("reth/db/mdbx.dat".to_owned(), vec![1_u8; 100]),
        ];
        write_tree(src.path(), &tree);

        let manifest = SnapshotManifest {
            format_version: SNAPSHOT_FORMAT_VERSION,
            chain_id: 1024,
            genesis_block_hash: irys_types::H256::repeat_byte(0xBB),
            irys_schema_version: 3,
            irys_tip_height: Some(7),
            reth_tip_height: Some(7),
            includes_caches: false,
            created_at_unix_secs: 1_000,
            created_by: "test".to_owned(),
            files: build_file_list(src.path()).unwrap(),
        };
        write_manifest(src.path(), &manifest).unwrap();
        pack(src.path(), &archive_path).unwrap();

        let streamed = read_manifest_from_archive(&archive_path).unwrap();
        assert_eq!(streamed, manifest);
    }

    /// CONS-1: a manifest nested under a subdirectory must NOT be accepted as
    /// the archive's root manifest. Without this guard, a crafted archive
    /// with `foo/manifest.json` could lie about chain_id/schema_version and
    /// bypass `verify_compatibility`.
    #[test]
    fn read_manifest_archive_rejects_nested_manifest() {
        let src = TempDirBuilder::new().build();
        let nested = src.path().join("foo");
        std::fs::create_dir(&nested).expect("mkdir");
        let bogus = SnapshotManifest {
            format_version: SNAPSHOT_FORMAT_VERSION,
            chain_id: 9999,
            genesis_block_hash: irys_types::H256::repeat_byte(0xCC),
            irys_schema_version: 99,
            irys_tip_height: None,
            reth_tip_height: None,
            includes_caches: false,
            created_at_unix_secs: 0,
            created_by: "decoy".to_owned(),
            files: vec![],
        };
        std::fs::write(
            nested.join(MANIFEST_FILENAME),
            serde_json::to_string_pretty(&bogus).unwrap(),
        )
        .unwrap();
        // No root manifest — only the decoy at foo/manifest.json.
        // We can't use pack() (it asserts a root manifest), so build the tar manually.
        let archive_dir = TempDirBuilder::new().build();
        let archive_path = archive_dir.path().join("snap.tar.zst");
        let f = File::create(&archive_path).unwrap();
        let encoder = zstd::Encoder::new(BufWriter::new(f), ZSTD_COMPRESSION_LEVEL).unwrap();
        let mut tar_builder = tar::Builder::new(encoder);
        tar_builder.follow_symlinks(false);
        tar_builder.append_dir_all(".", src.path()).unwrap();
        tar_builder.into_inner().unwrap().finish().unwrap();

        let err = read_manifest_from_archive(&archive_path).unwrap_err();
        assert!(
            err.to_string().contains("manifest.json"),
            "expected manifest-not-found error, got: {err}"
        );
    }

    #[test]
    fn read_manifest_archive_accepts_root_dot_prefix() {
        // `tar::Builder::append_dir_all(".", staging)` emits entries with
        // `./manifest.json` paths. Confirm root forms (including leading `/`,
        // which `tar::Entry::unpack_in` strips) match so duplicate detection
        // catches `/manifest.json` smuggling.
        for prefix in ["", "./", "/", "///", "/./"] {
            assert!(is_root_manifest_path(Path::new(&format!(
                "{prefix}{MANIFEST_FILENAME}"
            ))));
        }
    }

    #[test]
    fn read_manifest_archive_rejects_nested_paths() {
        for nested in [
            "foo/manifest.json",
            "a/b/manifest.json",
            "./foo/manifest.json",
            "../manifest.json",
        ] {
            assert!(
                !is_root_manifest_path(Path::new(nested)),
                "nested path {nested:?} must not be accepted as root manifest"
            );
        }
    }

    /// A crafted archive with two root `manifest.json` entries lets the first
    /// (read by the preflight compatibility gate) and the last (the one
    /// `tar::unpack` leaves on disk) disagree. `read_manifest_from_archive`
    /// must reject it outright rather than return either.
    #[test]
    fn read_manifest_archive_rejects_duplicate_root_manifests() {
        fn manifest(chain_id: u64) -> SnapshotManifest {
            SnapshotManifest {
                format_version: SNAPSHOT_FORMAT_VERSION,
                chain_id,
                genesis_block_hash: irys_types::H256::repeat_byte(0xDD),
                irys_schema_version: 3,
                irys_tip_height: None,
                reth_tip_height: None,
                includes_caches: false,
                created_at_unix_secs: 0,
                created_by: "test".to_owned(),
                files: vec![],
            }
        }

        let archive_dir = TempDirBuilder::new().build();
        let archive_path = archive_dir.path().join("snap.tar.zst");
        let f = File::create(&archive_path).unwrap();
        let encoder = zstd::Encoder::new(BufWriter::new(f), ZSTD_COMPRESSION_LEVEL).unwrap();
        let mut builder = tar::Builder::new(encoder);
        for chain_id in [1_u64, 9999_u64] {
            let bytes = serde_json::to_vec(&manifest(chain_id)).unwrap();
            let mut header = tar::Header::new_gnu();
            header.set_size(u64::try_from(bytes.len()).expect("len fits in u64"));
            header.set_mode(0o644);
            builder
                .append_data(&mut header, MANIFEST_FILENAME, &bytes[..])
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap();

        let err = read_manifest_from_archive(&archive_path).unwrap_err();
        assert!(
            err.to_string().contains("more than one root"),
            "expected duplicate-manifest rejection, got: {err}"
        );
    }

    /// Write a raw tar entry whose header name may start with `/` (bypassing
    /// `tar::Header::set_path`, which refuses leading slashes).
    fn append_raw_path_entry<W: std::io::Write>(
        builder: &mut tar::Builder<W>,
        raw_name: &[u8],
        payload: &[u8],
    ) {
        let mut header = tar::Header::new_gnu();
        let name_slot = &mut header.as_gnu_mut().expect("gnu header").name;
        name_slot[..raw_name.len()].copy_from_slice(raw_name);
        header.set_size(u64::try_from(payload.len()).expect("len fits in u64"));
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        builder.append(&header, payload).expect("append raw entry");
    }

    #[test]
    fn leading_slash_manifest_is_rejected_as_duplicate_and_unsafe_path() {
        let valid = SnapshotManifest {
            format_version: SNAPSHOT_FORMAT_VERSION,
            chain_id: 1,
            genesis_block_hash: irys_types::H256::repeat_byte(0x11),
            irys_schema_version: 8,
            irys_tip_height: None,
            reth_tip_height: None,
            includes_caches: false,
            created_at_unix_secs: 0,
            created_by: "decoy".to_owned(),
            files: vec![],
        };
        let evil = SnapshotManifest {
            chain_id: 9999,
            created_by: "evil".to_owned(),
            ..valid.clone()
        };

        // 1. Decoy `manifest.json` followed by `/manifest.json` must trigger duplicate guard.
        let dir = TempDirBuilder::new().build();
        let dup_archive = dir.path().join("dup-slash.tar.zst");
        {
            let f = File::create(&dup_archive).unwrap();
            let enc = zstd::Encoder::new(BufWriter::new(f), ZSTD_COMPRESSION_LEVEL).unwrap();
            let mut builder = tar::Builder::new(enc);
            append_raw_path_entry(
                &mut builder,
                b"manifest.json",
                &serde_json::to_vec(&valid).unwrap(),
            );
            append_raw_path_entry(
                &mut builder,
                b"/manifest.json",
                &serde_json::to_vec(&evil).unwrap(),
            );
            builder.into_inner().unwrap().finish().unwrap();
        }
        let err = read_manifest_from_archive(&dup_archive).unwrap_err();
        assert!(
            err.to_string().contains("more than one root"),
            "expected duplicate root manifest rejection, got: {err}"
        );
        let dst = TempDirBuilder::new().build();
        let unpack_err = unpack(&dup_archive, dst.path()).unwrap_err();
        assert!(
            unpack_err.to_string().contains("unsafe entry path"),
            "unpack must also reject /manifest.json, got: {unpack_err}"
        );

        // 2. Standalone `/manifest.json` must also be rejected in preflight and unpack.
        let solo_archive = dir.path().join("solo-slash.tar.zst");
        {
            let f = File::create(&solo_archive).unwrap();
            let enc = zstd::Encoder::new(BufWriter::new(f), ZSTD_COMPRESSION_LEVEL).unwrap();
            let mut builder = tar::Builder::new(enc);
            append_raw_path_entry(
                &mut builder,
                b"/manifest.json",
                &serde_json::to_vec(&evil).unwrap(),
            );
            builder.into_inner().unwrap().finish().unwrap();
        }
        let err = read_manifest_from_archive(&solo_archive).unwrap_err();
        assert!(
            err.to_string().contains("unsafe entry path"),
            "expected unsafe path rejection, got: {err}"
        );
        let unpack_err = unpack(&solo_archive, dst.path()).unwrap_err();
        assert!(
            unpack_err.to_string().contains("unsafe entry path"),
            "expected unsafe path rejection in unpack, got: {unpack_err}"
        );
    }

    #[test]
    fn failed_pack_does_not_truncate_existing_output_file() {
        let dir = TempDirBuilder::new().build();
        let existing_output = dir.path().join("existing.tar.zst");
        std::fs::write(&existing_output, b"previous-good-snapshot").unwrap();

        // Staging dir missing manifest.json causes pack() to fail.
        let empty_staging = TempDirBuilder::new().build();
        assert!(pack(empty_staging.path(), &existing_output).is_err());
        assert_eq!(
            std::fs::read(&existing_output).unwrap(),
            b"previous-good-snapshot"
        );
    }
}
