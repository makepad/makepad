//! Validate the installer cache before formatting a disk or replacing any keys.
#![forbid(unsafe_code)]

use crate::vm_runner::VmArch;
use makepad_os_core::jit_cache_pack::{import_v2, ArchiveError, ImportMode, ImportOutcome, JitCache, V2_MAGIC};
use makepad_os_core::jit_manifest::{PoolApp, PoolTarget, ReleaseQualification};
use makepad_os_core::mkpos_img::{inspect_pool_store, PoolState};
use makepad_os_core::pool_wire::{NeverCancel, SelectorV2};
use makepad_os_core::store::{BlockDevice, Store, STORE_BLOCK_SIZE};
use makepad_shared_bytes::HostBuf;
use std::path::Path;

pub fn vm_target(arch: VmArch) -> PoolTarget {
    match arch {
        VmArch::X86_64 => PoolTarget::X86_64Linux,
        VmArch::Aarch64 => PoolTarget::Aarch64LinuxLse,
    }
}

pub enum VmCache {
    CodeDb(JitCache),
    Pool(HostBuf),
}

impl VmCache {
    /// Keep a v2 stream mapped until import. Never retry a damaged pool as a CodeDB table.
    pub fn read(path: &Path, _arch: VmArch) -> Result<Self, String> {
        let error = |e| format!("--jit-cache {}: {e}", path.display());
        let packed = HostBuf::from_file_mmap_or_read(path).map_err(|e| error(e.to_string()))?;
        if packed.starts_with(&V2_MAGIC) { return Ok(Self::Pool(packed)); }
        JitCache::unpack_codedb(&packed).map(Self::CodeDb).map_err(error)
    }
}

pub fn read_cache(path: &Path, arch: VmArch) -> Result<JitCache, String> {
    match VmCache::read(path, arch)? {
        VmCache::CodeDb(cache) => Ok(cache),
        VmCache::Pool(_) => Err("expected an MKPJCP01 CodeDB table".into()),
    }
}

/// Import into a private image or staged device. Publish only after inspection,
/// including the CPU partition and (for strict prewarm) the observed O3 closure.
pub fn stage_vm_pool<D: BlockDevice>(
    store: &mut Store<'_, D>, archive: &[u8], arch: VmArch, strict: Option<&ReleaseQualification>,
) -> Result<SelectorV2, ArchiveError> {
    let target = vm_target(arch);
    let result = import_v2(store, archive, target, ImportMode::Merge, &mut vec![0; 16 * STORE_BLOCK_SIZE], &NeverCancel)?;
    let selector = match result {
        ImportOutcome::Committed { selector, qualifications } => {
            if strict.is_some_and(|q| qualifications.as_slice() != [*q]) {
                return Err(ArchiveError::Conflict("expected matching MKPREL02 qualification"));
            }
            selector
        }
        ImportOutcome::AlreadySelected { selector } if strict.is_none() => selector,
        ImportOutcome::AlreadySelected { .. } | ImportOutcome::Unchanged { .. } => return Err(ArchiveError::Stale),
        ImportOutcome::Unknown => return Err(ArchiveError::Io),
    };
    let PoolState::Warm { current, .. } = inspect_pool_store(store, target.tag(), PoolApp::Wm.id())? else {
        return Err(ArchiveError::Conflict("missing VM selector"));
    };
    if current.tuple != selector.current { return Err(ArchiveError::Stale); }
    let app = current.app.ok_or(ArchiveError::Conflict("missing VM startup app"))?;
    if let Some(q) = strict {
        if app.seal != q.seal || !app.o3.complete() {
            return Err(ArchiveError::Conflict("unqualified VM startup"));
        }
    }
    Ok(selector)
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::jit_cache_pack::{TableWriter, CODEDB_DIR};

    fn pack(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut table = TableWriter::default();
        for (key, value) in entries { table.push(key, value).unwrap(); }
        crate::esp_image::encode_mkplz4(&table.finish().unwrap(), 0, 1)
    }

    #[test]
    fn installer_tables_carry_only_codedb() {
        use makepad_os_core::jit_manifest::POOL_SELECTOR_KEY;
        let seal = "ab".repeat(32);
        let root = format!("{CODEDB_DIR}{seal}/root");
        for (key, why) in [
            ("/cache/jit_boot_manifest.bin", "not a JIT cache key"), ("/cache/jit_code_snap.bin", "not a JIT cache key"),
            ("/cache/jit_baseline.seed", "not a JIT cache key"), ("/cache/jit_provided.bin", "not a JIT cache key"),
            ("/cache/relax/dso-0123456789abcdef.rcs", "not a JIT cache key"), ("/cache/unrelated", "not a JIT cache key"),
        ] {
            assert!(JitCache::unpack_codedb(&pack(&[(key, b"x")])).unwrap_err().contains(why), "{key}");
        }
        let db = JitCache::unpack_codedb(&pack(&[(&root, b"root")])).unwrap();
        assert_eq!(db.get(&root), Some(&b"root"[..]));
        assert!(JitCache::unpack_codedb(&pack(&[(POOL_SELECTOR_KEY, b"bad"), (&root, b"root")])).is_err());
    }
}
