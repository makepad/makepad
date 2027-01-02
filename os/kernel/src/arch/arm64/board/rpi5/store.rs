//! The Pi owns a single raw SD partition or a volatile Store for an initrd boot.
use super::{board::rpi5::sdhci::SdStore, boot_prof, pal_arm64, sched_arm64::{KMutex, KMutexGuard},
    store_mmap, timer, Arm64};
use alloc::vec::Vec;
use makepad_os_core::{
    abi::{StoreHoldRecord, StoreHolds}, arm64::heap_ram_store_bytes,
    block_cache::{CacheStats, CachedBlockDevice}, hal::HalError, lockdep::rank,
    ota::Sha256, store::{workspace_len, BlockDevice, Store, StoreSuperblock, STORE_BLOCK_SIZE},
    store_update::{self, RunningKernel}, sync::IrqSpinLock,
};
use makepad_os_usb_class::telemetry::STORE_IO;

type Mount = Store<'static, StoreDev>;
static STORE: KMutex<Option<Mount>, { rank::KMUTEX_STORAGE }> = KMutex::new(None);
static HOLDS: IrqSpinLock<StoreHolds<Vec<StoreHoldRecord>>, Arm64> = IrqSpinLock::new(StoreHolds::new(Vec::new()));

pub(super) fn pool_holds() -> &'static IrqSpinLock<StoreHolds<Vec<StoreHoldRecord>>, Arm64> { &HOLDS }

pub enum StoreDev {
    Sd(CachedBlockDevice<SdStore>),
    Ram(&'static mut [u8]),
    // The shared mmap planner matches this variant. A raw partition
    // cannot supply a pinned ext4 file.
    SdExt4(PinnedFile),
}

pub struct PinnedFile(core::convert::Infallible);
const _: fn(PinnedFile) -> StoreDev = StoreDev::SdExt4;

impl PinnedFile {
    pub fn inner(&self) -> &Self { match self.0 {} }
    pub fn host(&self) -> &Self { match self.0 {} }
    pub fn fast_path_active(&self) -> bool { match self.0 {} }
}

impl StoreDev {
    fn io(&mut self) -> &mut dyn BlockDevice {
        match self {
            Self::Sd(d) => d,
            Self::Ram(d) => d,
            Self::SdExt4(never) => match never.0 {},
        }
    }

    pub fn is_persistent(&self) -> bool { matches!(self, Self::Sd(_)) }

    pub fn invalidate_cache(&mut self) {
        if let Self::Sd(d) = self { d.invalidate_all(); }
    }
}

impl BlockDevice for StoreDev {
    fn block_count(&self) -> u64 {
        match self {
            Self::Sd(d) => d.block_count(),
            Self::Ram(d) => d.block_count(),
            Self::SdExt4(never) => match never.0 {},
        }
    }
    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let then = timer::monotonic_ns();
        self.io().read_blocks(start, buf)?;
        if self.is_persistent() { boot_prof::record_sd_read(buf.len(), timer::monotonic_ns() - then); }
        STORE_IO.note_read(buf.len());
        Ok(())
    }
    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
        self.io().write_blocks(start, buf)?;
        STORE_IO.note_write(buf.len());
        Ok(())
    }
    fn flush(&mut self) -> Result<(), HalError> { self.io().flush() }
}

pub(super) fn try_cache_stats() -> Option<CacheStats> {
    let mut slot = STORE.try_lock()?;
    match slot.as_mut()?.device() {
        StoreDev::Sd(d) => Some(d.stats()),
        _ => None,
    }
}

pub(super) fn recover_store_corrupt(store: &mut Store<'_, StoreDev>) -> Result<bool, HalError> {
    let StoreDev::Sd(sd) = store.device() else { return Ok(false) };
    let result = sd.reconfigure_inner(|sd| sd.recover());
    store.forget_index();
    result.map(|()| true)
}

pub(super) fn with_home<T>(_: impl FnOnce(&mut dyn BlockDevice) -> Result<T, HalError>) -> Result<T, HalError> {
    Err(HalError::NotFound)
}

pub(super) fn with_store<T>(f: impl FnOnce(&mut Mount) -> Result<T, HalError>) -> Result<T, HalError> {
    let mut slot: KMutexGuard<'_, _, { rank::KMUTEX_STORAGE }> = STORE.lock();
    let store = slot.as_mut().ok_or(HalError::NotFound)?;
    let before = (store.superblock().generation, store.source_generation());
    let result = f(store);
    if store.in_transaction() { store.abort(); }
    store_mmap::note_store_gen(before, (store.superblock().generation, store.source_generation()));
    result
}

fn install(mut store: Mount) {
    store.enable_index();
    store.set_block_pins(Some(store_mmap::pin_oracle));
    store_mmap::note_store_mounted();
    kprintln!("[store] generation {} keys {}", store.superblock().generation, store.kv_count());
    *STORE.lock() = Some(store);
    boot_prof::mark("store_mounted");
}

/// This kernel by its text, which leads its flat Image. The firmware starts it, and no other after it.
fn running_kernel() -> RunningKernel<'static> {
    extern "C" {
        static __kernel_start: u8;
        static __text_end: u8;
    }
    let start = &raw const __kernel_start;
    // SAFETY: the linker's bounds of the text, mapped read-only for the whole boot.
    let text = unsafe { core::slice::from_raw_parts(start, (&raw const __text_end).addr() - start.addr()) };
    RunningKernel { sha256: Sha256::digest(text), len: text.len() as u64, images: &super::update::SLOTS, hands_over: false }
}

pub(super) fn mount(sd: SdStore) -> Result<(), HalError> {
    let writable = sd.is_writable();
    let mut device = StoreDev::Sd(CachedBlockDevice::new(sd, 32 << 20, true));
    let blocks = StoreSuperblock::read(&mut device, &mut [0; STORE_BLOCK_SIZE])?.total_blocks;
    let workspace = pal_arm64::staging(workspace_len(blocks))?;
    let raw = alloc::boxed::Box::into_raw(workspace.into_boxed_slice());
    // SAFETY: the Store owns the workspace for the rest of the boot. If the
    // mount fails it retains no borrow, so an initrd boot can reclaim it.
    match Store::mount(device, unsafe { &mut *raw }) {
        Ok(mut store) => {
            // Still private: no store lock, mmap pins or JIT readers yet. The OTA service's
            // staged update commits here, with the watchdog kicked across it.
            if store.bitmap_rebuilt() { kprintln!("[store] the block bitmap was damaged: rebuilt from the tables"); }
            if writable {
                store.enable_index();
                store_update::apply_pending(&mut store, &running_kernel(), timer::monotonic_ns,
                    super::board::rpi5::boot_progress, |line| kprintln!("{}", line));
            }
            install(store)
        }
        Err(e) => {
            // SAFETY: mount failed and the allocation has no owner.
            unsafe { drop(alloc::boxed::Box::from_raw(raw)); }
            return Err(e);
        }
    }
    Ok(())
}

pub(super) fn mount_ram(ram: u64) -> Result<(), HalError> {
    let disk = StoreDev::Ram(pal_arm64::staging(heap_ram_store_bytes(ram) as usize)?.leak());
    let workspace = pal_arm64::staging(workspace_len(disk.block_count()))?;
    install(Store::format(disk, workspace.leak())?);
    Ok(())
}
