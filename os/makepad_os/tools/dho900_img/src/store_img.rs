//! A `makepad-store` image built in memory: the standard-library sources as one bundle extent
//! (`/std/<path>` to the JIT) and driver sources as keys `/drivers/<path>`. It rides as the
//! boot image's RAM disk; the kernel mounts it from the initrd range the loader reports.

use crate::Result;
use makepad_os_core::hal::HalError;
use makepad_os_core::store::{bundle_encode, bundle_len, workspace_len, BlockDevice, Bundle, Store, EXTENT_KIND_STD_BUNDLE, STORE_BLOCK_SIZE, STORE_EXTENT_ID_STD_BUNDLE, STORE_MIN_BLOCKS};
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
}

/// Formats a store of `blocks` blocks and fills it. `std` is (path, bytes) of the bundle;
/// `drivers` is (path under `/drivers/`, bytes), each stored as one key.
pub fn build(blocks: u64, std: &[(String, Vec<u8>)], drivers: &[(String, Vec<u8>)]) -> Result<(Vec<u8>, StoreSummary)> {
    if blocks < STORE_MIN_BLOCKS {
        return Err(format!("{blocks} blocks: a store takes at least {STORE_MIN_BLOCKS}"));
    }
    let mut ws = vec![0u8; workspace_len(blocks)];
    let mut store = Store::format(MemDisk::new(blocks), &mut ws).map_err(|e| format!("format: {e:?}"))?;
    let mut summary = StoreSummary { blocks, ..Default::default() };
    if !std.is_empty() {
        let refs: Vec<(&[u8], &[u8])> = std.iter().map(|(p, d)| (p.as_bytes(), d.as_slice())).collect();
        let len = bundle_len(refs.iter().map(|(p, d)| (p.len(), d.len())));
        let mut bytes = vec![0u8; len.next_multiple_of(STORE_BLOCK_SIZE)];
        bundle_encode(&refs, &mut bytes).map_err(|e| format!("the bundle was not encoded: {e:?}"))?;
        Bundle::parse(&bytes).map_err(|e| format!("the bundle does not read back: {e:?}"))?;
        let ext = store.alloc_extent(STORE_EXTENT_ID_STD_BUNDLE, len as u64, false, EXTENT_KIND_STD_BUNDLE).map_err(|e| format!("no extent of {len} bytes: {e:?}"))?;
        store.write_extent(&ext, 0, &bytes).map_err(|e| format!("the bundle was not written: {e:?}"))?;
        (summary.std_files, summary.std_bytes) = (std.len(), len);
    }
    for (path, data) in drivers {
        let key = format!("/drivers/{path}");
        store.put_kv(key.as_bytes(), data).map_err(|e| format!("{key}: {e:?}"))?;
        summary.driver_keys += 1;
    }
    store.flush().map_err(|e| format!("flush: {e:?}"))?;
    Ok((store.into_device().0, summary))
}

/// The driver sources of a `drivers` folder: `.rs` files and each driver's `driver.toml`.
pub fn is_driver_source(rel: &str) -> bool {
    rel.ends_with(".rs") || rel.ends_with("/driver.toml") || rel.ends_with("/Cargo.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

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
