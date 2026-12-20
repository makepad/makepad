//! The mounted store, its backing device and mmap generation tracking.
#[cfg(feature = "board-apple")]
pub(super) use makepad_os_boot_volume as volume;
#[cfg(feature = "board-virt")]
#[path = "../../../../platforms/x86_64/boot/src/guest.rs"]
mod guest;
use super::{boot_prof, mmu, sched_arm64::KMutex, store_mmap};
use alloc::{boxed::Box, vec, vec::Vec};
use makepad_os_usb_class::telemetry::STORE_IO;
use makepad_os_core::{
    abi::{StoreHoldRecord, StoreHolds}, block_cache::{CacheStats, CachedBlockDevice}, hal::HalError, lockdep::rank,
    store::{workspace_len, BlockDevice, Store, STORE_BLOCK_SIZE}, sync::IrqSpinLock,
};
#[cfg(not(feature = "board-apple"))]
use super::{rk3399_boot::{PhysMmio, RegistryUsbBlkIo, usb_store}, rk3399_sd::{self, SdBootContext}};
#[cfg(not(feature = "board-apple"))]
use makepad_os_rk3399_soc::{dwmmc::SdBlockDevice, ext4_pinned::Ext4PinnedFileDevice};
#[cfg(not(feature = "board-apple"))]
use core::sync::atomic::{AtomicU8, Ordering};

/// A volatile block device backed by an initrd or by the kernel's own memory.
pub struct RamDisk {
    pub(super) va: u64,
    pub(super) blocks: u64,
    // The fallback owns its storage. The boot memory map reserves an initrd separately.
    pub(super) _backing: Option<Vec<u8>>,
}

impl BlockDevice for RamDisk {
    fn block_count(&self) -> u64 {
        self.blocks
    }
    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let n = (buf.len() / STORE_BLOCK_SIZE) as u64;
        if buf.len() % STORE_BLOCK_SIZE != 0 || start.checked_add(n).is_none_or(|end| end > self.blocks) {
            return Err(HalError::InvalidArg);
        }
        // SAFETY: inside the reserved initrd or the allocation owned by this disk.
        unsafe { core::ptr::copy_nonoverlapping((self.va + start * STORE_BLOCK_SIZE as u64) as *const u8, buf.as_mut_ptr(), buf.len()) };
        Ok(())
    }
    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
        let n = (buf.len() / STORE_BLOCK_SIZE) as u64;
        if buf.len() % STORE_BLOCK_SIZE != 0 || start.checked_add(n).is_none_or(|end| end > self.blocks) {
            return Err(HalError::InvalidArg);
        }
        // SAFETY: as above.
        let va = self.va + start * STORE_BLOCK_SIZE as u64;
        unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), va as *mut u8, buf.len()) };
        mmu::dcache_clean_range(va, buf.len());
        Ok(())
    }
    fn flush(&mut self) -> Result<(), HalError> {
        Ok(())
    }
}

pub enum StoreDev {
    Ram(RamDisk),
    #[cfg(feature = "board-virt")]
    VirtioImage(CachedBlockDevice<guest::Device>),
    #[cfg(not(feature = "board-apple"))]
    Sd(CachedBlockDevice<SdBlockDevice<PhysMmio>>),
    #[cfg(not(feature = "board-apple"))]
    SdExt4(CachedBlockDevice<Ext4PinnedFileDevice<PhysMmio>>),
    #[cfg(not(feature = "board-apple"))]
    UsbMsc(usb_store::UsbMscBlockDevice<RegistryUsbBlkIo>),
    #[cfg(feature = "board-apple")]
    AnsNvme(CachedBlockDevice<super::apple_boot::apple_nvme_hw::AnsBlockDev>),
}

impl StoreDev {
    pub fn is_ota_writable(&self) -> bool {
        match self {
            Self::Ram(_) => true,
            #[cfg(feature = "board-virt")]
            Self::VirtioImage(_) => true,
            #[cfg(not(feature = "board-apple"))]
            Self::Sd(d) => d.inner().is_writable(),
            #[cfg(not(feature = "board-apple"))]
            Self::SdExt4(d) => d.inner().is_writable(),
            #[cfg(not(feature = "board-apple"))]
            Self::UsbMsc(d) => d.is_writable(),
            #[cfg(feature = "board-apple")]
            Self::AnsNvme(_) => true,
        }
    }

    pub fn is_persistent(&self) -> bool { !matches!(self, Self::Ram(_)) }

    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Ram(_) => "RAM",
            #[cfg(feature = "board-virt")]
            Self::VirtioImage(_) => "VirtIO image",
            #[cfg(not(feature = "board-apple"))]
            Self::Sd(_) => "SD makepad",
            #[cfg(not(feature = "board-apple"))]
            Self::SdExt4(_) => "SD ext4 pinned file",
            #[cfg(not(feature = "board-apple"))]
            Self::UsbMsc(_) => "USB MSC",
            #[cfg(feature = "board-apple")]
            Self::AnsNvme(_) => "ANS2 NVMe",
        }
    }
}

impl BlockDevice for StoreDev {
    fn block_count(&self) -> u64 {
        match self {
            Self::Ram(d) => d.block_count(),
            #[cfg(feature = "board-virt")]
            Self::VirtioImage(d) => d.block_count(),
            #[cfg(not(feature = "board-apple"))]
            Self::Sd(d) => d.block_count(),
            #[cfg(not(feature = "board-apple"))]
            Self::SdExt4(d) => d.block_count(),
            #[cfg(not(feature = "board-apple"))]
            Self::UsbMsc(d) => d.block_count(),
            #[cfg(feature = "board-apple")]
            Self::AnsNvme(d) => d.block_count(),
        }
    }
    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
        #[cfg(not(feature = "board-apple"))]
        let result = self.read_blocks_checked(start, buf);
        #[cfg(feature = "board-apple")]
        let result = match self {
            Self::Ram(d) => d.read_blocks(start, buf),
            Self::AnsNvme(d) => d.read_blocks(start, buf),
        };
        if result.is_ok() { STORE_IO.note_read(buf.len()); }
        result
    }
    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
        let result = match self {
            Self::Ram(d) => d.write_blocks(start, buf),
            #[cfg(feature = "board-virt")]
            Self::VirtioImage(d) => d.write_blocks(start, buf),
            #[cfg(not(feature = "board-apple"))]
            Self::Sd(d) => d.write_blocks(start, buf),
            #[cfg(not(feature = "board-apple"))]
            Self::SdExt4(d) => d.write_blocks(start, buf),
            #[cfg(not(feature = "board-apple"))]
            Self::UsbMsc(d) => d.write_blocks(start, buf),
            #[cfg(feature = "board-apple")]
            Self::AnsNvme(d) => d.write_blocks(start, buf),
        };
        #[cfg(not(feature = "board-apple"))]
        rk3399_sd::reconcile_store_demotion(self);
        if result.is_ok() { STORE_IO.note_write(buf.len()); }
        result
    }
    fn flush(&mut self) -> Result<(), HalError> {
        match self {
            Self::Ram(d) => d.flush(),
            #[cfg(feature = "board-virt")]
            Self::VirtioImage(d) => d.flush(),
            #[cfg(not(feature = "board-apple"))]
            Self::Sd(d) => d.flush(),
            #[cfg(not(feature = "board-apple"))]
            Self::SdExt4(d) => d.flush(),
            #[cfg(not(feature = "board-apple"))]
            Self::UsbMsc(d) => d.flush(),
            #[cfg(feature = "board-apple")]
            Self::AnsNvme(d) => d.flush(),
        }
    }
}

pub(super) struct StoreSlot {
    #[cfg(any(feature = "board-apple", feature = "board-virt"))]
    home: Option<Box<dyn BlockDevice + Send>>,
    /// Retains the physical device across a RAM override or an interrupted replacement.
    #[cfg(feature = "board-apple")]
    unmounted_nvme: Option<super::apple_boot::apple_nvme_hw::AnsBlockDev>,
    pub(super) store: Option<Store<'static, StoreDev>>,
    #[cfg(not(feature = "board-apple"))]
    pub(super) sd_boot: Option<SdBootContext>,
}

impl StoreSlot {
    /// Borrow the active device for the display worker's non-blocking generation check.
    pub(super) fn as_mut(&mut self) -> Option<&mut Store<'static, StoreDev>> {
        let store = self.store.as_mut()?;
        #[cfg(not(feature = "board-apple"))]
        if rk3399_sd::take_index_invalidation() { store.forget_index(); }
        Some(store)
    }
}

pub(super) static STORE: KMutex<StoreSlot, { rank::KMUTEX_STORAGE }> = KMutex::new(StoreSlot { store: None,
    #[cfg(any(feature = "board-apple", feature = "board-virt"))]
    home: None,
    #[cfg(feature = "board-apple")]
    unmounted_nvme: None,
    #[cfg(not(feature = "board-apple"))]
    sd_boot: None,
});

pub(super) fn try_cache_stats() -> Option<CacheStats> {
    let mut slot = STORE.try_lock()?;
    match slot.store.as_mut()?.device() {
        #[cfg(feature = "board-virt")]
        StoreDev::VirtioImage(d) => Some(d.stats()),
        #[cfg(not(feature = "board-apple"))]
        StoreDev::Sd(d) => Some(d.stats()),
        #[cfg(not(feature = "board-apple"))]
        StoreDev::SdExt4(d) => Some(d.stats()),
        #[cfg(feature = "board-apple")]
        StoreDev::AnsNvme(d) => Some(d.stats()),
        _ => Some(CacheStats::default()),
    }
}

#[cfg(not(feature = "board-apple"))]
pub(super) static STORE_STAGE2_SRC: AtomicU8 = AtomicU8::new(0);

/// Only an active partition-backed Store may supply a second Home device.
pub(super) fn with_home<T>(f: impl FnOnce(&mut dyn BlockDevice) -> Result<T, HalError>) -> Result<T, HalError> {
    #[cfg(any(feature = "board-apple", feature = "board-virt"))]
    let mut slot = STORE.lock();
    #[cfg(any(feature = "board-apple", feature = "board-virt"))]
    if let Some(home) = &mut slot.home { return f(home.as_mut()); }
    #[cfg(feature = "board-apple")]
    if let StoreDev::AnsNvme(cache) = slot.as_mut().ok_or(HalError::NotFound)?.device() {
        return cache.inner().with_home(f);
    }
    #[cfg(not(feature = "board-apple"))]
    let _ = f;
    Err(HalError::NotFound)
}

static HOLDS: IrqSpinLock<StoreHolds<Vec<StoreHoldRecord>>, super::Arm64> = IrqSpinLock::new(StoreHolds::new(Vec::new()));

/// The code pools' holds and protected namespaces. Holds are taken, and plain puts and deletes
/// checked, inside `with_store`; never across store I/O.
pub(super) fn pool_holds() -> &'static IrqSpinLock<StoreHolds<Vec<StoreHoldRecord>>, super::Arm64> {
    &HOLDS
}

/// Runs `f` on the mounted store.
pub fn with_store<T>(f: impl FnOnce(&mut Store<'static, StoreDev>) -> Result<T, HalError>) -> Result<T, HalError> {
    with_store_locked(&mut STORE.lock(), f)
}

pub(super) fn with_store_locked<T>(slot: &mut StoreSlot, f: impl FnOnce(&mut Store<'static, StoreDev>) -> Result<T, HalError>) -> Result<T, HalError> {
    let store = slot.as_mut().ok_or(HalError::NotFound)?;
    let before = (store.superblock().generation, store.source_generation());
    let result = f(store);
    store_mmap::note_store_gen(before, (store.superblock().generation, store.source_generation()));
    if store.in_transaction() {
        store.abort();
        kprintln!("[store] transaction left open; aborted");
    }
    #[cfg(not(feature = "board-apple"))]
    if rk3399_sd::take_index_invalidation() { store.forget_index(); }
    #[cfg(not(feature = "board-apple"))]
    if matches!(result, Err(HalError::Corrupt)) { rk3399_sd::recover_store_corrupt(store)?; }
    result
}

/// The workspace to mount the store on `dev`; `NotFound` without a valid superblock. A small
/// raw store can reside on a much larger stick: size the bitmap workspace from the newest
/// valid superblock, rather than from the capacity of the medium.
fn store_workspace(dev: &mut impl BlockDevice) -> Result<Vec<u8>, HalError> {
    use makepad_os_core::store::StoreSuperblock;
    let mut ws = vec![0; 2 * STORE_BLOCK_SIZE];
    dev.read_blocks(0, &mut ws)?;
    let blocks = ws.chunks_exact(STORE_BLOCK_SIZE).enumerate()
        .filter_map(|(slot, block)| StoreSuperblock::decode(block, slot as u64, dev.block_count()))
        .max_by_key(|sb| sb.generation).ok_or(HalError::NotFound)?.total_blocks;
    let size = workspace_len(blocks);
    ws.try_reserve_exact(size - ws.len()).map_err(|_| HalError::OutOfMemory)?;
    ws.resize(size, 0);
    Ok(ws)
}

/// Budget the peak additional payload while the staged files and old packs are
/// pinned. Each key commit releases its old value before the next copy, also on
/// a retry. Allow for a bitmap and directory writes. Fragmentation and deeper
/// directory copies can still fail, in which case the apply record survives.
fn apply_pending(store: &mut Store<'_, impl BlockDevice>) -> Result<(), HalError> {
    use makepad_os_core::store_update::{self, OtaRecord, StagedTarget, OTA_APPLY_KEY, OTA_RECORD_MAX};

    let Some(rec) = store.stat_kv(OTA_APPLY_KEY)? else { return Ok(()) };
    let len = rec.byte_len as usize;
    if len > OTA_RECORD_MAX { return Err(HalError::Corrupt); }
    let mut raw = Vec::new();
    raw.try_reserve_exact(len).map_err(|_| HalError::OutOfMemory)?;
    raw.resize(len, 0);
    let n = store.get_kv(OTA_APPLY_KEY, &mut raw)?;
    let record = OtaRecord::parse(&raw[..n])?;
    drop(raw);
    let mut keys = 0u64;
    let mut packs = 0u64;
    let mut peak = 0;
    for item in record.items {
        let blocks = item.len.div_ceil(STORE_BLOCK_SIZE as u64);
        match store_update::staged_target(&item.item).ok_or(HalError::Corrupt)? {
            StagedTarget::Key => {
                keys = keys.checked_add(blocks).ok_or(HalError::Corrupt)?;
                peak = peak.max(keys);
                if let Some(old) = store.stat_kv(&store_update::target_key(&item.item))? {
                    keys = keys.saturating_sub(u64::from(old.block_count));
                }
            }
            StagedTarget::Pack { .. } => packs = packs.checked_add(blocks).ok_or(HalError::Corrupt)?,
        }
    }
    let needed = peak.max(keys.saturating_add(packs))
        .saturating_add(u64::from(store.superblock().bitmap_blocks) + 2);
    if needed > store.free_blocks() {
        kprintln!("[ota] need {} free blocks, have {}", needed, store.free_blocks());
        return Err(HalError::NoSpace);
    }
    if let Some(done) = store_update::commit_staged(store)? {
        kprintln!("[ota] committed {} keys and {} packs", done.keys, done.packs);
    }
    Ok(())
}

fn mount_on(mut dev: StoreDev) -> Result<Store<'static, StoreDev>, HalError> {
    let workspace = Box::into_raw(store_workspace(&mut dev)?.into_boxed_slice());
    // SAFETY: this box has no other owner. A successful mount borrows it for the boot's
    // lifetime. On error no borrow survives and the next candidate needs its memory back.
    match Store::mount(dev, unsafe { &mut *workspace }) {
        Ok(mut store) => {
            store.enable_index();
            // The mount is still private. No store lock, mmap pins or JIT readers yet.
            if store.device().is_ota_writable() {
                if let Err(e) = apply_pending(&mut store) {
                    kprintln!("[ota] staged update failed ({:?}), continuing boot", e);
                }
            }
            Ok(store)
        }
        Err(e) => {
            unsafe { drop(Box::from_raw(workspace)); }
            Err(e)
        }
    }
}

pub(super) fn install_store(slot: &mut StoreSlot, mut store: Store<'static, StoreDev>) {
    store_mmap::note_store_mounted();
    store.set_block_pins(Some(store_mmap::pin_oracle));
    #[cfg(any(feature = "board-apple", feature = "board-virt"))]
    { slot.home = None; }
    slot.store = Some(store);
    boot_prof::mark("store_mounted");
}

pub(super) fn mount_boot_device(dev: StoreDev) -> Result<alloc::string::String, HalError> {
    let kind = dev.kind_name();
    let mut store = mount_on(dev)?;
    let writable = store.device().is_ota_writable();
    let msg = alloc::format!("{}: generation {}, {} keys, writable={}", kind, store.superblock().generation, store.kv_count(), writable);
    #[cfg(not(feature = "board-apple"))]
    let src = match store.device() {
        StoreDev::Ram(_) => 0,
        #[cfg(feature = "board-virt")]
        StoreDev::VirtioImage(_) => 0,
        #[cfg(not(feature = "board-apple"))]
        StoreDev::UsbMsc(_) => 1,
        #[cfg(not(feature = "board-apple"))]
        StoreDev::Sd(_) | StoreDev::SdExt4(_) => 2,
        #[cfg(feature = "board-apple")]
        StoreDev::AnsNvme(_) => 3,
    };
    let mut slot = STORE.lock();
    #[cfg(feature = "board-apple")]
    if matches!(slot.store.as_mut().map(Store::device), Some(StoreDev::AnsNvme(_))) {
        slot.detach_nvme()?;
    }
    install_store(&mut slot, store);
    #[cfg(not(feature = "board-apple"))]
    STORE_STAGE2_SRC.store(src, Ordering::Release);
    Ok(msg)
}

#[cfg(feature = "board-virt")]
pub(super) fn mount_virt(base: u64) -> Result<(), HalError> {
    let image = guest::discover(guest::Disk::open(base)?, makepad_os_core::abi::BootArch::Aarch64)?;
    let dev = if let Some(mut bytes) = image.ram {
        let va = bytes.as_mut_ptr() as u64;
        let disk = RamDisk { va, blocks: bytes.block_count(), _backing: Some(bytes) };
        StoreDev::Ram(disk)
    } else {
        StoreDev::VirtioImage(CachedBlockDevice::new(image.cache, 32 << 20, false))
    };
    let store = mount_on(dev)?;
    let mut slot = STORE.lock();
    install_store(&mut slot, store);
    if let Some(home) = image.home { slot.home = Some(Box::new(home)); }
    kprintln!("[virt] mounted VirtIO boot store");
    Ok(())
}

/// Mounts a RAM-backed `makepad-store` at `va` (`blocks` × 4 KiB) for Apple Silicon boot.
#[cfg(feature = "board-apple")]
pub fn mount_ram_store(va: u64, blocks: u64, backing: Option<Vec<u8>>) -> Result<alloc::string::String, HalError> {
    mount_boot_device(StoreDev::Ram(RamDisk { va, blocks, _backing: backing }))
}

/// The two RAM copies belong to the same selection, including on recovery boots.
#[cfg(feature = "board-apple")]
pub(super) fn mount_image(mut cache: Vec<u8>, mut home: Vec<u8>, flags: u32) -> Result<alloc::string::String, HalError> {
    let ram = |bytes: &mut Vec<u8>| RamDisk {
        va: bytes.as_mut_ptr() as u64, blocks: bytes.block_count(), _backing: Some(core::mem::take(bytes)),
    };
    let mut store = mount_on(StoreDev::Ram(ram(&mut cache)))?;
    // The FDT belongs to the kernel. Mirror its restrictions in the selected
    // volatile store before starting the resident image. Never read a grant
    // from disk, and never attach the internal SSD to an external boot.
    if flags != 0 { store.put_kv(b"/sys/boot/media-flags", &flags.to_le_bytes())?; }
    let home = Box::new(ram(&mut home));
    let msg = alloc::format!("{} cache keys, {} home blocks", store.kv_count(), home.block_count());
    let mut slot = STORE.lock();
    if matches!(slot.store.as_mut().map(Store::device), Some(StoreDev::AnsNvme(_))) {
        slot.detach_nvme()?;
    }
    install_store(&mut slot, store);
    slot.home = Some(home);
    Ok(msg)
}

/// Mounts a persistent Apple ANS2 NVMe `MakepadOS-Store` partition with a 32 MiB block cache.
#[cfg(feature = "board-apple")]
pub fn mount_nvme_store(dev: super::apple_boot::apple_nvme_hw::AnsBlockDev) -> Result<alloc::string::String, HalError> {
    mount_boot_device(StoreDev::AnsNvme(CachedBlockDevice::new(dev, 32 << 20, false)))
}

/// Flushes the currently mounted persistent store (no-op if none or RAM-backed).
#[cfg(feature = "board-apple")]
pub fn flush_store() {
    let mut slot = STORE.lock();
    if let Some(store) = slot.store.as_mut() {
        let _ = store.flush();
    }
}

#[cfg(feature = "board-apple")]
impl StoreSlot {
    fn detach_nvme(&mut self) -> Result<(), HalError> {
        let mounted = self.store.as_mut().ok_or(HalError::NotFound)?;
        if !matches!(mounted.device(), StoreDev::AnsNvme(_)) { return Err(HalError::Unsupported); }
        mounted.flush()?;
        let StoreDev::AnsNvme(cache) = self.store.take().unwrap().into_device() else { unreachable!() };
        self.unmounted_nvme = Some(cache.into_inner());
        store_mmap::note_store_mounted();
        Ok(())
    }
}

/// Carries this machine's Bluetooth bonds, Broadcom firmware, fleet identity and host
/// settings from its current store into `image`, or refuses the flash.
#[cfg(feature = "board-apple")]
fn carry_device_state(current: &mut Store<'_, impl BlockDevice>, image: &mut [u8]) -> Result<(), HalError> {
    let kept = makepad_os_core::store_update::preserve_device_state(current, image, wireless::bt::pairing::stage_bonds)
        .inspect_err(|e| kprintln!("[usb-rescue] refusing to flash: device state not carried over ({e:?})"))?;
    kprintln!("[usb-rescue] carrying {} Bluetooth pairing(s) and {} device key(s) into the new store", kept.bonds, kept.keys);
    Ok(())
}

/// Validate before retiring the mount. Once writing starts, even a failed write leaves
/// the physical device available for retry and the old index/cache inaccessible to callers.
#[cfg(feature = "board-apple")]
pub fn flash_verified_store_image(image: &mut [u8]) -> Result<usize, HalError> {
    let mut slot = STORE.lock();
    if let Some(dev) = slot.unmounted_nvme.as_mut() {
        return flash_unmounted_store_image(dev, image);
    }
    let store = slot.store.as_mut().ok_or(HalError::NotFound)?;
    let StoreDev::AnsNvme(cache) = store.device() else { return Err(HalError::Unsupported) };
    cache.inner().validate_image(image)?;
    carry_device_state(store, image)?;
    let StoreDev::AnsNvme(cache) = store.device() else { unreachable!() };
    let checked = cache.inner().validate_image(image)?;
    slot.detach_nvme()?;
    slot.unmounted_nvme.as_mut().unwrap().write_image(checked)
}

/// Flashes over an ANS store that no mount holds, as after a RAM override or an interrupted
/// replacement. A store that still mounts there keeps its device state; a blank or damaged
/// one has none left to carry, so it is replaced as is.
#[cfg(feature = "board-apple")]
pub(super) fn flash_unmounted_store_image(
    dev: &mut super::apple_boot::apple_nvme_hw::AnsBlockDev, image: &mut [u8],
) -> Result<usize, HalError> {
    dev.validate_image(image)?;
    let mut workspace = match store_workspace(dev) {
        Ok(ws) => Some(ws),
        Err(HalError::NotFound) => None,
        Err(e) => return Err(e),
    };
    let current = match workspace.as_mut() {
        Some(ws) => Store::mount(&mut *dev, ws),
        None => Err(HalError::NotFound),
    };
    match current {
        Ok(mut current) => carry_device_state(&mut current, image)?,
        Err(HalError::NotFound | HalError::Corrupt | HalError::InvalidArg) => {
            kprintln!("[usb-rescue] no mountable MakepadOS-Store on the SSD: nothing to carry over");
        }
        Err(e) => return Err(e),
    }
    let checked = dev.validate_image(image)?;
    dev.write_image(checked)
}

/// Flushes and cleanly shuts down the ANS device, including after a RAM override or rescue.
#[cfg(feature = "board-apple")]
pub fn shutdown_nvme_store() -> Result<(), HalError> {
    let mut slot = STORE.lock();
    if let Some(dev) = slot.unmounted_nvme.take() { return dev.shutdown(); }
    let Some(mut store) = slot.store.take() else { return Ok(()) };
    let flush = store.flush();
    let shutdown = match store.into_device() {
        StoreDev::AnsNvme(cache) => cache.into_inner().shutdown(),
        StoreDev::Ram(_) => Ok(()),
    };
    flush.and(shutdown)
}

#[cfg(not(feature = "board-apple"))]
pub(super) use super::rk3399_sd::recover_store_corrupt;
#[cfg(feature = "board-apple")]
pub(super) fn recover_store_corrupt(_: &mut Store<'_, StoreDev>) -> Result<bool, HalError> { Ok(false) }

#[cfg(feature = "board-apple")]
impl StoreDev {
    pub(super) fn invalidate_cache(&mut self) {
        if let Self::AnsNvme(d) = self { d.invalidate_all(); }
    }
}
