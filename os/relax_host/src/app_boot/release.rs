//! The pool archives an image or an update installed (`makepad_os_core::jit_cache_pack`), as the
//! run that links from one holds them: mapped, and leased so that no upload replaces them.

use super::pool_boot::PoolMiss;
use makepad_os_core::abi::{KernelPalTable, StoreHold, STORE_HOLD_LEASE};
use makepad_os_core::jit_cache_pack::{archive_key, open_installed, RELEASE_SELECTOR_KEY};
use makepad_os_core::jit_manifest::{check_stored_seal, PoolBootRefusal};
use makepad_os_core::pool_wire::{recipe::AppSeal, GenTuple, SelectorV2};
use makepad_os_std_shim as shim;
use relax_compiler::cache::pool_app::ReleaseArchive;
use relax_compiler::pack::Bytes;
use std::sync::Arc;

const ENOENT: i32 = 2;

/// The kernel's lease on the installed archives.
pub(crate) struct Installed {
    pal: &'static KernelPalTable,
    handle: u64,
    selector: SelectorV2,
}

impl Drop for Installed {
    fn drop(&mut self) {
        let status = (self.pal.store_release)(self.handle);
        if status != 0 { eprintln!("[jit-boot] release of the installed archive failed ({status})"); }
    }
}

/// An open archive of the store, and the lease that keeps it there.
pub(crate) struct OpenArchive {
    pub archive: Arc<ReleaseArchive>,
    pub generation: u64,
    _lease: Arc<Installed>,
}

impl Installed {
    /// None: nothing is installed.
    pub fn pin(pal: &'static KernelPalTable) -> Result<Option<Arc<Self>>, PoolMiss> {
        let (key, mut out) = (RELEASE_SELECTOR_KEY.as_bytes(), StoreHold::ZERO);
        // Through the shim: it then maps the archives page by page, as it does the code pool's files.
        // SAFETY: the key and `out` are this frame's and outlive the call.
        match unsafe { shim::__mkp_store_hold(STORE_HOLD_LEASE, key.as_ptr(), key.len(), std::ptr::null(), 0, &mut out) } {
            0 => {}
            status if status == -ENOENT => return Ok(None),
            status => return Err(PoolMiss::Read(format!("installed archive: {status}"))),
        }
        let mut held = Self { pal, handle: out.handle, selector: SelectorV2 { current: GenTuple::ZERO, previous: None } };
        held.selector = SelectorV2::decode(&out.selector).map_err(|e| PoolMiss::Refused(PoolBootRefusal::Wire(e)))?;
        Ok(Some(Arc::new(held)))
    }

    /// The archive with the app `seal` names, built from the same inputs: the current one, or after
    /// a rollback to an earlier image the one it replaced. Else why the current one does not serve.
    pub fn open(self: &Arc<Self>, seal: &AppSeal) -> Result<OpenArchive, PoolMiss> {
        let (archive, tuple, refusal) = open_installed(&self.selector, |tuple| open(tuple, seal))?;
        if let Some(why) = refusal {
            println!("[jit-boot] archive {} refused: {why}; its predecessor {} is this image's", self.selector.current.generation, tuple.generation);
        }
        Ok(OpenArchive { archive, generation: tuple.generation, _lease: self.clone() })
    }
}

/// Maps the archive `tuple` names. Its root covers the header and every block's hash. Those are
/// checked here, and each block before its first use.
fn open(tuple: &GenTuple, seal: &AppSeal) -> Result<Arc<ReleaseArchive>, PoolMiss> {
    let path = archive_key(tuple);
    let bytes = Bytes::map(std::path::Path::new(&path)).ok_or_else(|| PoolMiss::Read(format!("{path} does not map")))?;
    let damaged = |e| PoolMiss::Read(format!("{path}: {e}"));
    let archive = ReleaseArchive::open(Arc::new(bytes), Some(&tuple.root_sha256)).map_err(damaged)?;
    let (stored, _) = archive.app_state(&seal.key.app_id_digest).map_err(damaged)?.ok_or(PoolMiss::Refused(PoolBootRefusal::NoApp))?;
    check_stored_seal(stored.as_ref(), seal).map_err(PoolMiss::Refused)?;
    Ok(archive)
}

impl OpenArchive {
    /// Whether the archive has the app `seal` names, and then whether it is complete at O3.
    pub fn complete(&self, seal: &AppSeal) -> Option<bool> {
        let (stored, complete) = self.archive.app_state(&seal.key.app_id_digest).ok()??;
        (stored.as_ref() == Some(seal)).then_some(complete)
    }
}
