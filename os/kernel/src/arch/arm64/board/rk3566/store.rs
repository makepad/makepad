//! The boot Store. It is volatile until the microSD driver lands; the card variants keep the
//! shared mmap planner's types.
use super::{board::rk3566::PhysMmio, boot_prof, pal_arm64, sched_arm64::{KMutex, KMutexGuard}, store_mmap, timer, Arm64};
use alloc::vec::Vec;
use makepad_os_core::{
    abi::{StoreHoldRecord, StoreHolds}, arm64::heap_ram_store_bytes, block_cache::{CacheStats, CachedBlockDevice},
    hal::HalError, lockdep::rank, store::{workspace_len, BlockDevice, Store}, sync::IrqSpinLock,
};
use makepad_os_rk3399_soc::dwmmc::SdBlockDevice;
use makepad_os_usb_class::telemetry::STORE_IO;

type Mount = Store<'static, StoreDev>;
static STORE: KMutex<Option<Mount>, { rank::KMUTEX_STORAGE }> = KMutex::new(None);
static HOLDS: IrqSpinLock<StoreHolds<Vec<StoreHoldRecord>>, Arm64> = IrqSpinLock::new(StoreHolds::new(Vec::new()));

pub(super) fn pool_holds() -> &'static IrqSpinLock<StoreHolds<Vec<StoreHoldRecord>>, Arm64> { &HOLDS }

pub enum StoreDev {
    Ram(&'static mut [u8]),
    Sd(CachedBlockDevice<SdBlockDevice<PhysMmio>>),
    // The planner matches this variant. This board has no pinned ext4 file.
    SdExt4(PinnedFile),
}

pub struct PinnedFile(core::convert::Infallible);
const _: fn(PinnedFile) -> StoreDev = StoreDev::SdExt4;
const _: fn(CachedBlockDevice<SdBlockDevice<PhysMmio>>) -> StoreDev = StoreDev::Sd;

impl PinnedFile {
    pub fn inner(&self) -> &Self { match self.0 {} }
    pub fn host(&self) -> &Self { match self.0 {} }
    pub fn fast_path_active(&self) -> bool { match self.0 {} }
}

impl StoreDev {
    fn io(&mut self) -> &mut dyn BlockDevice {
        match self {
            Self::Ram(d) => d,
            Self::Sd(d) => d,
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
            Self::Ram(d) => d.block_count(),
            Self::Sd(d) => d.block_count(),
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
    match STORE.try_lock()?.as_mut()?.device() {
        StoreDev::Sd(d) => Some(d.stats()),
        _ => None,
    }
}

/// RAM that reads back wrong has no second copy to recover from.
pub(super) fn recover_store_corrupt(_: &mut Store<'_, StoreDev>) -> Result<bool, HalError> { Ok(false) }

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

pub(super) fn mount_ram(ram: u64) -> Result<(), HalError> {
    let disk = StoreDev::Ram(pal_arm64::staging(heap_ram_store_bytes(ram) as usize)?.leak());
    let workspace = pal_arm64::staging(workspace_len(disk.block_count()))?;
    let mut store = Store::format(disk, workspace.leak())?;
    store.enable_index();
    store.set_block_pins(Some(store_mmap::pin_oracle));
    store_mmap::note_store_mounted();
    kprintln!("[store] volatile, {} MiB", heap_ram_store_bytes(ram) >> 20);
    *STORE.lock() = Some(store);
    Ok(())
}
