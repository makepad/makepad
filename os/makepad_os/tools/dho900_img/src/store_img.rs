//! A `makepad-store` image built in memory: the standard-library sources as one bundle extent
//! (`/std/<path>` to the JIT) and driver sources as keys `/drivers/<path>`. It rides as the
//! boot image's RAM disk; the kernel mounts it from the initrd range the loader reports.

use crate::Result;
use makepad_os_core::hal::HalError;
use makepad_os_core::store::{
    bundle_encode, bundle_len, workspace_len, BlockDevice, Bundle, GitPackExtentHeader, Store,
    EXTENT_KIND_GIT_PACK, EXTENT_KIND_STD_BUNDLE, STORE_BLOCK_SIZE, STORE_EXTENT_ID_GIT_PACK,
    STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, STORE_EXTENT_ID_STD_BUNDLE, STORE_MIN_BLOCKS,
};
use std::path::Path;

/// A block device in a `Vec`.
pub struct MemDisk(pub Vec<u8>);

impl MemDisk {
    pub fn new(blocks: u64) -> Self {
        Self(vec![0; blocks as usize * STORE_BLOCK_SIZE])
    }
    fn range(&self, start: u64, len: usize) -> core::result::Result<core::ops::Range<usize>, HalError> {
        let at = start as usize * STORE_BLOCK_SIZE;
        if len % STORE_BLOCK_SIZE != 0 || at + len > self.0.len() {
            return Err(HalError::InvalidArg);
        }
        Ok(at..at + len)
    }
}

impl BlockDevice for MemDisk {
    fn block_count(&self) -> u64 {
        (self.0.len() / STORE_BLOCK_SIZE) as u64
    }
    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> core::result::Result<(), HalError> {
        let r = self.range(start, buf.len())?;
        buf.copy_from_slice(&self.0[r]);
        Ok(())
    }
    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> core::result::Result<(), HalError> {
        let r = self.range(start, buf.len())?;
        self.0[r].copy_from_slice(buf);
        Ok(())
    }
    fn flush(&mut self) -> core::result::Result<(), HalError> {
        Ok(())
    }
}

/// Preserve pre-encoded images when the caller requests compression.
pub fn maybe_compress_jit(bytes: Vec<u8>, compress_jit: bool) -> Result<Vec<u8>> {
    if compress_jit && !makepad_os_core::lz4_boot::is_mkplz4(&bytes) {
        crate::lz4_pack::compress_mkplz4_verified(&bytes)
    } else {
        Ok(bytes)
    }
}

/// Read the same MKPBDL01 representation from a pre-built bundle or a source tree.
pub fn read_std_bundle(path: &Path) -> Result<Vec<u8>> {
    if path.is_dir() {
        encode_std_bundle(&collect_tree(path, &|_| true)?)
    } else {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Bundle::parse(&bytes).map_err(|e| format!("{}: invalid std.bundle: {e:?}", path.display()))?;
        Ok(bytes)
    }
}

pub fn encode_std_bundle(files: &[(String, Vec<u8>)]) -> Result<Vec<u8>> {
    let refs: Vec<_> = files.iter().map(|(p, d)| (p.as_bytes(), d.as_slice())).collect();
    let mut bytes = vec![0; bundle_len(refs.iter().map(|(p, d)| (p.len(), d.len())))];
    bundle_encode(&refs, &mut bytes).map_err(|e| format!("bundle encode: {e:?}"))?;
    Ok(bytes)
}

/// Every regular file under `dir`, as (path relative to it with `/` separators, bytes), sorted.
pub fn collect_tree(dir: &Path, keep: &dyn Fn(&str) -> bool) -> Result<Vec<(String, Vec<u8>)>> {
    fn walk(root: &Path, dir: &Path, keep: &dyn Fn(&str) -> bool, out: &mut Vec<(String, Vec<u8>)>) -> Result<()> {
        for entry in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
            let path = entry.path();
            let kind = entry.file_type().map_err(|e| format!("{}: {e}", path.display()))?;
            let rel = path.strip_prefix(root).ok().and_then(Path::to_str).ok_or_else(|| format!("{}: not a UTF-8 path", path.display()))?.replace('\\', "/");
            if kind.is_dir() {
                if rel != "target" && !rel.ends_with("/target") {
                    walk(root, &path, keep, out)?;
                }
            } else if kind.is_file() && keep(&rel) {
                out.push((rel, std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, dir, keep, &mut out)?;
    out.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    Ok(out)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoreSummary {
    pub blocks: u64,
    pub std_files: usize,
    pub std_bytes: usize,
    pub driver_keys: usize,
    pub kv_count: u32,
    pub free_bytes: u64,
}

/// Formats a store of `blocks` blocks and fills it. `std` is (path, bytes) of the bundle;
/// `drivers` is (path under `/drivers/`, bytes), each stored as one key.
pub fn build(blocks: u64, std: &[(String, Vec<u8>)], drivers: &[(String, Vec<u8>)]) -> Result<(Vec<u8>, StoreSummary)> {
    build_with_kv(blocks, std, drivers, &[])
}

/// Formats a store of `blocks` blocks and fills it with `/std` bundle, `/drivers/*`, and arbitrary
/// `(key, data)` KV entries (e.g. `/sys/makepad-jit.elf`, `/apps/dso/...`).
pub fn build_with_kv(
    blocks: u64,
    std: &[(String, Vec<u8>)],
    drivers: &[(String, Vec<u8>)],
    extra_kv: &[(String, Vec<u8>)],
) -> Result<(Vec<u8>, StoreSummary)> {
    build_with_git_packs(blocks, std, drivers, extra_kv, None, None)
}

/// Installs the raw source packs in the extent table. Only the base repository owns `/git/*`.
pub fn build_with_git_packs(
    blocks: u64,
    std: &[(String, Vec<u8>)],
    drivers: &[(String, Vec<u8>)],
    extra_kv: &[(String, Vec<u8>)],
    git_pack: Option<Vec<u8>>,
    commercial_git_pack: Option<Vec<u8>>,
) -> Result<(Vec<u8>, StoreSummary)> {
    if blocks < STORE_MIN_BLOCKS {
        return Err(format!("{blocks} blocks: a store takes at least {STORE_MIN_BLOCKS}"));
    }
    let bytes = blocks.checked_mul(STORE_BLOCK_SIZE as u64)
        .and_then(|n| usize::try_from(n).ok()).ok_or("store size overflows address space")?;
    if bytes > isize::MAX as usize { return Err("store size overflows address space".into()) }
    let image = vec![0; bytes];
    let bundle = (!std.is_empty()).then(|| encode_std_bundle(std)).transpose()?;
    let (disk, summary) = populate_store(MemDisk(image), bundle, drivers, extra_kv, git_pack, commercial_git_pack)?;
    Ok((disk.0, summary))
}

pub(crate) fn populate_store<D: BlockDevice>(
    device: D,
    std_bundle_raw: Option<Vec<u8>>,
    drivers: &[(String, Vec<u8>)],
    extra_kv: &[(String, Vec<u8>)],
    git_pack: Option<Vec<u8>>,
    commercial_git_pack: Option<Vec<u8>>,
) -> Result<(D, StoreSummary)> {
    let blocks = device.block_count();
    let mut ws = vec![0; workspace_len(blocks)];
    let mut store = Store::format(device, &mut ws).map_err(|e| format!("format: {e:?}"))?;
    let mut summary = StoreSummary { blocks, driver_keys: drivers.len() + extra_kv.len(), ..Default::default() };
    if let Some(mut bytes) = std_bundle_raw {
        let bundle = Bundle::parse(&bytes).map_err(|e| format!("invalid std.bundle: {e:?}"))?;
        let len = Bundle::total_len(&bytes).map_err(|e| format!("bundle length: {e:?}"))?;
        (summary.std_files, summary.std_bytes) = (bundle.len(), len);
        bytes.truncate(len);
        bytes.resize(len.next_multiple_of(STORE_BLOCK_SIZE), 0);
        let ext = store.alloc_extent(STORE_EXTENT_ID_STD_BUNDLE, len as u64, false, EXTENT_KIND_STD_BUNDLE).map_err(|e| format!("no extent of {len} bytes: {e:?}"))?;
        store.write_extent(&ext, 0, &bytes).map_err(|e| format!("the bundle was not written: {e:?}"))?;
    }
    for (path, data) in drivers {
        let key = format!("/drivers/{path}");
        store.put_kv(key.as_bytes(), data).map_err(|e| format!("{key}: {e:?}"))?;
    }
    for (key, data) in extra_kv {
        store.put_kv(key.as_bytes(), data).map_err(|e| format!("{key}: {e:?}"))?;
    }
    for (id, pack) in [(STORE_EXTENT_ID_GIT_PACK, git_pack), (STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, commercial_git_pack)] {
        let Some(mut bytes) = pack else { continue };
        let header = GitPackExtentHeader::decode(&bytes, bytes.len() as u64)
            .map_err(|e| format!("git pack {id:#x} header: {e:?}"))?;
        let len = header.total_len().map_err(|e| format!("git pack length: {e:?}"))?;
        let ext = store.stage_alloc_extent(id, len, false, EXTENT_KIND_GIT_PACK)
            .map_err(|e| format!("alloc git pack {id:#x} ({len} bytes): {e:?}"))?;
        bytes.resize(ext.block_count as usize * STORE_BLOCK_SIZE, 0);
        store.write_extent(&ext, 0, &bytes).map_err(|e| format!("write git pack {id:#x}: {e:?}"))?;

        if id == STORE_EXTENT_ID_GIT_PACK {
            let branch = header.branch_str().ok_or("invalid git pack branch")?;
            let sym = format!("ref: {branch}\n");
            let oid = format!("{}\n", crate::sha1::hex(&header.head_commit_oid));
            let branch_key = format!("/git/{branch}");
            for (key, value) in [("/git/HEAD", &sym), (&branch_key, &oid), ("/git/shallow", &oid)] {
                store.stage_put_kv(key.as_bytes(), value.as_bytes()).map_err(|e| format!("put {key}: {e:?}"))?;
            }
        }
        store.commit().map_err(|e| format!("commit git pack {id:#x}: {e:?}"))?;
    }
    store.flush().map_err(|e| format!("flush: {e:?}"))?;
    summary.kv_count = store.kv_count();
    summary.free_bytes = store.free_blocks() * STORE_BLOCK_SIZE as u64;
    let store = Store::mount(store.into_device(), &mut ws).map_err(|e| format!("remount store: {e:?}"))?;
    Ok((store.into_device(), summary))
}

/// The driver sources of a `drivers` folder: `.rs` files and each driver's `driver.toml`.
pub fn is_driver_source(rel: &str) -> bool {
    rel.ends_with(".rs") || rel.ends_with("/driver.toml") || rel.ends_with("/Cargo.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_git_extents_mount_with_only_base_refs() {
        fn pack(branch: &str, marker: u8) -> Vec<u8> {
            let header = GitPackExtentHeader::new([marker; 20], [marker + 1; 20], 0, 3601, 1100, branch).unwrap();
            let mut raw = vec![marker; header.total_len().unwrap() as usize];
            header.encode(&mut raw).unwrap();
            raw
        }
        let base = pack("refs/heads/work", 0x19);
        let commercial = pack("refs/heads/product", 0xa2);
        let build = |base, commercial| build_with_git_packs(64, &[], &[], &[], base, commercial);
        let (bytes, summary) = build(Some(base.clone()), Some(commercial.clone())).unwrap();
        let mut ws = vec![0; workspace_len(64)];
        let mut store = Store::mount(MemDisk(bytes), &mut ws).unwrap();
        assert_eq!(store.extent_count(), 2);
        for (id, expected) in [(STORE_EXTENT_ID_GIT_PACK, &base), (STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, &commercial)] {
            let extent = store.find_extent(id).unwrap().expect("installed source extent");
            assert_eq!(extent.kind, EXTENT_KIND_GIT_PACK);
            assert_eq!(extent.byte_len, expected.len() as u64);
            let mut raw = vec![0; extent.block_count as usize * STORE_BLOCK_SIZE];
            store.read_extent(&extent, 0, &mut raw).unwrap();
            GitPackExtentHeader::decode(&raw, extent.byte_len).unwrap();
            assert_eq!(&raw[..expected.len()], expected, "source extent {id:#x}");
        }
        assert_eq!(store.kv_count(), 3, "only the base pack seeds refs");
        let oid = format!("{}\n", "19".repeat(20));
        for (key, value) in [("/git/HEAD", "ref: refs/heads/work\n"), ("/git/refs/heads/work", &oid), ("/git/shallow", &oid)] {
            let mut buf = [0; 64];
            let n = store.get_kv(key.as_bytes(), &mut buf).unwrap();
            assert_eq!(&buf[..n], value.as_bytes(), "{key}");
        }
        assert_eq!(summary.free_bytes, store.free_blocks() * STORE_BLOCK_SIZE as u64);
        assert!(summary.free_bytes > 0 && summary.free_bytes < 64 * STORE_BLOCK_SIZE as u64);
        let mut corrupt = commercial;
        corrupt[0] ^= 1;
        assert!(build(Some(corrupt.clone()), None).is_err(), "invalid base header");
        assert!(build(Some(base), Some(corrupt)).is_err(), "invalid commercial header");
    }

    #[test]
    fn store_image_mounts_with_bundle_and_driver_keys() {
        let std = vec![("alloc/src/lib.rs".to_string(), b"// alloc".to_vec()), ("core/src/lib.rs".to_string(), vec![b'c'; 5000])];
        let drivers = vec![("rk3399_soc/src/lib.rs".to_string(), b"// soc".to_vec())];
        let (bytes, summary) = build(64, &std, &drivers).unwrap();
        assert_eq!((bytes.len(), summary.std_files, summary.driver_keys), (64 * STORE_BLOCK_SIZE, 2, 1), "size and counts");

        let mut ws = vec![0u8; workspace_len(64)];
        let mut store = Store::mount(MemDisk(bytes), &mut ws).expect("the image mounts");
        let mut out = [0u8; 16];
        let n = store.get_kv(b"/drivers/rk3399_soc/src/lib.rs", &mut out).unwrap();
        assert_eq!(&out[..n], b"// soc", "driver key");
        let ext = store.find_extent(STORE_EXTENT_ID_STD_BUNDLE).unwrap().expect("bundle extent");
        let mut raw = vec![0u8; ext.block_count as usize * STORE_BLOCK_SIZE];
        store.read_extent(&ext, 0, &mut raw).unwrap();
        let bundle = Bundle::parse(&raw).unwrap();
        let i = bundle.find(b"core/src/lib.rs").expect("bundle path");
        assert_eq!(bundle.data(i).len(), 5000, "bundle data");

        assert!(build(8, &[], &[]).is_err(), "too small");
        assert!(is_driver_source("x/src/a.rs") && is_driver_source("x/driver.toml") && !is_driver_source("x/notes.md"), "driver filter");
    }
}
