//! Validate the installer cache before formatting a disk or replacing any keys.
#![forbid(unsafe_code)]

use crate::vm_runner::VmArch;
use makepad_os_core::hal::HalError;
use makepad_os_core::jit_cache_pack::{inspect_archive, install, prune_slabs, ArchiveError, CodeDb, Install, InstallOutcome, SlabsBundle, ARCHIVE_MAGIC};
use makepad_os_core::jit_manifest::{PoolApp, PoolTarget, ReleaseQualification};
use makepad_os_core::mkpos_img::{inspect_pool_store, put_slabs, PoolState};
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
    CodeDb(CodeDb),
    Pool(HostBuf),
}

impl VmCache {
    /// A pool archive stays mapped until its install. A damaged one is never retried as a CodeDB.
    pub fn read(path: &Path, _arch: VmArch) -> Result<Self, String> {
        let error = |e| format!("--jit-cache {}: {e}", path.display());
        let packed = HostBuf::from_file_mmap_or_read(path).map_err(|e| error(e.to_string()))?;
        if packed.starts_with(&ARCHIVE_MAGIC) { return Ok(Self::Pool(packed)); }
        CodeDb::open(packed.to_vec()).map(Self::CodeDb).map_err(error)
    }
}

pub fn read_cache(path: &Path, arch: VmArch) -> Result<CodeDb, String> {
    match VmCache::read(path, arch)? {
        VmCache::CodeDb(cache) => Ok(cache),
        VmCache::Pool(_) => Err("expected a CodeDB bundle, not a pool archive".into()),
    }
}

/// The prelinked slabs of a pool archive (`jit-prewarm --out-slabs`).
pub fn read_slabs(path: &Path) -> Result<SlabsBundle, String> {
    std::fs::read(path).map_err(|e| e.to_string()).and_then(SlabsBundle::open).map_err(|e| format!("--jit-slabs {}: {e}", path.display()))
}

/// Installs into a private image or a staged device, which the caller publishes only after this
/// read the stored archive back. `strict` is the observed launch of the window manager from it.
/// `slabs` must be of this archive, which is checked before the first write. They replace those the
/// archive had. A store with an open transaction is refused, its edits still staged.
pub fn stage_vm_pool<D: BlockDevice>(
    store: &mut Store<'_, D>, archive: &[u8], arch: VmArch, slabs: Option<&SlabsBundle>, strict: Option<&ReleaseQualification>,
) -> Result<SelectorV2, ArchiveError> {
    // (the first slab put would commit the caller's edits)
    if store.in_transaction() { return Err(ArchiveError::Store(HalError::InvalidArg)); }
    let target = vm_target(arch);
    let mut bounce = vec![0; 16 * STORE_BLOCK_SIZE];
    if let Some(slabs) = slabs {
        let info = inspect_archive(archive, target, None, &mut bounce, &NeverCancel)?;
        slabs.check_archive(&info).map_err(|_| ArchiveError::Digest("prelinked slabs and pool archive"))?;
        // The install drops the slabs of archives the store no longer selects, so these come first.
        put_slabs(store, slabs)?;
    }
    let selector = match install(store, archive, Install::new(target), &mut bounce, &NeverCancel)? {
        InstallOutcome::Committed { selector, info } => {
            if strict.is_some_and(|q| q.covers(&info).is_err()) { return Err(ArchiveError::Digest("release qualification (MKPREL03)")); }
            selector
        }
        InstallOutcome::AlreadySelected { selector, .. } if strict.is_none() => {
            if slabs.is_some() { prune_slabs(store)?; }
            selector
        }
        InstallOutcome::AlreadySelected { .. } => return Err(ArchiveError::Stale),
        InstallOutcome::Unknown => return Err(ArchiveError::Io),
    };
    let PoolState::Warm { current, .. } = inspect_pool_store(store, target.tag(), PoolApp::Wm.id())? else {
        return Err(ArchiveError::Stale);
    };
    if current.tuple != selector.current { return Err(ArchiveError::Stale); }
    let app = current.app.ok_or(ArchiveError::Digest("VM startup app"))?;
    if strict.is_some_and(|q| app.seal != q.seal || !app.complete_o3) {
        return Err(ArchiveError::Digest("VM startup qualification"));
    }
    Ok(selector)
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::jit_cache_pack::CODEDB_DIR;

    #[test]
    fn a_codedb_file_and_a_pool_archive_are_told_apart_by_their_first_bytes() {
        let path = std::env::temp_dir().join(format!("makepad-vm-cache-{}", std::process::id()));
        let read = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            VmCache::read(&path, VmArch::X86_64)
        };
        let root = format!("{CODEDB_DIR}{}/root", "ab".repeat(32));
        let bundle = CodeDb::encode(&[(root.clone(), b"root".to_vec())]).unwrap();
        let Ok(VmCache::CodeDb(db)) = read(&bundle) else { panic!("a CodeDB bundle") };
        assert_eq!(db.get(&root), Some(&b"root"[..]));
        assert!(matches!(read(&ARCHIVE_MAGIC), Ok(VmCache::Pool(_))));
        assert!(read_cache(&path, VmArch::X86_64).is_err());
        for retired in [&b"MKPJCP01"[..], b"MKPJCP02", &bundle[..bundle.len() - 1]] { assert!(read(retired).is_err()); }
        std::fs::remove_file(&path).unwrap();
    }
}
