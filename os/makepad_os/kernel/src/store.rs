//! The kernel's instance of makepad-store: on the VirtIO block device when there is one, else on
//! the SSD's MakepadOS partition when the NVMe driver was granted its write window, else on the
//! RAM disk a UEFI loader passed in (`\store.img`, one `BootData` span of `boot_reserved`).
//!
//! One sleeping mutex guards it: a transaction is held across device I/O. The safe-mode
//! responder never takes it: the boot-slot record it commits lives in raw blocks 2 and 3,
//! outside the store.

use crate::arch::x86_64::KLock;
use crate::dev::nvme::{self, PartitionBlk};
use crate::dev::virtio_blk::{self, VirtioBlk};
use crate::mm;
use crate::sched::mutex::KMutex;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use makepad_os_core::abi::{BootInfo, PhysSpan};
use makepad_os_core::hal::HalError;
use makepad_os_core::store::{workspace_len, BlockDevice, PinTable, Store, StoreSuperblock, STORE_BLOCK_SIZE, STORE_MIN_BLOCKS};

/// A store image in RAM, reached through the direct map.
#[derive(Clone, Copy)]
pub struct RamBlk {
    base: *mut u8,
    blocks: u64,
}

// SAFETY: the span is the loader's `BootData` block for the store, which no allocator hands
// out and nothing else maps writable; it is used only under `STORE`.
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

/// The device the store lives on.
pub enum StoreDev {
    Virtio(VirtioBlk),
    Nvme(PartitionBlk),
    RamDisk(RamBlk),
}

impl BlockDevice for StoreDev {
    fn block_count(&self) -> u64 {
        match self {
            StoreDev::Virtio(d) => d.block_count(),
            StoreDev::Nvme(d) => d.block_count(),
            StoreDev::RamDisk(d) => d.block_count(),
        }
    }
    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        match self {
            StoreDev::Virtio(d) => d.read_blocks(start_block, buf),
            StoreDev::Nvme(d) => d.read_blocks(start_block, buf),
            StoreDev::RamDisk(d) => d.read_blocks(start_block, buf),
        }
    }
    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        match self {
            StoreDev::Virtio(d) => d.write_blocks(start_block, buf),
            StoreDev::Nvme(d) => d.write_blocks(start_block, buf),
            StoreDev::RamDisk(d) => d.write_blocks(start_block, buf),
        }
    }
    fn flush(&mut self) -> Result<(), HalError> {
        match self {
            StoreDev::Virtio(d) => d.flush(),
            StoreDev::Nvme(d) => d.flush(),
            StoreDev::RamDisk(d) => d.flush(),
        }
    }
}

static STORE: KMutex<Option<Store<'static, StoreDev>>, { makepad_os_core::lockdep::rank::KMUTEX_STORAGE }> = KMutex::new(None);

static PINS: KLock<PinTable> = KLock::new(PinTable::new());
static STORE_MOUNT_SEQ: AtomicU64 = AtomicU64::new(0);
static STORE_SEQ: AtomicU64 = AtomicU64::new(1);
static STORE_SOURCE_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn kv_stat(key: &[u8]) -> Result<(u64, u64), HalError> {
    with(|s| s.snapshot_kv(key).map(|snap| (u64::from(snap.byte_len), snap.ident())))
}

pub fn pins() -> &'static KLock<PinTable> { &PINS }
pub fn mount_seq() -> u64 { STORE_MOUNT_SEQ.load(Ordering::Acquire) }
pub fn store_seq() -> u64 { STORE_SEQ.load(Ordering::Acquire) }
pub fn store_source_seq() -> u64 { STORE_SOURCE_SEQ.load(Ordering::Acquire) }

fn pin_oracle(start: u64, count: u64) -> Option<u64> {
    PINS.lock().first_pinned(mount_seq(), start, count)
}

const BACKEND_NONE: u8 = 0;
const BACKEND_VIRTIO: u8 = 1;
const BACKEND_RAMDISK: u8 = 2;
const BACKEND_NVME: u8 = 3;
static BACKEND: AtomicU8 = AtomicU8::new(BACKEND_NONE);

/// What the mounted store lives on: `"virtio"`, `"nvme"`, `"ramdisk"`, or `"none"`.
pub fn backend_name() -> &'static str {
    match BACKEND.load(Ordering::Acquire) {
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
        let mapped = span.base.checked_add(span.len).is_some_and(|end| end <= mm::hhdm_limit());
        if span.base == 0 || span.base % block != 0 || span.len % block != 0 || blocks < STORE_MIN_BLOCKS || !mapped {
            return false;
        }
        let slot = |n: u64| unsafe { core::slice::from_raw_parts(mm::phys_to_virt(span.base + n * block), STORE_BLOCK_SIZE) };
        StoreSuperblock::decode(slot(0), 0, blocks).is_some() || StoreSuperblock::decode(slot(1), 1, blocks).is_some()
    })
}

/// The disk that keeps the A/B boot-slot record (raw blocks 2 and 3): the VirtIO disk when it
/// is up, else the SSD's partition when it may be written. Never the RAM disk: a record there
/// would not outlive the boot.
pub fn slot_device() -> Option<StoreDev> {
    if virtio_blk::is_up() {
        return Some(StoreDev::Virtio(VirtioBlk));
    }
    nvme::store_partition().map(StoreDev::Nvme)
}

/// The device a mount uses: the VirtIO disk when it is up, else the SSD's partition when the
/// NVMe driver holds its write window, else the loader's RAM disk.
fn pick_device() -> Result<(StoreDev, u8), HalError> {
    if virtio_blk::is_up() {
        return Ok((StoreDev::Virtio(VirtioBlk), BACKEND_VIRTIO));
    }
    if let Some(partition) = nvme::store_partition() {
        return Ok((StoreDev::Nvme(partition), BACKEND_NVME));
    }
    let span = ram_disk_span(crate::boot_info()).ok_or(HalError::NotFound)?;
    let ram = RamBlk { base: mm::phys_to_virt(span.base), blocks: span.len / STORE_BLOCK_SIZE as u64 };
    Ok((StoreDev::RamDisk(ram), BACKEND_RAMDISK))
}

/// The store's working memory (two bitmaps and a block), for as long as the kernel runs.
fn workspace(total_blocks: u64) -> Result<&'static mut [u8], HalError> {
    let len = workspace_len(total_blocks);
    let mut ws: Vec<u8> = Vec::new();
    ws.try_reserve_exact(len).map_err(|_| HalError::OutOfMemory)?;
    ws.resize(len, 0);
    Ok(ws.leak())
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
    match make(dev, ws) {
        Ok(mut store) => {
            STORE_MOUNT_SEQ.fetch_add(1, Ordering::AcqRel);
            store.set_block_pins(Some(pin_oracle));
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
        Err(HalError::NotFound) if matches!(pick_device(), Ok((StoreDev::Nvme(_), _))) && nvme::format_requested() => {
            kprintln!("[store] nvme: no store in the partition, formatting it as requested");
            open(|dev, ws| Store::format(dev, ws))
        }
        result => result,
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
