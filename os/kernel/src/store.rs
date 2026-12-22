//! The kernel's instance of makepad-store: on the VirtIO block device when there is one, else on
//! the SSD's MakepadOS partition when the NVMe driver was granted its write window, else on the
//! RAM disk a UEFI loader passed in (`\store.img`, one `BootData` span of `boot_reserved`).
//!
//! One sleeping mutex guards it: a transaction is held across device I/O. The safe-mode
//! responder never takes it: the boot-slot record it commits lives in raw blocks 2 and 3,
//! outside the store.
//!
//! Lookups come from RAM: the directory is indexed by its first use after a mount and follows
//! every commit, and on the SSD blocks read or written in transfers of up to 64 KiB stay in a
//! write-through cache. Larger reads go to the device outside the mutex, which they take only
//! to find their blocks (`kv_extent`, `read_blocks`), so readers on many cores keep the
//! device's queues busy instead of waiting for each other and for transactions.

#[path = "../../platforms/x86_64/boot/src/guest.rs"]
mod guest;

use crate::arch::x86_64::RankedKLock;
use crate::dev::nvme::{self, PartitionBlk};
use crate::dev::virtio_blk::{self, VirtioBlk};
use crate::mm;
use crate::sched::mutex::KMutex;
use alloc::{sync::Arc, vec::Vec};
use makepad_os_core::abi::{BootArch, BOOT_FLAG_EXTERNAL_MEDIA, BOOT_FLAG_UNSIGNED_BOOT, BOOT_FLAG_KVM,
    BOOT_FLAG_KEXEC, VIRTIO_ID_BLK, VIRTIO_MMIO_SLOT_LEN};
use makepad_os_core::block_cache::{CachedBlockDevice, CACHE_INSERT_MAX_BYTES};
use makepad_os_core::lockdep::{rank, LOCK_FLAG_NONE};
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use makepad_os_core::abi::{BootInfo, PhysSpan, StoreHoldRecord, StoreHolds};
use makepad_os_core::hal::HalError;
use makepad_os_usb_class::telemetry::STORE_IO;
use makepad_os_core::store::{workspace_len, BlockDevice, KvChunk, KvExtent, KvSnapshot, PinTable, Store, StoreSuperblock, STORE_BLOCK_SIZE, STORE_MIN_BLOCKS};

/// A store image in RAM, reached through the direct map.
#[derive(Clone, Copy)]
pub struct RamBlk {
    base: *mut u8,
    blocks: u64,
}

// SAFETY: the span is the loader's `BootData` block for the store, which no allocator hands
// out and nothing else maps writable. It is used under `STORE`, except for reads of pinned
// blocks, which nobody writes.
unsafe impl Send for RamBlk {}

impl RamBlk {
    /// The byte range of `len` bytes at block `start`, if it lies inside the disk and is whole
    /// blocks.
    fn range(&self, start: u64, len: usize) -> Result<usize, HalError> {
        if len % STORE_BLOCK_SIZE != 0 {
            return Err(HalError::InvalidArg);
        }
        let count = (len / STORE_BLOCK_SIZE) as u64;
        if start.checked_add(count).is_none_or(|end| end > self.blocks) {
            return Err(HalError::InvalidArg);
        }
        Ok(start as usize * STORE_BLOCK_SIZE)
    }
}

impl BlockDevice for RamBlk {
    fn block_count(&self) -> u64 {
        self.blocks
    }
    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let at = self.range(start_block, buf.len())?;
        unsafe { core::ptr::copy_nonoverlapping(self.base.add(at), buf.as_mut_ptr(), buf.len()) };
        Ok(())
    }
    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        let at = self.range(start_block, buf.len())?;
        unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), self.base.add(at), buf.len()) };
        Ok(())
    }
    fn flush(&mut self) -> Result<(), HalError> {
        Ok(())
    }
}

/// The store's device: the disk behind its block cache. Only `RawDev` goes around the cache,
/// for blocks the store never writes meanwhile: Home, the boot slots and pinned values.
pub type StoreDev = CachedBlockDevice<RawDev>;

/// A disk the store or Home lives on.
#[derive(Clone)]
pub enum RawDev {
    Image(Arc<KMutex<guest::Device, { rank::KMUTEX_BLK_DEV }>>),
    Virtio(virtio_blk::VirtioPartition),
    Nvme(PartitionBlk),
    RamDisk(RamBlk),
}

impl BlockDevice for RawDev {
    fn block_count(&self) -> u64 {
        match self {
            RawDev::Image(d) => d.lock().block_count(),
            RawDev::Virtio(d) => d.block_count(),
            RawDev::Nvme(d) => d.block_count(),
            RawDev::RamDisk(d) => d.block_count(),
        }
    }
    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let result = match self {
            RawDev::Image(d) => d.lock().read_blocks(start_block, buf),
            RawDev::Virtio(d) => d.read_blocks(start_block, buf),
            RawDev::Nvme(d) => d.read_blocks(start_block, buf),
            RawDev::RamDisk(d) => d.read_blocks(start_block, buf),
        };
        if result.is_ok() { STORE_IO.note_read(buf.len()); }
        result
    }
    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        let result = match self {
            RawDev::Image(d) => d.lock().write_blocks(start_block, buf),
            RawDev::Virtio(d) => d.write_blocks(start_block, buf),
            RawDev::Nvme(d) => d.write_blocks(start_block, buf),
            RawDev::RamDisk(d) => d.write_blocks(start_block, buf),
        };
        if result.is_ok() { STORE_IO.note_write(buf.len()); }
        result
    }
    fn flush(&mut self) -> Result<(), HalError> {
        match self {
            RawDev::Image(d) => d.lock().flush(),
            RawDev::Virtio(d) => d.flush(),
            RawDev::Nvme(d) => d.flush(),
            RawDev::RamDisk(d) => d.flush(),
        }
    }
}

static STORE: KMutex<Option<Store<'static, StoreDev>>, { makepad_os_core::lockdep::rank::KMUTEX_STORAGE }> = KMutex::new(None);

/// Above every lock the allocator takes: both tables grow under their lock. They are never
/// held together.
static PINS: RankedKLock<PinTable, PINS_RANK, LOCK_FLAG_NONE> = RankedKLock::new(PinTable::new());
const PINS_RANK: u8 = rank::IRQ_DEV + 1;
const HOLDS_RANK: u8 = rank::IRQ_DEV + 2;
static STORE_MOUNT_SEQ: AtomicU64 = AtomicU64::new(0);
static STORE_SEQ: AtomicU64 = AtomicU64::new(1);
static STORE_SOURCE_SEQ: AtomicU64 = AtomicU64::new(1);
static HOLDS: RankedKLock<StoreHolds<Vec<StoreHoldRecord>>, HOLDS_RANK, LOCK_FLAG_NONE> = RankedKLock::new(StoreHolds::new(Vec::new()));

pub fn kv_stat(key: &[u8]) -> Result<(u64, u64), HalError> {
    with(|s| s.snapshot_kv(key).map(|snap| (u64::from(snap.byte_len), snap.ident())))
}

/// The blocks of `snap`, which was pinned during mount `mount`, for reads outside `with`: one
/// lookup however long the read. `Io` after another mount. A pinned block is never handed out
/// again while the pin lasts, so nothing writes what these reads see.
pub fn kv_extent(snap: &KvSnapshot, mount: u64) -> Result<KvExtent<RawDev>, HalError> {
    with(|s| {
        if mount_seq() != mount { return Err(HalError::Io); }
        let dev = s.device().inner().clone();
        s.kv_extent(snap, dev)
    })
}

/// The largest read that stays under the mutex: the block cache keeps transfers up to this
/// size, so a hit costs a copy. Anything larger goes to the device either way.
pub const LOCKED_READ_MAX: usize = CACHE_INSERT_MAX_BYTES;

/// Reads whole blocks at `start` of the store's device into `buf`. Up to `LOCKED_READ_MAX`, and
/// from a RAM disk (a copy, which a transaction may be writing meanwhile), under the mutex and
/// through the cache. A larger read takes the mutex only to check its range and clone the
/// device, then waits for the device outside it; the cache is write-through, so the device
/// holds every committed block. `Io` if another mount came meanwhile.
pub fn read_blocks(start: u64, buf: &mut [u8]) -> Result<(), HalError> {
    let raw = with(|s| {
        let dev = s.device();
        if buf.len() <= LOCKED_READ_MAX || matches!(dev.inner(), RawDev::RamDisk(_)) {
            return dev.read_blocks(start, buf).map(|()| None);
        }
        let blocks = (buf.len() / STORE_BLOCK_SIZE) as u64;
        if buf.len() % STORE_BLOCK_SIZE != 0 || start.checked_add(blocks).is_none_or(|end| end > dev.block_count()) {
            return Err(HalError::InvalidArg);
        }
        Ok(Some((dev.inner().clone(), mount_seq())))
    })?;
    let Some((mut dev, mount)) = raw else { return Ok(()) };
    dev.read_blocks(start, buf)?;
    if mount_seq() != mount { return Err(HalError::Io); }
    Ok(())
}

pub fn pins() -> &'static RankedKLock<PinTable, PINS_RANK, LOCK_FLAG_NONE> { &PINS }
pub fn mount_seq() -> u64 { STORE_MOUNT_SEQ.load(Ordering::Acquire) }
pub fn store_seq() -> u64 { STORE_SEQ.load(Ordering::Acquire) }
pub fn store_source_seq() -> u64 { STORE_SOURCE_SEQ.load(Ordering::Acquire) }
/// The code pools' holds and protected namespaces. Holds are taken, and plain puts and deletes
/// checked, inside `with`; never across store I/O.
pub fn holds() -> &'static RankedKLock<StoreHolds<Vec<StoreHoldRecord>>, HOLDS_RANK, LOCK_FLAG_NONE> { &HOLDS }

fn pin_oracle(start: u64, count: u64) -> Option<core::ops::Range<u64>> {
    PINS.lock().first_pinned(mount_seq(), start, count)
}

static IMAGE_HOME: KMutex<Option<RawDev>, { rank::KMUTEX_STORAGE }> = KMutex::new(None);
const BACKEND_IMAGE: u8 = 4;
const BACKEND_NONE: u8 = 0;
const BACKEND_VIRTIO: u8 = 1;
const BACKEND_RAMDISK: u8 = 2;
const BACKEND_NVME: u8 = 3;
static BACKEND: AtomicU8 = AtomicU8::new(BACKEND_NONE);

/// Home can only come from the same verified disk as the active Store.
pub fn home_device() -> Option<(RawDev, u64)> {
    let dev = match BACKEND.load(Ordering::Acquire) {
        BACKEND_IMAGE => IMAGE_HOME.lock().clone()?,
        BACKEND_VIRTIO => RawDev::Virtio(virtio_blk::VirtioPartition::Home),
        BACKEND_NVME => RawDev::Nvme(PartitionBlk::Home),
        _ => return None,
    };
    let blocks = dev.block_count();
    (blocks != 0).then_some((dev, blocks))
}

/// What the mounted store lives on: `"virtio"`, `"nvme"`, `"ramdisk"`, or `"none"`.
pub fn backend_name() -> &'static str {
    match BACKEND.load(Ordering::Acquire) {
        BACKEND_IMAGE => "MAKEPADOS",
        BACKEND_VIRTIO => "virtio",
        BACKEND_RAMDISK => "ramdisk",
        BACKEND_NVME => "nvme",
        _ => "none",
    }
}

/// The RAM disk the loader passed, if any: the `boot_reserved` span that is whole, aligned,
/// directly mapped blocks and holds a store superblock in slot 0 or slot 1 (a freshly formatted
/// store has only slot 1). Magic, version, block size, generation parity, geometry and CRC must
/// all agree, so no page-table, stack or kernel span is ever taken for one.
pub fn ram_disk_span(bi: &BootInfo) -> Option<PhysSpan> {
    let block = STORE_BLOCK_SIZE as u64;
    bi.boot_reserved.iter().copied().find(|span| {
        let blocks = span.len / block;
        if span.base == 0 || span.base % block != 0 || span.len % block != 0 || blocks < STORE_MIN_BLOCKS || !mm::directly_mapped(span.base, span.len) {
            return false;
        }
        let slot = |n: u64| unsafe { core::slice::from_raw_parts(mm::phys_to_virt(span.base + n * block), STORE_BLOCK_SIZE) };
        StoreSuperblock::decode(slot(0), 0, blocks).is_some() || StoreSuperblock::decode(slot(1), 1, blocks).is_some()
    })
}

/// The disk that keeps the A/B boot-slot record (raw blocks 2 and 3): the VirtIO disk when it
/// is up, else the SSD's partition when it may be written. Never the RAM disk: a record there
/// would not outlive the boot.
pub fn slot_device() -> Option<RawDev> {
    if cfg!(feature = "loader-store") || BACKEND.load(Ordering::Acquire) == BACKEND_IMAGE || isolated(crate::boot_info()) {
        return None;
    }
    if virtio_blk::is_up() {
        return Some(RawDev::Virtio(VirtioBlk));
    }
    nvme::store_partition().map(RawDev::Nvme)
}

fn isolated(bi: &BootInfo) -> bool {
    bi.boot_flags & (BOOT_FLAG_EXTERNAL_MEDIA | BOOT_FLAG_UNSIGNED_BOOT) != 0
}

fn owned_ram(bytes: Vec<u8>) -> RawDev {
    let blocks = bytes.block_count();
    RawDev::RamDisk(RamBlk { base: bytes.leak().as_mut_ptr(), blocks })
}

/// The UEFI loader reserves these pages as BootData until the end of boot.
/// Never interpret a kexec PT_LOAD span as a second disk.
fn firmware_image(bi: &BootInfo) -> Result<Option<(RawDev, RawDev)>, HalError> {
    let spans = &bi.boot_reserved;
    if bi.boot_flags & (BOOT_FLAG_KVM | BOOT_FLAG_KEXEC) != 0 || spans[3].len == 0 { return Ok(None); }
    let bytes = |s: PhysSpan| -> Result<&[u8], HalError> {
        if s.base == 0 || s.base % STORE_BLOCK_SIZE as u64 != 0 || s.len == 0 || s.len > isize::MAX as u64
            || s.base.checked_add(s.len).is_none_or(|end| end > mm::hhdm_limit()) {
            return Err(HalError::Corrupt);
        }
        // SAFETY: the cold loader owns these reserved pages, mapped and checked above.
        Ok(unsafe { core::slice::from_raw_parts(mm::phys_to_virt(s.base), s.len as usize) })
    };
    if spans[2].len % STORE_BLOCK_SIZE as u64 != 0 || spans[3].len % STORE_BLOCK_SIZE as u64 != 0
        || ram_disk_span(bi) != Some(spans[2]) { return Err(HalError::Corrupt); }
    let mut cache = Vec::new();
    let source = bytes(spans[2])?;
    cache.try_reserve_exact(source.len()).map_err(|_| HalError::OutOfMemory)?;
    cache.extend_from_slice(source);
    let home = bytes(spans[3])?;
    let assets = [Some(bytes(spans[4])?), Some(bytes(spans[5])?),
        (spans[6].len != 0).then(|| bytes(spans[6])).transpose()?];
    makepad_os_boot_volume::prepare_ram_store(&mut cache, assets, bytes(spans[7])?, None)?;
    let blocks = home.block_count();
    Ok(Some((owned_ram(cache), RawDev::RamDisk(RamBlk { base: mm::phys_to_virt(spans[3].base), blocks }))))
}

/// The device a mount uses: the VirtIO disk when it is up, else the SSD's partition when the
/// NVMe driver holds its write window, else the loader's RAM disk.
fn pick_device() -> Result<(RawDev, u8), HalError> {
    let bi = crate::boot_info();
    // A development image runs entirely from the loader's RAM store.
    if cfg!(feature = "loader-store") {
        return ram_disk(bi);
    }
    if let Some((cache, home)) = firmware_image(bi)? {
        *IMAGE_HOME.lock() = Some(home);
        return Ok((cache, BACKEND_IMAGE));
    }
    if isolated(bi) { return Err(HalError::NotFound); }
    if virtio_blk::is_up() {
        return Ok((RawDev::Virtio(VirtioBlk), BACKEND_VIRTIO));
    }
    // The legacy driver relinquishes the queue when it finds no Store GUID.
    // Only the VM runner supplies a whole image on this reset transport.
    if bi.boot_flags & BOOT_FLAG_KVM != 0 && mm::dma::usable() {
        if let Some(desc) = bi.virtio_device(VIRTIO_ID_BLK) {
            let base = mm::vmm::map_mmio(desc.phys_base, VIRTIO_MMIO_SLOT_LEN as usize,
                makepad_os_core::hal::PageFlags::CACHE_UC)?;
            let mount = guest::discover(guest::Disk::open(base)?, BootArch::X86_64)?;
            let device = |dev| RawDev::Image(Arc::new(KMutex::new(dev)));
            *IMAGE_HOME.lock() = mount.home.map(device);
            let cache = match mount.ram { Some(bytes) => owned_ram(bytes), None => device(mount.cache) };
            return Ok((cache, BACKEND_IMAGE));
        }
    }
    if let Some(partition) = nvme::store_partition() {
        return Ok((RawDev::Nvme(partition), BACKEND_NVME));
    }
    ram_disk(bi)
}

fn ram_disk(bi: &BootInfo) -> Result<(RawDev, u8), HalError> {
    let span = ram_disk_span(bi).ok_or(HalError::NotFound)?;
    let ram = RamBlk { base: mm::phys_to_virt(span.base), blocks: span.len / STORE_BLOCK_SIZE as u64 };
    Ok((RawDev::RamDisk(ram), BACKEND_RAMDISK))
}

/// The store's working memory (two bitmaps and a block), for as long as the kernel runs.
fn workspace(total_blocks: u64) -> Result<&'static mut [u8], HalError> {
    let len = workspace_len(total_blocks);
    let mut ws: Vec<u8> = Vec::new();
    ws.try_reserve_exact(len).map_err(|_| HalError::OutOfMemory)?;
    ws.resize(len, 0);
    Ok(ws.leak())
}

/// The block cache's share of RAM for a store on `dev`: 1/64, from 64 to 128 MiB, taken 1 MiB
/// at a time as blocks come in. None for the others: a RAM disk is as fast, and a VM's disk is
/// cached by its host.
fn cache_budget(dev: &RawDev) -> usize {
    match dev {
        RawDev::Nvme(_) => (mm::total_frames() * mm::PAGE_SIZE as usize / 64).clamp(64 << 20, 128 << 20),
        RawDev::Image(_) | RawDev::Virtio(_) | RawDev::RamDisk(_) => 0,
    }
}

fn open(make: fn(StoreDev, &'static mut [u8]) -> Result<Store<'static, StoreDev>, HalError>) -> Result<(), HalError> {
    let (dev, backend) = pick_device()?;
    let mut slot = STORE.lock();
    if slot.is_some() {
        return Err(HalError::AlreadyMapped);
    }
    let ws = workspace(dev.block_count())?;
    let ptr = ws.as_mut_ptr();
    let len = ws.len();
    let budget = cache_budget(&dev);
    match make(CachedBlockDevice::new(dev, budget, true), ws) {
        Ok(mut store) => {
            STORE_MOUNT_SEQ.fetch_add(1, Ordering::AcqRel);
            store.set_block_pins(Some(pin_oracle));
            store.enable_index();
            // Before anyone else may use the store, the OTA service's staged update commits,
            // with the watchdog fed across it. A RAM disk does not outlive a boot, so no update
            // can be waiting on one.
            if !matches!(store.device().inner(), RawDev::RamDisk(_)) {
                use crate::arch::x86_64::{time, watchdog};
                makepad_os_core::store_update::apply_pending(&mut store, time::monotonic_ns, watchdog::system_feed,
                    |line| kprintln!("{}", line));
            }
            *slot = Some(store);
            STORE_SEQ.fetch_add(1, Ordering::Release);
            STORE_SOURCE_SEQ.fetch_add(1, Ordering::Release);
            BACKEND.store(backend, Ordering::Release);
            Ok(())
        }
        Err(e) => {
            // No store borrowed the workspace: give it back.
            drop(unsafe { Vec::from_raw_parts(ptr, len, len) });
            Err(e)
        }
    }
}

/// Mounts the store on the block device, or on the loader's RAM disk. `NotFound` when there is
/// neither or no store on it. A boot never formats a disk, with one exception: the SSD's
/// partition holds no store and carries a valid format request for exactly that partition.
pub fn mount() -> Result<(), HalError> {
    match open(|dev, ws| Store::mount(dev, ws)) {
        Err(HalError::NotFound) if !isolated(crate::boot_info()) && !virtio_blk::is_up()
            && crate::boot_info().virtio_device(VIRTIO_ID_BLK).is_none() && nvme::format_requested() => {
            kprintln!("[store] nvme: no store in the partition, formatting it as requested");
            open(|dev, ws| Store::format(dev, ws))
        }
        result => result,
    }
}

/// Saves the crashes earlier boots left (`crash_harvest::harvest`) and hands this boot's crash
/// extent to the disk driver's fatal path. Only a store the kernel writes on a disk directly
/// gets one: a RAM disk does not outlive the boot, and a loader image has no polled path.
pub fn harvest_crashes() {
    use crate::arch::x86_64::flight;
    let backend = BACKEND.load(Ordering::Acquire);
    if backend != BACKEND_VIRTIO && backend != BACKEND_NVME {
        return;
    }
    let published = with(|s| crate::crash_harvest::harvest(s, flight::previous_fatal(), flight::boot_id(), flight::exec_generation()))
        .and_then(|e| match backend {
            BACKEND_VIRTIO => virtio_blk::publish_crash_extent(e.start_block, e.block_count),
            _ => nvme::publish_crash_extent(e.start_block, e.block_count),
        });
    if let Err(e) = published {
        kprintln!("[crash-harvest] no crash capture this boot: {:?}", e);
    }
}

/// If the NVMe partition is mounted and the UEFI loader also passed a RAM store containing
/// `/sys/seed_nvme`, import every other key and extent from that RAM store into the NVMe store
/// on-device (skipping entries already matching on disk).
pub fn import_ram_seed(bi: &BootInfo) {
    if BACKEND.load(Ordering::Acquire) != BACKEND_NVME {
        return;
    }
    let Some(span) = ram_disk_span(bi) else { return };
    let blocks = span.len / STORE_BLOCK_SIZE as u64;
    let mut ws: Vec<u8> = Vec::new();
    if ws.try_reserve_exact(workspace_len(blocks)).is_err() {
        kprintln!("[store] seed: out of memory for RAM store workspace");
        return;
    }
    ws.resize(workspace_len(blocks), 0);
    let ram = RamBlk { base: mm::phys_to_virt(span.base), blocks };
    let Ok(mut seed) = Store::mount(ram, &mut ws) else { return };
    if !matches!(seed.stat_kv(b"/sys/seed_nvme"), Ok(Some(_))) {
        return;
    }
    kprintln!(
        "[store] seed: importing RAM seed ({} keys, {} extents) into nvme",
        seed.kv_count(),
        seed.extent_count()
    );
    let mut keys: Vec<(Vec<u8>, u32, u32)> = Vec::new();
    let _ = seed.for_each_kv(b"", |rec| {
        if rec.key() != b"/sys/seed_nvme" {
            keys.push((rec.key().to_vec(), rec.byte_len, rec.payload_crc32));
        }
    });
    let mut extents = Vec::new();
    let _ = seed.for_each_extent(|ext| extents.push(*ext));
    let mut bounce: Vec<u8> = Vec::new();
    let mut chunk_buf: Vec<u8> = Vec::new();
    let mut cmp_buf: Vec<u8> = Vec::new();
    if bounce.try_reserve_exact(64 * 1024).is_err()
        || chunk_buf.try_reserve_exact(STORE_BLOCK_SIZE).is_err()
        || cmp_buf.try_reserve_exact(4 * STORE_BLOCK_SIZE).is_err()
    {
        kprintln!("[store] seed: out of memory for copy buffers");
        return;
    }
    bounce.resize(64 * 1024, 0);
    chunk_buf.resize(STORE_BLOCK_SIZE, 0);
    cmp_buf.resize(4 * STORE_BLOCK_SIZE, 0);
    let (mut imported_k, mut skipped_k, mut imported_e, mut skipped_e) = (0u32, 0u32, 0u32, 0u32);
    let res = with(|nvme| {
        for (key, len, crc) in &keys {
            crate::arch::x86_64::watchdog::system_feed();
            if let Ok(Some(cur)) = nvme.stat_kv(key) {
                if cur.byte_len == *len && cur.payload_crc32 == *crc {
                    skipped_k += 1;
                    continue;
                }
            }
            let mut cur = seed.open_kv_read(key)?;
            let mut chunk_pos = 0usize;
            let mut chunk_len = 0usize;
            nvme.put_kv_stream(key, *len as usize, &mut bounce, |_off, dst| {
                crate::arch::x86_64::watchdog::system_feed();
                let mut written = 0;
                while written < dst.len() {
                    if chunk_pos == chunk_len {
                        match seed.read_kv_chunk(&mut cur, &mut chunk_buf)? {
                            KvChunk::Data { n, .. } => {
                                chunk_pos = 0;
                                chunk_len = n;
                            }
                            KvChunk::Done | KvChunk::Changed => return Err(HalError::Io),
                        }
                    }
                    let take = (dst.len() - written).min(chunk_len - chunk_pos);
                    dst[written..written + take].copy_from_slice(&chunk_buf[chunk_pos..chunk_pos + take]);
                    written += take;
                    chunk_pos += take;
                }
                Ok(())
            })?;
            imported_k += 1;
        }
        for ext in &extents {
            crate::arch::x86_64::watchdog::system_feed();
            let mut matches = false;
            if let Ok(Some(cur)) = nvme.find_extent(ext.id) {
                if cur.byte_len == ext.byte_len && cur.kind == ext.kind && cur.block_count == ext.block_count {
                    let (a0, rest) = cmp_buf.split_at_mut(STORE_BLOCK_SIZE);
                    let (b0, rest) = rest.split_at_mut(STORE_BLOCK_SIZE);
                    let (a1, b1) = rest.split_at_mut(STORE_BLOCK_SIZE);
                    let last = ext.block_count.saturating_sub(1);
                    if seed.read_extent(ext, 0, a0).is_ok()
                        && nvme.read_extent(&cur, 0, b0).is_ok()
                        && seed.read_extent(ext, last, a1).is_ok()
                        && nvme.read_extent(&cur, last, b1).is_ok()
                        && a0 == b0
                        && a1 == b1
                    {
                        matches = true;
                    }
                }
                if !matches {
                    let _ = nvme.free_extent(ext.id);
                }
            }
            if matches {
                skipped_e += 1;
                continue;
            }
            let dst_ext = nvme.alloc_extent(ext.id, ext.byte_len, ext.align_2m != 0, ext.kind)?;
            let step = (bounce.len() / STORE_BLOCK_SIZE) as u64;
            let mut blk = 0u64;
            while blk < ext.block_count {
                crate::arch::x86_64::watchdog::system_feed();
                let n = (ext.block_count - blk).min(step);
                let bytes = n as usize * STORE_BLOCK_SIZE;
                seed.read_extent(ext, blk, &mut bounce[..bytes])?;
                nvme.write_extent(&dst_ext, blk, &bounce[..bytes])?;
                blk += n;
            }
            nvme.flush()?;
            imported_e += 1;
        }
        Ok(())
    });
    match res {
        Ok(()) => kprintln!("[store] seed: done (keys +{imported_k} ={skipped_k}, extents +{imported_e} ={skipped_e})"),
        Err(e) => kprintln!("[store] seed: FAILED: {e:?} (keys +{imported_k} ={skipped_k}, extents +{imported_e} ={skipped_e})"),
    }
}

/// Makes an empty store on the block device (or RAM disk) and mounts it.
#[cfg(feature = "selftest")]
pub fn format() -> Result<(), HalError> {
    open(|dev, ws| Store::format(dev, ws))
}

/// Runs `f` on the mounted store. `NotFound` when none is mounted.
pub fn with<R>(f: impl FnOnce(&mut Store<'static, StoreDev>) -> Result<R, HalError>) -> Result<R, HalError> {
    let mut slot = STORE.lock();
    let store = slot.as_mut().ok_or(HalError::NotFound)?;
    let before = (store.superblock().generation, store.source_generation());
    let result = f(store);
    let after = (store.superblock().generation, store.source_generation());
    if after.0 != before.0 {
        STORE_SEQ.fetch_add(after.0.wrapping_sub(before.0), Ordering::Release);
    }
    if after.1 != before.1 {
        STORE_SOURCE_SEQ.fetch_add(after.1.wrapping_sub(before.1), Ordering::Release);
    }
    result
}
