//! The arm64 `KernelPalTable`: the kernel services the resident JIT image calls, as plain
//! function pointers. Memory (dual-view W^X code units, demand-paged anonymous memory, DMA),
//! the boot store, scheduling and raw Ethernet are shared by all resident threads.
//!
//! Every region is demand-paged: its frames come in the data or instruction abort of the first
//! touch (`demand_page`), zeroed or filled from the pinned store snapshot. A code unit's frame is mapped twice: read+execute (or what
//! `wx_protect_rx` set) at its address, read+write `WX_ALIAS_DELTA` above it; never both at one
//! address.

use super::board::{self, Arm64Board, Board};
use super::boot_store::{pool_holds, with_home, with_store, StoreDev};
#[cfg(feature = "board-apple")]
use super::boot_store::read_home;
#[cfg(not(feature = "board-apple"))]
use super::boot_store::with_home as read_home;
use super::sched_arm64::KMutex;
#[cfg(not(feature = "board-apple"))]
use makepad_os_usb_class::telemetry::CachedMilliC;
use makepad_os_usb_class::telemetry::{list_threads, NET_IO, STORE_IO};
use super::boot_prof::{self, PalOp};
use super::store_mmap::{self, store_kv_close, store_kv_open, store_kv_stat, store_read_kv_range, store_seq, store_source_seq, vm_map_store_kv};
use super::vectors::uaccess::{guest_range_ok, try_copy_from_guest, try_copy_to_guest};
use makepad_os_core::store::{BlockDevice, ExtentEntry, KvChunk, KvStream, Store, STORE_BLOCK_SIZE, STORE_MAX_KEY_LEN};
use makepad_os_core::store::stage_table::StageTable;
use makepad_os_core::pool_wire::{PoolError, PublishOutcome, SelectorV2};
use super::vectors::{self, SavedFaultFrame, TrapFrame, FAULT_STACK_HEADROOM, SAVED_FAULT_FRAME_SIZE};
use super::hv_pal::{Hypervisor, NewPages};
use super::{mm_heap, mmu, psci, sched_arm64, timer, uart8250};
use makepad_os_core::elf::ElfTlsInfo;
use alloc::alloc::{alloc_zeroed, dealloc, realloc, Layout};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::convert::Infallible;
use core::mem::size_of_val;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use makepad_os_core::abi::*;
use makepad_os_core::csprng::FastKeyErasureRng;
use makepad_os_core::wall_clock::*;
#[cfg(not(feature = "board-apple"))]
use makepad_os_rk3399_soc::{i2c::I2c, rk808_rtc};
use makepad_os_core::ota::OtaPatchMeta;
use makepad_os_core::arm64::PteFlags;
use makepad_os_core::hal::HalError;
use makepad_os_core::ota_phrase::{canonicalize_ota_key_text, OTA_KEY_FILE_MAX, OTA_KEY_PATHS};
use makepad_os_core::lockdep::rank;
pub(super) use makepad_os_core::slab::ranges::find;
use makepad_os_core::slab::ranges::{self, RangeKind, RegionList};
use makepad_os_core::sync::{IrqGuard, IrqSpinLock, RankedIrqSpinLock, LOCK_FLAG_NO_ALLOC, LOCK_FLAG_RT_SAFE};
use makepad_os_usb_class::registry as usb;
use super::usb_platform::Arm64UsbPlatform as UsbPlatform;

// The RK3399 image, code aliases and DMA use the RK page-table granule.
const PAGE: u64 = makepad_os_core::arm64::PAGE_SIZE;
use store_mmap::PAGE as MMAP_PAGE;
const BLOCK_2M: u64 = 2 << 20;

const EFAULT: i32 = 14;
const _: () = assert!(vectors::uaccess::EFAULT == -EFAULT);
pub(super) const EXT_IO_CHUNK: usize = 512 << 10;
#[cfg(not(feature = "board-apple"))]
const _: () = assert!(EXT_IO_CHUNK == makepad_os_rk3399_soc::dwmmc::MAX_SECTORS_PER_CMD * makepad_os_rk3399_soc::dwmmc::SECTOR);
const _: () = assert!(EXT_IO_CHUNK % STORE_BLOCK_SIZE == 0);
/// The buffer of a long read or in-place write. Apple's controller splits a transfer over up to
/// 16 commands of 256 KiB, so a smaller one would leave most of its queue idle.
#[cfg(feature = "board-apple")]
const BULK_IO_CHUNK: usize = 4 << 20;
#[cfg(not(feature = "board-apple"))]
const BULK_IO_CHUNK: usize = EXT_IO_CHUNK;

const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const EIO: i32 = 5;
const EBADF: i32 = 9;
const EAGAIN: i32 = 11;
const ENOMEM: i32 = 12;
const EACCES: i32 = 13;
const EBUSY: i32 = 16;
const EEXIST: i32 = 17;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const ENOSPC: i32 = 28;
const EROFS: i32 = 30;
const ENOSYS: i32 = 38;
const EBADMSG: i32 = 74;

pub(super) fn errno(e: HalError) -> i32 {
    match e {
        HalError::Unsupported => ENOSYS,
        HalError::InvalidArg | HalError::UnalignedAddress | HalError::WxViolation => EINVAL,
        HalError::OutOfMemory => ENOMEM,
        HalError::AlreadyMapped => EEXIST,
        HalError::NotMapped | HalError::NotFound => ENOENT,
        HalError::NoSpace => ENOSPC,
        _ => EIO,
    }
}

fn status(r: Result<(), HalError>) -> i32 {
    match r {
        Ok(()) => 0,
        Err(e) => -errno(e),
    }
}

/// # Safety
/// Every bit pattern must be valid and every byte initialized, including explicit
/// padding. Only the integer-only, fixed-layout PAL records below qualify.
pub(super) unsafe trait PalValue: Copy + Default {}
macro_rules! pal_values {
    ($($t:ty),* $(,)?) => {$(
        // SAFETY: integer fields and arrays with no implicit padding in the ABI.
        unsafe impl PalValue for $t {}
    )*};
}
pal_values!(
    u8, u32, u64, [u8; 4], VirtioInputEvent, WallClockInfo, SelfUpdateStatus, StoreKvSnap,
    RtThreadConfig, CpuTopoEntry, PciDeviceDesc, makepad_os_core::hv::HvCaps,
    UsbAudioDeviceInfo, UsbAudioStreamCfg, UsbMidiPortInfo, UsbMidiEvent,
    UsbVideoDeviceInfo, UsbVideoStreamCfg, UsbVideoFrameMeta, UsbBlkDeviceInfo,
    UsbSerialPortInfo, UsbSerialConfig, UsbDeviceSummary, UsbXferReq,
    PalSysTelemetry, PalCoreStat, PalThreadStat, VcpuRunState, IrqInject, makepad_os_core::hv::VcpuRegs,
    makepad_os_core::hv::VcpuRegsArm64, makepad_os_core::hv::HvSharedFrame,
    makepad_os_core::hv::HvMemRange, makepad_os_core::hv::HvRamStats,
    StorePublishResult, StoreHold, H264EncodeRequest, PalClockPageInfo, PalLeaseSubmit, PalLeaseToken,
);

fn copy_in<T: PalValue>(dst: &mut [T], src: *const T) -> Result<(), i32> {
    // SAFETY: T permits arbitrary bytes. Only the assembly fixup reads the
    // untrusted address. PAL callers own the buffer for the duration of the copy.
    unsafe {
        let bytes = core::slice::from_raw_parts_mut(dst.as_mut_ptr().cast(), size_of_val(dst));
        try_copy_from_guest(bytes, src as usize)
    }
}

fn read_guest<T: PalValue>(src: *const T) -> Result<T, i32> {
    let mut value = T::default();
    copy_in(core::slice::from_mut(&mut value), src)?;
    Ok(value)
}

fn copy_out<T: PalValue>(dst: *mut T, src: &[T]) -> Result<(), i32> {
    // SAFETY: T has no uninitialized bytes. The PAL destination belongs to
    // the caller and is accessed only through the fault-fixing byte copy.
    unsafe {
        let bytes = core::slice::from_raw_parts(src.as_ptr().cast(), size_of_val(src));
        try_copy_to_guest(dst as usize, bytes)
    }
}

fn guest_buffer<T: PalValue>(ptr: *const T, count: usize, input: bool) -> Result<Vec<T>, i32> {
    let len = count.checked_mul(size_of::<T>()).ok_or(-EINVAL)?;
    if len != 0 && !guest_range_ok(ptr as usize, len) { return Err(-EFAULT); }
    let mut buf = Vec::new();
    buf.try_reserve_exact(count).map_err(|_| -ENOMEM)?;
    buf.resize(count, T::default());
    if input { copy_in(&mut buf, ptr)?; }
    Ok(buf)
}

pub(super) fn write_guest<T: PalValue>(dst: *mut T, value: T) -> i32 {
    copy_out(dst, core::slice::from_ref(&value)).err().unwrap_or(0)
}

// --- regions -------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// `PAL_PROT_*` of anonymous memory.
    Anon(u32),
    StoreFile { pin: u64, seq: u64, va_origin: u64, file_origin: u64, prot: u32 },
    /// The code part of a unit: its view's protection (0 none, 1 read-only, 2 read+execute).
    Code { unit: u64, prot: u8 },
    /// The write alias of a unit's code part.
    Alias { rest: u64 },
    UnitData { unit: u64, prot: u32 },
    Stack,
    Image(u32),
    Lz4Image { segment: usize, prot: u32 },
    /// Unmapped, and its pages go chunk by chunk (`drain_dying`). No lookup finds it.
    Dying(PageOwner),
}

pub(super) type Region = ranges::Region<Kind>;

impl RangeKind for Kind {
    fn dying(self) -> Self { Kind::Dying(self.owner()) }
    fn is_dying(self) -> bool { matches!(self, Kind::Dying(_)) }
    fn joins(self, next: Self) -> bool {
        // A stack begins with its guard, an alias stands for its unit, and an image's regions are
        // its segments: those stay whole. Code and data name their unit, so those of two units
        // that touch stay apart.
        self == next && matches!(self, Kind::Anon(_) | Kind::StoreFile { .. } | Kind::UnitData { .. } | Kind::Code { .. })
    }
}

/// Lock order: `REGIONS -> {HEAP, mmu::LOCK} -> BUDDY`. Taken only through `lock_regions`.
static REGIONS: IrqSpinLock<RegionList<Kind>, super::Arm64> = IrqSpinLock::new(RegionList::new());
/// The core holding `REGIONS`, `u32::MAX` when none. A fault this core takes while it holds
/// the lock (a recursive `page_in`) panics with a report instead of spinning on itself.
static REGIONS_OWNER: AtomicU32 = AtomicU32::new(u32::MAX);

/// `REGIONS` held, with `REGIONS_OWNER` set to this core and IRQs+FIQs masked throughout.
pub(super) struct RegionsGuard {
    guard: Option<IrqGuard<'static, RegionList<Kind>, super::Arm64>>,
    saved: usize,
}

impl core::ops::Deref for RegionsGuard {
    type Target = RegionList<Kind>;
    fn deref(&self) -> &RegionList<Kind> {
        self.guard.as_deref().unwrap()
    }
}

impl core::ops::DerefMut for RegionsGuard {
    fn deref_mut(&mut self) -> &mut RegionList<Kind> {
        self.guard.as_deref_mut().unwrap()
    }
}

impl Drop for RegionsGuard {
    fn drop(&mut self) {
        REGIONS_OWNER.store(u32::MAX, Ordering::Release);
        drop(self.guard.take());
        <super::Arm64 as makepad_os_core::hal::Arch>::restore_irqs(self.saved);
    }
}

/// Takes `REGIONS`. IRQs and FIQs go off before this core's index is read, so the thread
/// cannot migrate between reading it and checking or setting `REGIONS_OWNER`. `diag`: the
/// faulting access `(va, write, exec)` when called from `page_in`, for the panic report.
fn lock_regions_checked(diag: Option<(u64, bool, bool)>) -> RegionsGuard {
    let saved = <super::Arm64 as makepad_os_core::hal::Arch>::disable_irqs();
    let me = super::core_index() as u32;
    if REGIONS_OWNER.load(Ordering::Acquire) == me {
        <super::Arm64 as makepad_os_core::hal::Arch>::restore_irqs(saved);
        if let Some((va, write, exec)) = diag {
            panic!("[pal] recursive page_in while core {} holds REGIONS (va={:#x} write={} exec={})", me, va, write, exec);
        } else {
            panic!("[pal] recursive REGIONS lock on core {}", me);
        }
    }
    let guard = REGIONS.lock();
    REGIONS_OWNER.store(me, Ordering::Release);
    RegionsGuard { guard: Some(guard), saved }
}

pub(super) fn lock_regions() -> RegionsGuard {
    lock_regions_checked(None)
}
static NEXT_UNIT: AtomicU64 = AtomicU64::new(VA_JIT_RX_BASE);
static NEXT_MMAP: AtomicU64 = AtomicU64::new(VA_MMAP_BASE);
static NEXT_ARENA: AtomicU64 = AtomicU64::new(VA_SFI_BASE);

fn page_span(addr: u64, len: usize, page: u64) -> Option<(u64, u64)> {
    if len == 0 { return None; }
    let base = addr & !(page - 1);
    let end = addr.checked_add(len as u64)?.checked_next_multiple_of(page)?;
    (end > base).then_some((base, end - base))
}

pub(super) fn anon_flags(prot: u32) -> Option<PteFlags> {
    if prot & PAL_PROT_EXEC != 0 {
        // Executable anonymous memory has no writable view here: W^X.
        Some(PteFlags::JitRx)
    } else if prot & PAL_PROT_WRITE != 0 {
        Some(PteFlags::JitRw)
    } else if prot & PAL_PROT_READ != 0 {
        Some(PteFlags::KernelRo)
    } else {
        None
    }
}

fn code_flags(prot: u8) -> Option<PteFlags> {
    match prot {
        1 => Some(PteFlags::KernelRo),
        2 => Some(PteFlags::JitRx),
        _ => None,
    }
}

/// The frames the mappings of each kind own, and those of guests' RAM, counted where a page gets
/// its frame and where the frame is freed. The write alias of a code page owns the frame both
/// views share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PageOwner {
    Image, Anon, UnitData, Code, Stack, StoreFile,
    /// Only the Apple boards run guests.
    #[cfg(feature = "board-apple")]
    GuestVm,
}

const PAGE_OWNERS: [&str; 7] = ["image", "anon", "unit_data", "code", "stack", "store_file", "guest_vm"];
static OWNED_FRAMES: [AtomicU64; PAGE_OWNERS.len()] = [const { AtomicU64::new(0) }; PAGE_OWNERS.len()];

impl Kind {
    fn owner(self) -> PageOwner {
        match self {
            Kind::Anon(_) => PageOwner::Anon,
            Kind::StoreFile { .. } => PageOwner::StoreFile,
            Kind::Code { .. } | Kind::Alias { .. } => PageOwner::Code,
            Kind::UnitData { .. } => PageOwner::UnitData,
            Kind::Stack => PageOwner::Stack,
            Kind::Image(_) | Kind::Lz4Image { .. } => PageOwner::Image,
            Kind::Dying(owner) => owner,
        }
    }
}

impl PageOwner {
    pub(super) fn mapped(self, frames: u64) { OWNED_FRAMES[self as usize].fetch_add(frames, Ordering::Relaxed); }
    pub(super) fn freed(self, frames: u64) { OWNED_FRAMES[self as usize].fetch_sub(frames, Ordering::Relaxed); }
}

/// One line: what each kind of mapping and the guests' RAM hold, and what else the frame
/// allocator gave out (kernel heap, DMA, GPU, page tables).
pub(super) fn log_memory(why: &str) {
    log_memory_at(why, mm_heap::free_frame_count());
}

fn log_memory_at(why: &str, free: u64) {
    const KIB: u64 = mm_heap::PAGE as u64 >> 10;
    let owned = OWNED_FRAMES.each_ref().map(|n| n.load(Ordering::Relaxed));
    let total = mm_heap::total_frame_count();
    let used = total.saturating_sub(free);
    // Telemetry includes memory outside the frame allocator. Live heap
    // bytes are part of the kernel residual, never an additional owner.
    let boot_kib = BOOT_RAM.load(Ordering::Acquire) >> 10;
    let resident = boot_kib.saturating_sub(free * KIB);
    let outside = boot_kib.saturating_sub(total * KIB);
    let heap = mm_heap::heap_bytes() >> 10;
    let [image, anon, unit_data, code, stack, store_file, guest_vm] = owned.map(|n| n * KIB);
    let [n0, n1, n2, n3, n4, n5, n6] = PAGE_OWNERS;
    #[cfg(feature = "board-apple")]
    let (evicted, refaulted) = super::reclaim::counts();
    #[cfg(not(feature = "board-apple"))]
    let (evicted, refaulted) = (0, 0);
    kprintln!("[mem] {why}: used_KiB={} free_KiB={} {n0}={image} {n1}={anon} {n2}={unit_data} {n3}={code} {n4}={stack} {n5}={store_file} {n6}={guest_vm} kernel={} {n5}_evicted={evicted} {n5}_refaulted={refaulted} reserve_min={}/{} resident_KiB={resident} outside_pool_KiB={outside} kernel_heap_live_KiB={heap}",
        used * KIB, free * KIB, used.saturating_sub(owned.iter().sum()) * KIB, mm_heap::reserve_min(), mm_heap::RESERVE_FRAMES);
}

/// Logs memory when its use moved by 256 MiB since the last line.
fn log_memory_moves(free: u64) {
    static LOGGED: AtomicU64 = AtomicU64::new(0);
    const STEP: u64 = (256 << 20) / mm_heap::PAGE as u64;
    let used = mm_heap::total_frame_count().saturating_sub(free);
    let last = LOGGED.load(Ordering::Relaxed);
    if used.abs_diff(last) >= STEP && LOGGED.compare_exchange(last, used, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        log_memory_at("moved", free);
    }
}

/// Unmaps every page of `[base, base + len)` and frees the frames the mappings own.
pub(super) fn release_pages(base: u64, len: u64, owner: PageOwner) {
    let mut freed = 0;
    board::vm::unmap_range_batched(base, len, |pa| { mm_heap::free_frames(pa, 0); freed += 1; });
    owner.freed(freed);
}

/// `Board::release_mmap_pages` for each region in the range: no page is mapped outside one.
fn release_mmap_range(regions: &[Region], base: u64, len: u64) {
    for r in ranges::overlapping(regions, base, len) {
        let (lo, hi) = (r.base.max(base), r.end().min(base + len));
        r.kind.owner().freed(Board::release_mmap_pages(lo, hi - lo));
    }
}

/// Finishes the unmap of what is dying in `[base, base + len)`, whoever began it. `REGIONS` is
/// let go after every chunk, and a due thread switch happens there. Nothing in the range is dying
/// when it returns the lock.
fn drain_dying(mut regions: RegionsGuard, base: u64, len: u64) -> RegionsGuard {
    let release = |r: Region, prune: bool| {
        r.kind.owner().freed(Board::release_mmap_pages(r.base, r.len));
        if prune { Board::release_mmap_tables(r.base, r.len); }
    };
    while ranges::retire_chunk(&mut regions, base, len, Board::LEAF, release) {
        if !ranges::overlapping(&regions, base, len).iter().any(|r| r.kind.is_dying()) { break; }
        drop(regions);
        sched_arm64::yield_if_requested();
        regions = lock_regions();
    }
    regions
}

/// Gives back the pages of the live regions in `[base, base + len)`, `REGIONS` taken for a chunk
/// at a time. The mappings stay: the next access starts over with a fresh page.
fn decommit(base: u64, len: u64) {
    let (mut at, end) = (base, base + len);
    while at < end {
        let regions = lock_regions();
        let Some(r) = ranges::live_chunk(&regions, at, end, Board::LEAF) else { return };
        r.kind.owner().freed(Board::release_mmap_pages(r.base, r.len));
        drop(regions);
        at = r.end();
        sched_arm64::yield_if_requested();
    }
}

pub(super) enum PageIn {
    Mapped,
    StoreFill(store_mmap::StoreFillReq),
    /// A permitted access whose page could not be backed: `OutOfMemory` when no frame was
    /// free, else the mapping error. Reported, then handled like `NotMapped`.
    Unbacked(HalError),
    NotMapped,
}

/// The most pages one fault backs: the aligned 64 KiB around it with 4 KiB leaves, and the page
/// alone with larger ones.
const FAULT_AROUND: usize = if Board::LEAF == 4096 { 16 } else { 1 };

/// The zeroed frames of one fault: the faulting page's first, then its neighbours'.
type SpareFrames = [Option<mm_heap::SpareFrame>; FAULT_AROUND];

/// Neighbours are a guess, so they get frames only while more than a sixteenth of RAM is free.
fn frames_plentiful() -> bool { mm_heap::free_frame_count() > mm_heap::total_frame_count() / 16 }

/// Resolve resident/zero-backed pages atomically or return a store plan for sleepable I/O.
/// Fresh frames are allocated and zeroed with `REGIONS` free, and everything is looked up again
/// before they are mapped.
fn page_in_step(va: u64, write: bool, exec: bool, frame: Option<&TrapFrame>) -> PageIn {
    let mut spare: SpareFrames = [const { None }; FAULT_AROUND];
    loop {
        let wanted = match try_page_in(va, write, exec, frame, &mut spare) {
            Ok(done) => return done,
            Err(wanted) => if wanted > 1 && frames_plentiful() { wanted } else { 1 },
        };
        for slot in &mut spare[..wanted] {
            *slot = mm_heap::SpareFrame::zeroed();
            if slot.is_none() { break; }
        }
        if spare[0].is_none() { return PageIn::Unbacked(HalError::OutOfMemory); }
    }
}

/// One attempt of `page_in_step`. `Err` is the number of frames it can use when it takes one and
/// `spare` has none.
fn try_page_in(va: u64, write: bool, exec: bool, frame: Option<&TrapFrame>, spare: &mut SpareFrames) -> Result<PageIn, usize> {
    let regions = lock_regions_checked(Some((va, write, exec)));
    let Some(r) = find(&regions, va) else { return Ok(PageIn::NotMapped) };
    let large_anon = MMAP_PAGE != Board::LEAF && matches!(r.kind, Kind::Anon(_));
    let page_size = if large_anon { MMAP_PAGE } else { Board::LEAF };
    let page = va & !(page_size - 1);
    // The addresses whose pages one fault may back: one kind of mapping under one protection.
    let mut around = (page, page + page_size);
    // The two views of a code page share one frame.
    let (rx_va, flags_rx, alias_va) = match r.kind {
        Kind::Lz4Image { segment, prot } => {
            if write || (exec && prot & PAL_PROT_EXEC == 0) { return Ok(PageIn::NotMapped); }
            if Board::translate(page).is_some() { return Ok(PageIn::Mapped); }
            let Some(frame) = frame else { return Ok(PageIn::NotMapped) };
            drop(regions);
            return Ok(store_mmap::image_fault(frame, || super::jit_image_load::fault(segment, page)));
        }
        Kind::StoreFile { prot, .. } => {
            if write || prot == 0 || (exec && prot & PAL_PROT_EXEC == 0) { return Ok(PageIn::NotMapped); }
            let fault_page = va & !(MMAP_PAGE - 1);
            if mmap_page_present(fault_page) { return Ok(PageIn::Mapped); }
            return Ok(store_mmap::plan_window(r, fault_page).map_or(PageIn::NotMapped, PageIn::StoreFill));
        }
        Kind::UnitData { prot, .. } => {
            let Some(f) = anon_flags(prot) else { return Ok(PageIn::NotMapped) };
            if exec || (write && !f.writable()) { return Ok(PageIn::NotMapped); }
            around = (r.base, r.end());
            (page, Some(f), None)
        }
        Kind::Stack => {
            if exec || page < r.base + STACK_GUARD { return Ok(PageIn::NotMapped); }
            (page, Some(PteFlags::JitRw), None)
        }
        Kind::Image(prot) | Kind::Anon(prot) => {
            let Some(f) = anon_flags(prot) else { return Ok(PageIn::NotMapped) };
            if (write && !f.writable()) || (exec && !f.executable()) {
                return Ok(PageIn::NotMapped);
            }
            if matches!(r.kind, Kind::Anon(_)) && !large_anon { around = (r.base, r.end()); }
            (page, Some(f), None)
        }
        Kind::Code { prot, .. } => {
            let f = code_flags(prot);
            if write || f.is_none() || (exec && !f.is_some_and(|f| f.executable())) {
                return Ok(PageIn::NotMapped);
            }
            (page, f, Some(page + WX_ALIAS_DELTA))
        }
        Kind::Alias { .. } => {
            if exec {
                return Ok(PageIn::NotMapped);
            }
            let rx = page - WX_ALIAS_DELTA;
            let Some((code, prot)) = find(&regions, rx).and_then(|c| match c.kind { Kind::Code { prot, .. } => Some((c, prot)), _ => None }) else {
                return Ok(PageIn::NotMapped);
            };
            around = (r.base.max(code.base + WX_ALIAS_DELTA), r.end().min(code.end() + WX_ALIAS_DELTA));
            (rx, code_flags(prot), Some(page))
        }
        Kind::Dying(_) => return Ok(PageIn::NotMapped),
    };
    // The permanent write alias owns each code frame, even when the executable
    // view temporarily has protection NONE. Only ordinary mappings own themselves.
    let owner = alias_va.unwrap_or(rx_va);
    let resident = Board::translate(owner);
    let pa = match resident {
        Some(pa) => pa,
        None => {
            let window = page_size * FAULT_AROUND as u64;
            let from = around.0.max(page & !(window - 1));
            let to = around.1.min((page & !(window - 1)) + window);
            let absent = |at: &u64| *at != page && Board::translate(*at).is_none();
            let Some(fresh) = spare[0].take() else {
                return Err(1 + (from..to).step_by(page_size as usize).filter(absent).count());
            };
            let pa = fresh.take();
            let flags = if alias_va.is_some() { PteFlags::JitRw } else { flags_rx.unwrap() };
            let result = if large_anon {
                Board::map_frame(owner, pa, flags)
            } else {
                board::vm::map_page_owned(owner, pa, flags, true)
            };
            if let Err(e) = result {
                mm_heap::free_frames(pa, 0);
                return Ok(PageIn::Unbacked(e));
            }
            let mut mapped = 1;
            let neighbours = (from..to).step_by(page_size as usize).filter(absent);
            for (at, fresh) in neighbours.zip(spare[1..].iter_mut().map_while(Option::take)) {
                let pa = fresh.take();
                if board::vm::map_page_owned(at, pa, flags, true).is_err() {
                    mm_heap::free_frames(pa, 0);
                    break;
                }
                mapped += 1;
                // Only the write alias of code has neighbours with a second view. A view that
                // stays absent faults on its own.
                if let (Some(_), Some(flags)) = (alias_va, flags_rx) {
                    let rx = at - WX_ALIAS_DELTA;
                    if Board::translate(rx).is_none() { let _ = board::vm::map_page_owned(rx, pa, flags, false); }
                }
            }
            r.kind.owner().mapped(mapped);
            pa
        }
    };
    if let (Some(_), Some(flags)) = (alias_va, flags_rx) {
        if Board::translate(rx_va).is_none() {
            if let Err(e) = board::vm::map_page_owned(rx_va, pa, flags, false) {
                return Ok(PageIn::Unbacked(e));
            }
        }
    }
    Ok(PageIn::Mapped)
}

/// Says why a permitted access faulted, so running out of frames never reads as a wild
/// pointer. The first 16 and then every power-of-two count are printed.
fn report_unbacked(va: u64, error: HalError) {
    static UNBACKED: AtomicU64 = AtomicU64::new(0);
    let n = UNBACKED.fetch_add(1, Ordering::Relaxed) + 1;
    if n > 16 && !n.is_power_of_two() { return; }
    let (free, total) = (mm_heap::free_frame_count(), mm_heap::total_frame_count());
    if error == HalError::OutOfMemory {
        kprintln!("[pal] out of memory: demand fault at {:#x} found no free frame ({} of {} frames free, {} so far)", va, free, total, n);
        log_memory("out of memory");
    } else {
        kprintln!("[pal] demand fault at {:#x} could not map its page: {:?} ({} of {} frames free, {} so far)", va, error, free, total, n);
    }
}

const STACK_GUARD: u64 = 64 << 10;

/// Includes an unmapped guard at the low end. The address range can be reused only
/// after the dispatcher has returned to its permanent stack and dropped the thread.
pub(super) struct StackMapping { base: u64, len: u64 }
impl StackMapping {
    pub fn new(size: usize, commit: bool) -> Option<Self> {
        let page = Board::LEAF;
        let len = (size as u64).checked_next_multiple_of(page)?.checked_add(STACK_GUARD)?;
        let mut regions = lock_regions();
        // The first gap that holds it: one walk, as the regions are in order.
        let mut base = VA_STACK_BASE;
        for r in ranges::overlapping(&regions, VA_STACK_BASE, VA_HEAP_BASE - VA_STACK_BASE) {
            if r.base.saturating_sub(base) >= len { break; }
            base = r.end();
        }
        if base.checked_add(len)? > VA_HEAP_BASE { return None; }
        regions.try_reserve(1).ok()?;
        regions.push(Region { base, len, kind: Kind::Stack });
        drop(regions);
        let stack = Self { base, len };
        if commit {
            for va in (stack.lo()..stack.hi()).step_by(page as usize) {
                if !matches!(page_in_step(va, true, false, None), PageIn::Mapped) { return None; }
            }
        }
        Some(stack)
    }
    pub fn lo(&self) -> u64 { self.base + STACK_GUARD }
    pub fn hi(&self) -> u64 { self.base + self.len }
}
impl Drop for StackMapping {
    fn drop(&mut self) {
        let mut regions = lock_regions();
        // The region is the whole range, so nothing splits.
        ranges::tombstone(&mut regions, self.base, self.len, |_| {});
        drain_dying(regions, self.base, self.len);
    }
}

// Stacks and the host image are kernel-owned. PAL mmap operations may change only
// the image's allocator windows, never a kernel mapping or another thread's guard.
fn mutable_window(base: u64, len: u64) -> bool {
    base.checked_add(len).is_some_and(|end| (base >= VA_SFI_BASE && end <= VA_STACK_BASE)
        || (base >= VA_HEAP_BASE && end <= VA_MMAP_END))
}

// --- virtual memory and dual-view code ------------------------------------------------------------

extern "C" fn wx_reserve_unit(at_hint: u64, code_len: usize, rest_len: usize, out_rw_alias: *mut u64) -> u64 {
    if thread_is_rt() != 0 { return 0; }
    let page = Board::LEAF;
    let Some(code) = (code_len as u64).checked_next_multiple_of(page) else { return 0 };
    let Some(rest) = (rest_len as u64).checked_next_multiple_of(page) else { return 0 };
    let Some(total) = code.checked_add(rest) else { return 0 };
    if total == 0 {
        return 0;
    }
    if !out_rw_alias.is_null() && !guest_range_ok(out_rw_alias as usize, size_of::<u64>()) { return 0; }
    let mut regions = lock_regions();
    let entries = 2 * usize::from(code != 0) + usize::from(rest != 0);
    if regions.try_reserve(entries).is_err() { return 0; }
    // REGIONS serializes the reservation cursor with publication.
    let next = NEXT_UNIT.load(Ordering::Relaxed);
    if at_hint != 0 && (at_hint % page != 0 || at_hint < next) { return 0; }
    let base = if at_hint != 0 { at_hint } else { next.next_multiple_of(BLOCK_2M) };
    let Some(end) = base.checked_add(total) else { return 0 };
    if end > VA_JIT_RW_BASE { return 0; }
    NEXT_UNIT.store(end, Ordering::Relaxed);
    if code != 0 {
        regions.push(Region { base, len: code, kind: Kind::Code { unit: base, prot: 2 } });
        regions.push(Region { base: base + WX_ALIAS_DELTA, len: code, kind: Kind::Alias { rest } });
    }
    if rest != 0 {
        regions.push(Region {
            base: base + code,
            len: rest,
            kind: Kind::UnitData { unit: base, prot: PAL_PROT_READ | PAL_PROT_WRITE },
        });
    }
    drop(regions);
    if !out_rw_alias.is_null() && write_guest(out_rw_alias, base + WX_ALIAS_DELTA) != 0 {
        wx_retire_unit(base, code_len, rest_len);
        return 0;
    }
    base
}

extern "C" fn wx_protect_rx(rx_addr: u64, len: usize, prot: u8) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    if prot > 2 {
        return -EINVAL;
    }
    let page = Board::LEAF;
    let Some((base, len)) = page_span(rx_addr, len, page) else { return -EINVAL };
    let mut regions = lock_regions();
    // The whole range must be code.
    let mut va = base;
    while va < base + len {
        match find(&regions, va) {
            Some(r) if matches!(r.kind, Kind::Code { .. }) => va = r.base + r.len,
            _ => return -EINVAL,
        }
    }
    if !regions.reserve_edits(base, len, 0) { return -ENOMEM; }
    let Ok(()) = regions.change(base, len, |_, _, kind| -> Result<(), Infallible> {
        if let Kind::Code { prot: current, .. } = kind { *current = prot; }
        Ok(())
    });
    regions.coalesce(base, base + len);
    let res = board::vm::protect_range_batched(base, len, code_flags(prot), false, |pa| mm_heap::free_frames(pa, 0));
    res.map_or_else(|e| -errno(e), |()| 0)
}

extern "C" fn wx_retire_unit(rx_base: u64, code_len: usize, rest_len: usize) {
    if thread_is_rt() != 0 { return; }
    let page = Board::LEAF;
    let Some(code) = (code_len as u64).checked_next_multiple_of(page) else { return };
    let Some(rest) = (rest_len as u64).checked_next_multiple_of(page) else { return };
    let Some(total) = code.checked_add(rest) else { return };
    if rx_base < VA_JIT_RX_BASE || rx_base.checked_add(total).is_none_or(|end| end > VA_JIT_RW_BASE) { return; }
    let alias = rx_base + WX_ALIAS_DELTA;
    let mut regions = lock_regions();
    let matches_unit = if code != 0 {
        find(&regions, alias) == Some(Region { base: alias, len: code, kind: Kind::Alias { rest } })
    } else if rest != 0 {
        let mut at = rx_base;
        while at < rx_base + rest {
            match find(&regions, at) {
                Some(r) if matches!(r.kind, Kind::UnitData { unit, .. } if unit == rx_base) => at = r.base + r.len,
                _ => break,
            }
        }
        at == rx_base + rest
    } else {
        false
    };
    if !matches_unit { return; }
    // The code view first: the alias owns the frames, and a page of it faults only while its code
    // is live. The unit's regions end where it does, so nothing splits.
    ranges::tombstone(&mut regions, rx_base, total, |_| {});
    regions = drain_dying(regions, rx_base, total);
    if code != 0 {
        ranges::tombstone(&mut regions, alias, code, |_| {});
        drain_dying(regions, alias, code);
    }
}

extern "C" fn icache_sync(rx_addr: u64, len: usize) {
    let _ = code_publish_sync(rx_addr, len);
}

/// Cleans the data cache to the point of unification and invalidates the instruction cache
/// across the inner-shareable domain, then this core's `isb`. No acknowledged context-sync
/// IPI reaches the other cores, so a reader there executes its own `isb` after it acquires
/// the code's publication.
extern "C" fn code_publish_sync(rx_addr: u64, len: usize) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let end = match code_publish_end(rx_addr, len) { Ok(end) => end, Err(e) => return e };
    if rx_addr < VA_JIT_RX_BASE || end > VA_JIT_RW_BASE { return -EFAULT; }
    let page = Board::LEAF;
    // What one hold of REGIONS cleans, with IRQs off: tens of microseconds.
    const HOLD: u64 = 128 << 10;
    // From here on one invalidation of the whole instruction cache costs less than one per line.
    let whole = end - rx_addr > HOLD;
    let mut invalidate = whole;
    // REGIONS pins both views against retirement and mprotect. The write alias owns each code
    // page, touched in the RX view or not, and the PIPT data cache sees the same lines through the
    // linear map: one walk of the alias finds all there is to clean. One barrier ends the walk, on
    // the core that did it: the next hold may run on another.
    let clean = |at: u64, stop: u64| {
        let base = at & !(page - 1);
        let pages = (stop - base).div_ceil(page) as usize;
        board::vm::for_each_mapped_page(base + WX_ALIAS_DELTA, pages, |alias, pa| {
            let rx = alias - WX_ALIAS_DELTA;
            let (from, to) = (at.max(rx), stop.min(rx + page));
            mmu::dcache_clean_pou_range_no_barrier(mmu::phys_to_virt(pa) + (from - rx), (to - from) as usize);
        });
        mmu::cache_barrier();
    };
    let mut at = rx_addr;
    while at < end {
        let regions = lock_regions();
        let Some(region) = find(&regions, at).filter(|r| matches!(r.kind, Kind::Code { .. })) else { return -EFAULT };
        let stop = end.min(region.base + region.len).min((at & !(page - 1)) + HOLD);
        clean(at, stop);
        if whole {
            at = stop;
            continue;
        }
        while at < stop {
            let base = at & !(page - 1);
            let next = stop.min(base + page);
            // Never issue a cache op on an absent RX mapping.
            if Board::translate(base).is_some() {
                mmu::icache_invalidate_range_no_barrier(at, (next - at) as usize);
            } else {
                invalidate = true;
            }
            at = next;
        }
        mmu::cache_barrier();
        mmu::instruction_barrier();
    }
    // It names no address, so the mappings may change under it.
    if invalidate { mmu::icache_invalidate_all(); }
    0
}

extern "C" fn code_publish_caps() -> u32 {
    PAL_CODE_SYNC_CHECKED
}

pub(super) fn mmap_page_present(page: u64) -> bool { Board::translate(page).is_some() }

pub(super) fn map_mmap_page(page: u64, pa: u64, flags: PteFlags) -> Result<(), HalError> {
    Board::map_frame(page, pa, flags)?;
    PageOwner::StoreFile.mapped(1);
    Ok(())
}

fn alloc_mmap_va(regions: &[Region], hint: u64, len: u64, flags: u32) -> Option<u64> {
    if flags & (PAL_MAP_FIXED | PAL_MAP_FIXED_NOREPLACE) != 0 {
        return (hint % MMAP_PAGE == 0 && mutable_window(hint, len)).then_some(hint);
    }
    if hint >= VA_MMAP_BASE && hint % MMAP_PAGE == 0 && hint.checked_add(len).is_some_and(|end|
        end <= VA_MMAP_END && ranges::overlapping(regions, hint, len).is_empty()) {
        return Some(hint);
    }
    let stride = len.checked_next_multiple_of(BLOCK_2M)?;
    let mut candidate = NEXT_MMAP.load(Ordering::Acquire);
    loop {
        let end = candidate.checked_add(stride)?;
        if end > VA_MMAP_END { return None; }
        let Some(hit) = ranges::overlapping(regions, candidate, len).last()
            else { return Some(candidate) };
        candidate = (hit.base + hit.len).checked_next_multiple_of(BLOCK_2M)?.max(end);
    }
}

fn remove_mmap_regions(regions: &mut RegionList<Kind>, base: u64, len: u64) -> store_mmap::RemovedPins {
    let mut removed = store_mmap::RemovedPins::default();
    regions.remove(base, len, |kind| if let Kind::StoreFile { pin, .. } = kind { removed.record(pin); });
    removed
}

pub(super) fn map_mmap_region(hint: u64, len: usize, flags: u32, kind: impl FnMut(u64) -> Option<Kind>) -> u64 {
    map_mmap_region_with(hint, len, flags, kind, |_| {})
}

/// `PAL_MAP_FIXED` replaces what is mapped there in one step. A long range gives its pages back
/// first, chunk by chunk, but only once the replacement has all it can fail to get. `kind` is
/// asked again after that, as `REGIONS` was free meanwhile.
fn map_mmap_region_with(hint: u64, len: usize, flags: u32,
    mut kind: impl FnMut(u64) -> Option<Kind>, publish: impl FnOnce(u64)) -> u64 {
    let Some((_, len)) = page_span(0, len, MMAP_PAGE) else { return 0 };
    let mut regions = lock_regions();
    let Some(base) = alloc_mmap_va(&regions, hint, len, flags) else { return 0 };
    if flags & PAL_MAP_DECOMMIT != 0 {
        if flags & PAL_MAP_FIXED == 0 { return 0; }
        drop(regions);
        decommit(base, len);
        return base;
    }
    let mut early = None;
    if flags & PAL_MAP_FIXED != 0 && len > ranges::chunk_bytes(Board::LEAF) {
        if !regions.reserve_edits(base, len, 1) { return 0; }
        early = kind(base);
        if early.is_none() { return 0; }
        drop(regions);
        decommit(base, len);
        regions = lock_regions();
    }
    if flags & (PAL_MAP_FIXED | PAL_MAP_FIXED_NOREPLACE) != 0 { regions = drain_dying(regions, base, len); }
    let overlaps = !ranges::overlapping(&regions, base, len).is_empty();
    if overlaps && flags & PAL_MAP_FIXED == 0 { return 0; }
    let ready = if regions.reserve_edits(base, len, 1) { kind(base) } else { None };
    let Some(kind) = ready else {
        if let Some(Kind::StoreFile { pin, .. }) = early {
            let mut unused = store_mmap::RemovedPins::default();
            unused.record(pin);
            store_mmap::gc_removed_pins(&regions, &unused);
        }
        return 0;
    };
    let removed = if overlaps {
        release_mmap_range(&regions, base, len);
        Some(remove_mmap_regions(&mut regions, base, len))
    } else { None };
    publish(base);
    regions.push(Region { base, len, kind });
    regions.coalesce(base, base + len);
    if let Some(removed) = removed { store_mmap::gc_removed_pins(&regions, &removed); }
    if (VA_MMAP_BASE..VA_MMAP_END).contains(&base) {
        if let Some(advance) = (base + len).checked_next_multiple_of(BLOCK_2M) {
            NEXT_MMAP.fetch_max(advance.min(VA_MMAP_END), Ordering::AcqRel);
        }
    }
    base
}

extern "C" fn vm_map_copy(hint: u64, len: usize, prot: u32, flags: u32, src: *const u8, src_len: usize) -> u64 {
    if thread_is_rt() != 0 { return 0; }
    use makepad_os_core::paging::copy_tables::{Frames, Plan};
    if !valid_map_copy(len, prot, flags, src, src_len) || (src_len != 0 && !guest_range_ok(src as usize, src_len)) { return 0; }
    let Some((_, span)) = page_span(0, len, MMAP_PAGE) else { return 0 };
    let page = MMAP_PAGE as usize;
    let exec = prot & PAL_PROT_EXEC != 0;
    let Ok(mut frames) = Frames::populate(span as usize / page, || mm_heap::alloc_frames(0), |pa| mm_heap::free_frames(pa, 0), |i, pa| {
        let direct = mmu::phys_to_virt(pa);
        // SAFETY: a fresh frame.
        let buf = unsafe {
            mm_heap::zero_frames(pa, page);
            core::slice::from_raw_parts_mut(direct as *mut u8, page)
        };
        let off = i * page;
        let n = page.min(src_len.saturating_sub(off));
        if n != 0 { unsafe { try_copy_from_guest(&mut buf[..n], src as usize + off) }.map_err(|_| HalError::InvalidArg)?; }
        if exec { mmu::dcache_clean_pou_range(direct, page); }
        Ok(())
    }) else { return 0 };
    let Ok(mut plan) = Plan::new(span, Board::LEAF) else { return 0 };
    map_mmap_region_with(hint, len, flags, |base| {
        board::vm::prepare_copy_tables(&mut plan, base, base + span).ok()?;
        Some(Kind::Anon(prot))
    }, |base| {
        if exec { mmu::icache_invalidate_all(); }
        board::vm::publish_copy_pages(base, frames.pages(), anon_flags(prot));
        PageOwner::Anon.mapped(frames.pages().len() as u64);
        frames.published();
    })
}

extern "C" fn vm_map_anon(hint: u64, len: usize, prot: u32, flags: u32) -> u64 {
    if thread_is_rt() != 0 { return 0; }
    if prot & (PAL_PROT_WRITE | PAL_PROT_EXEC) == (PAL_PROT_WRITE | PAL_PROT_EXEC) { return 0; }
    map_mmap_region(hint, len, flags, |_| Some(Kind::Anon(prot)))
}

extern "C" fn vm_unmap(addr: u64, len: usize) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let Some((base, len)) = page_span(addr, len, MMAP_PAGE) else { return -EINVAL };
    if base != addr || !mutable_window(base, len) { return -EINVAL; }
    let mut regions = lock_regions();
    if !regions.reserve_edits(base, len, 0) { return -ENOMEM; }
    let mut removed = store_mmap::RemovedPins::default();
    ranges::tombstone(&mut regions, base, len, |kind| if let Kind::StoreFile { pin, .. } = kind { removed.record(pin); });
    store_mmap::gc_removed_pins(&regions, &removed);
    drain_dying(regions, base, len);
    0
}

extern "C" fn vm_mincore(addr: u64, len: u64, out: *mut u8, out_len: u64) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    mincore_chunks(addr, len, out, out_len, MMAP_PAGE, |base, bytes| {
        // Check coverage by region, not by page. Keep mappings stable through
        // the page-table walk and drop REGIONS before the faultable copy.
        let regions = lock_regions();
        let end = base + bytes.len() as u64 * MMAP_PAGE;
        let mut at = base;
        while at < end {
            let Some(r) = find(&regions, at) else { return Err(-ENOMEM) };
            if r.kind == Kind::Stack && at < r.base + STACK_GUARD { return Err(-ENOMEM); }
            at = r.base + r.len;
        }
        bytes.fill(0);
        board::vm::for_each_mapped_page(base, ((end - base) / Board::LEAF) as usize, |va, _| {
            bytes[((va - base) / MMAP_PAGE) as usize] = 1;
        });
        Ok(())
    }, copy_out)
}

extern "C" fn vm_protect(addr: u64, len: usize, prot: u32) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let wx = prot & (PAL_PROT_WRITE | PAL_PROT_EXEC) == (PAL_PROT_WRITE | PAL_PROT_EXEC);
    if (VA_JIT_RX_BASE..VA_JIT_RW_BASE).contains(&addr) {
        if addr % Board::LEAF != 0 { return -EINVAL; }
        let Some((base, len)) = page_span(addr, len, Board::LEAF) else { return -EINVAL };
        if base.checked_add(len).is_none_or(|end| end > VA_JIT_RW_BASE) { return -EINVAL; }
        let mut regions = lock_regions();
        return match find(&regions, base).map(|r| r.kind) {
            Some(Kind::Code { .. }) => {
                drop(regions);
                if prot & PAL_PROT_WRITE != 0 { return -EINVAL; }
                let view = if prot & PAL_PROT_EXEC != 0 { 2 } else { u8::from(prot & PAL_PROT_READ != 0) };
                wx_protect_rx(addr, len as usize, view)
            }
            Some(Kind::UnitData { .. }) => {
                // Unit data shares the JIT unit VA window with code, but is never executable.
                if prot & PAL_PROT_EXEC != 0 { return -EINVAL; }
                let mut at = base;
                while at < base + len {
                    match find(&regions, at) {
                        Some(r) if matches!(r.kind, Kind::UnitData { .. }) => at = r.base + r.len,
                        _ => return -EINVAL,
                    }
                }
                if !regions.reserve_edits(base, len, 0) { return -ENOMEM; }
                let data_prot = prot & (PAL_PROT_READ | PAL_PROT_WRITE);
                let res = board::vm::protect_range_batched(base, len, anon_flags(data_prot), true, |pa| mm_heap::free_frames(pa, 0));
                if let Err(e) = res { return -errno(e); }
                let Ok(()) = regions.change(base, len, |_, _, kind| -> Result<(), Infallible> {
                    if let Kind::UnitData { prot: current, .. } = kind { *current = data_prot; }
                    Ok(())
                });
                regions.coalesce(base, base + len);
                0
            }
            _ => -EINVAL,
        };
    }
    let Some((base, len)) = page_span(addr, len, MMAP_PAGE) else { return -EINVAL };
    if base != addr || !mutable_window(base, len) { return -EINVAL; }
    let mut regions = lock_regions();
    let mut at = base;
    let mut has_store = false;
    while at < base + len {
        let Some(r) = find(&regions, at) else { return -EINVAL };
        match r.kind {
            Kind::Anon(_) => {}
            Kind::StoreFile { .. } => has_store = true,
            _ => return -EINVAL,
        }
        at = r.base + r.len;
    }
    if has_store && prot & (PAL_PROT_WRITE | PAL_PROT_EXEC) != 0 { return -EACCES; }
    if wx { return -EINVAL; }
    if !regions.reserve_edits(base, len, 0) { return -ENOMEM; }
    let done = regions.change(base, len, |base, len, kind| -> Result<(), HalError> {
        let retain = matches!(kind, Kind::Anon(_));
        if !retain && anon_flags(prot).is_none() {
            kind.owner().freed(Board::release_mmap_pages(base, len));
        } else {
            Board::protect_mmap_pages(base, len, anon_flags(prot), retain)?;
        }
        match kind {
            Kind::Anon(current) | Kind::StoreFile { prot: current, .. } => *current = prot,
            _ => unreachable!(),
        }
        Ok(())
    });
    regions.coalesce(base, base + len);
    done.map_or_else(|e| -errno(e), |()| 0)
}

extern "C" fn vm_reserve_arena_4g() -> u64 {
    if thread_is_rt() != 0 { return 0; }
    let mut regions = lock_regions();
    if regions.try_reserve(1).is_err() { return 0; }
    // A 4 GiB arena, demand-paged read+write, at an 8 GiB stride: guards on both sides. A fixed
    // mapping may lie in this window (`mutable_window`): an arena goes past it, guards and all.
    // REGIONS serializes the cursor.
    let from = NEXT_ARENA.load(Ordering::Relaxed);
    let guard = SFI_ARENA_STRIDE - SFI_ARENA_SIZE;
    let Some(base) = ranges::free_slot(&regions, VA_SFI_BASE..VA_DOM_STATIC_BASE, from, SFI_ARENA_STRIDE, guard) else { return 0 };
    NEXT_ARENA.store(base + SFI_ARENA_STRIDE, Ordering::Relaxed);
    regions.push(Region { base, len: SFI_ARENA_SIZE, kind: Kind::Anon(PAL_PROT_READ | PAL_PROT_WRITE) });
    base
}

// --- the heap ----------------------------------------------------------------------------------------

// Use the same precommitted 64-page HardRt slab budget as the x86 PAL. RT
// allocations and cross-core frees never grow it or enter the ordinary heap.
use makepad_os_core::{hal::VirtAddr, slab::{class_for, PoolKind, RemoteFreeStacks, SlabPageSource, SlabPool, SLAB_CLASS_COUNT}};
const RT_POOL_ORDER: usize = 6;
const RT_POOL_BYTES: usize = (PAGE as usize) << RT_POOL_ORDER;
static RT_POOL: RankedIrqSpinLock<SlabPool<4096>, super::Arm64, { rank::SLAB_POOL }, { LOCK_FLAG_NO_ALLOC | LOCK_FLAG_RT_SAFE }> =
    RankedIrqSpinLock::new(SlabPool::new(PoolKind::HardRt, 0));
static RT_REMOTE_FREE: RemoteFreeStacks = RemoteFreeStacks::new();
static RT_POOL_BASE: AtomicU64 = AtomicU64::new(0);

struct FixedPages;
impl SlabPageSource for FixedPages {
    fn alloc_slab_page(&mut self) -> Option<VirtAddr> { None }
    fn free_slab_page(&mut self, _: VirtAddr) {}
}

pub(super) fn rt_slab_capacity() -> usize {
    if RT_POOL_BASE.load(Ordering::Acquire) != 0 { RT_POOL_BYTES } else { 0 }
}

// Keep allocation identities outside the caller's memory. An invalid layout,
// interior pointer or second free must never reach the kernel allocator.
// Claim a record by unlinking it. Reallocation can then run without any
// lock and republish the same record even if the heap is exhausted.
struct HeapBlock {
    addr: usize,
    layout: Layout,
    next: Option<Box<HeapBlock>>,
}

type HeapBucket = KMutex<Option<Box<HeapBlock>>, { rank::KMUTEX_DMA }>;

impl HeapBlock {
    fn bucket(addr: usize) -> &'static HeapBucket {
        // Multiplicative hashing spreads both page-aligned and slab allocations.
        // Chains grow with the number of live blocks, without a capacity limit.
        const BITS: u32 = 12;
        static BUCKETS: [HeapBucket; 1 << BITS] = [const { KMutex::new(None) }; 1 << BITS];
        &BUCKETS[addr.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (usize::BITS - BITS)]
    }

    fn publish(mut self: Box<Self>) {
        let mut bucket = Self::bucket(self.addr).lock();
        self.next = bucket.take();
        *bucket = Some(self);
    }

    fn claim(addr: usize, layout: Layout) -> Option<Box<Self>> {
        let mut bucket = Self::bucket(addr).lock();
        let mut link = &mut *bucket;
        while link.as_ref()?.addr != addr {
            link = &mut link.as_mut()?.next;
        }
        if link.as_ref()?.layout != layout { return None; }
        let mut block = link.take()?;
        *link = block.next.take();
        Some(block)
    }
}

const RT_STRIDE: usize = makepad_os_core::slab::SLAB_CLASSES[0];
static RT_LAYOUTS: [AtomicU16; RT_POOL_BYTES / RT_STRIDE] = [const { AtomicU16::new(0) }; RT_POOL_BYTES / RT_STRIDE];

fn rt_slot(ptr: *mut u8) -> Option<&'static AtomicU16> {
    let base = RT_POOL_BASE.load(Ordering::Acquire);
    let offset = (ptr as u64).wrapping_sub(base) as usize;
    if base == 0 || offset % RT_STRIDE != 0 { return None; }
    RT_LAYOUTS.get(offset / RT_STRIDE)
}

// A live RT slot holds 1..=2048 bytes with log2(alignment) <= 11.
const _: () = assert!(makepad_os_core::slab::SLAB_MAX_SIZE <= 2048);
fn rt_layout(l: Layout) -> u16 {
    (l.size() as u16) | ((l.align().trailing_zeros() as u16) << 12)
}

fn layout(size: usize, align: usize) -> Option<Layout> {
    Layout::from_size_align(size.max(1), align.max(1)).ok()
}

extern "C" fn heap_alloc(size: usize, align: usize) -> *mut u8 {
    let Some(l) = layout(size, align) else { return ptr::null_mut() };
    if thread_is_rt() == 0 {
        let Ok(mut block) = mm_heap::try_box(HeapBlock { addr: 0, layout: l, next: None }) else {
            return ptr::null_mut();
        };
        // SAFETY: l is nonzero and the returned block is recorded before publication.
        let ptr = unsafe { alloc_zeroed(mm_heap::guest_layout(l)) };
        if !ptr.is_null() {
            block.addr = ptr as usize;
            block.publish();
        }
        return ptr;
    }
    let Some(class) = class_for(l.size(), l.align()) else { return ptr::null_mut() };
    let list = RT_REMOTE_FREE.drain_all(class);
    let slot = if list.is_null() {
        let core = super::core_index() as u16;
        let mut pool = RT_POOL.lock();
        let mut slot = pool.alloc_slot(class, &mut FixedPages, core);
        if matches!(slot, Err(HalError::OutOfMemory)) {
            for class in 0..SLAB_CLASS_COUNT {
                unsafe { RemoteFreeStacks::for_each_drained(RT_REMOTE_FREE.drain_all(class), |p| pool.free_slot(p as usize, &mut FixedPages)) };
            }
            slot = pool.alloc_slot(class, &mut FixedPages, core);
        }
        let Ok(slot) = slot else { return ptr::null_mut() };
        slot as *mut u8
    } else {
        let tail = unsafe { list.cast::<*mut u8>().read() };
        if !tail.is_null() {
            let mut pool = RT_POOL.lock();
            unsafe { RemoteFreeStacks::for_each_drained(tail, |p| pool.free_slot(p as usize, &mut FixedPages)) };
        }
        list
    };
    let Some(record) = rt_slot(slot) else { return ptr::null_mut() };
    // SAFETY: this live slot holds at least the class size.
    unsafe { ptr::write_bytes(slot, 0, l.size()) };
    record.store(rt_layout(l), Ordering::Release);
    slot
}

fn release_rt_slot(ptr: *mut u8, class: usize) {
    // SAFETY: the matching layout was atomically claimed and cleared by the caller.
    if thread_is_rt() == 0 {
        unsafe { RT_REMOTE_FREE.push(class, ptr) };
    } else {
        unsafe { RT_POOL.lock().free_slot(ptr as usize, &mut FixedPages) };
    }
}

extern "C" fn heap_dealloc(ptr: *mut u8, size: usize, align: usize) {
    let Some(l) = layout(size, align) else { return };
    if let Some(slot) = rt_slot(ptr) {
        let Some(class) = class_for(l.size(), l.align()) else { return };
        if slot.compare_exchange(rt_layout(l), 0, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            release_rt_slot(ptr, class);
        }
        return;
    }
    if ptr.is_null() || thread_is_rt() != 0 { return; }
    if HeapBlock::claim(ptr as usize, l).is_none() { return; }
    // SAFETY: unique live block with matching layout, removed above.
    unsafe { dealloc(ptr, mm_heap::guest_layout(l)) }
}

extern "C" fn heap_realloc(ptr: *mut u8, old_size: usize, align: usize, new_size: usize) -> *mut u8 {
    if ptr.is_null() { return heap_alloc(new_size, align); }
    let Some(old) = layout(old_size, align) else { return ptr::null_mut() };
    let Some(new) = layout(new_size, align) else { return ptr::null_mut() };
    if let Some(slot) = rt_slot(ptr) {
        let Some(class) = class_for(old.size(), old.align()) else { return ptr::null_mut() };
        if slot.compare_exchange(rt_layout(old), 0, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return ptr::null_mut();
        }
        let next = heap_alloc(new_size, align);
        if next.is_null() {
            slot.store(rt_layout(old), Ordering::Release);
        } else {
            // SAFETY: the old slot is claimed until release, distinct from next.
            unsafe { ptr::copy_nonoverlapping(ptr, next, old_size.min(new_size)) };
            release_rt_slot(ptr, class);
        }
        return next;
    }
    if thread_is_rt() != 0 { return ptr::null_mut(); }
    let Some(mut block) = HeapBlock::claim(ptr as usize, old) else { return ptr::null_mut() };
    let from = mm_heap::guest_layout(old);
    let to = mm_heap::guest_layout(new);
    // SAFETY: the record pins this allocation. Crossing the reserved stack
    // layout may change alignment, which realloc alone cannot do.
    let next = unsafe {
        if from.align() == to.align() {
            realloc(ptr, from, to.size())
        } else {
            let next = alloc_zeroed(to);
            if !next.is_null() {
                ptr::copy_nonoverlapping(ptr, next, old.size().min(new.size()));
                dealloc(ptr, from);
            }
            next
        }
    };
    if !next.is_null() {
        block.addr = next as usize;
        block.layout = new;
    }
    block.publish();
    next
}

// --- threads and clocks ---------------------------------------------------------------------------

pub(super) static IMAGE_TLS: KMutex<ElfTlsInfo, { rank::KMUTEX_DMA }> = KMutex::new(ElfTlsInfo::NONE);
// The guest's futex entries guard every user-word read; kernel callers use `sched_arm64::futex_*`.
use sched_arm64::{futex_wait_user as futex_wait, futex_wake_user as futex_wake, rt_kick_watchdog, rt_thread_join, rt_thread_stop,
    thread_cpu_ns, thread_current, thread_current_cpu, thread_is_rt, thread_join, thread_kick, thread_set_sched, yield_now as thread_yield};

// Scheduler name storage is 32 bytes. Never let a scheduler copy touch a
// guest address while holding SCHED.
const NAME_BYTES: usize = 32;
extern "C" fn thread_set_name(p: *const u8, len: usize) {
    if p.is_null() { return; }
    let mut name = [0; NAME_BYTES];
    let n = name.len().min(len);
    if copy_in(&mut name[..n], p).is_ok() {
        sched_arm64::thread_set_name(name.as_ptr(), n);
        usb::thread_named(thread_current(), &name[..n]);
    }
}

extern "C" fn thread_get_name(id: u64, out: *mut u8, cap: usize) -> usize {
    let mut name = [0; NAME_BYTES];
    let n = sched_arm64::thread_get_name(id, name.as_mut_ptr(), name.len());
    if !out.is_null() && copy_out(out, &name[..cap.min(n).min(name.len())]).is_err() { return 0; }
    n
}

fn guest_entry(pc: u64) -> bool {
    if pc % 4 != 0 { return false; }
    match find(&lock_regions(), pc).map(|r| r.kind) {
        Some(Kind::Image(prot) | Kind::Lz4Image { prot, .. } | Kind::Anon(prot)) => prot & PAL_PROT_EXEC != 0,
        Some(Kind::Code { prot: 2, .. }) => true,
        _ => false,
    }
}

extern "C" fn thread_spawn(entry: extern "C" fn(*mut u8), arg: *mut u8, stack: usize, detached: u32) -> u64 {
    if thread_is_rt() != 0 || !guest_entry(entry as usize as u64) { return 0; }
    let tls = *IMAGE_TLS.lock();
    sched_arm64::spawn_jit_thread(entry, arg, stack, detached != 0, &tls).unwrap_or(0)
}

extern "C" fn thread_detach(id: u64) -> i32 {
    // Detaching a finished thread can free the stack and ordinary heap.
    if thread_is_rt() != 0 { return -EPERM; }
    sched_arm64::thread_detach(id)
}

extern "C" fn monotonic_ns() -> u64 {
    timer::monotonic_ns()
}

fn mix_rndr(rng: &mut FastKeyErasureRng) -> bool {
    let isar0: u64;
    // SAFETY: EL1 can read the instruction set attributes. The IRQ guard keeps us on this CPU.
    unsafe { core::arch::asm!("mrs {}, ID_AA64ISAR0_EL1", out(reg) isar0, options(nomem, nostack, preserves_flags)) };
    if isar0 >> 60 == 0 { return false; }
    rng.mix_hardware_seed(b"arm64:rndr", || {
        for _ in 0..16 {
            let (word, valid): (u64, u64);
            // SAFETY: FEAT_RNG is present. If RNDRRS sets Z, try RNDR. Both report success with Z clear.
            unsafe {
                core::arch::asm!(
                    "mrs {word}, S3_3_C2_C4_1",
                    "b.ne 2f",
                    "mrs {word}, S3_3_C2_C4_0",
                    "2: cset {valid}, ne",
                    word = out(reg) word, valid = out(reg) valid, options(nomem, nostack)
                );
            }
            if valid != 0 { return Some(word); }
        }
        None
    })
}

fn reseed(rng: &mut FastKeyErasureRng) {
    rng.mix_seed(b"arm64:cntvct", &timer::counter().to_le_bytes(), 0);
    let hw = mix_rndr(rng);
    #[cfg(not(feature = "board-apple"))]
    let hw = hw || rng.mix_hardware_seed(b"arm64:smccc_trng", psci::smccc_trng_word);
    if !hw {
        Board::hw_trng_seed(rng);
    }
    if rng.is_cryptographic() {
        BOOT_FLAGS.fetch_or(BOOT_FLAG_HW_CSPRNG, Ordering::Release);
    }
}

extern "C" fn getrandom(dst: *mut u8, len: usize) -> usize {
    if len != 0 && !guest_range_ok(dst as usize, len) { return 0; }
    crate::entropy::fill(len, reseed, |off, bytes| {
        // SAFETY: the caller owns the destination range, and we hold no locks.
        unsafe { try_copy_to_guest(dst as usize + off, bytes) }
    })
}
extern "C" fn sample_drain(_tid: u64, _out: *mut [u64; 2], _cap: usize) -> usize {
    0
}

// --- faults, console, exit ------------------------------------------------------------------------------

static FAULT_HOOK: AtomicUsize = AtomicUsize::new(0);

extern "C" fn install_fault_hook(cb: PalFaultHandler) {
    if guest_entry(cb as usize as u64) { FAULT_HOOK.store(cb as usize, Ordering::Release); }
}

extern "C" fn console_write(ptr: *const u8, len: usize) {
    if ptr.is_null() || len == 0 || (ptr as usize).checked_add(len).is_none() { return; }
    let mut buf = [0; 256];
    let mut off = 0;
    while off < len {
        let n = (len - off).min(buf.len());
        if unsafe { try_copy_from_guest(&mut buf[..n], ptr as usize + off) }.is_err() { break; }
        let mut emit = n;
        if off + n < len {
            if let Err(e) = core::str::from_utf8(&buf[..n]) {
                if e.error_len().is_none() && e.valid_up_to() != 0 { emit = e.valid_up_to(); }
            }
        }
        uart8250::write_bytes(&buf[..emit]);
        off += emit;
    }
}

/// Log the resident image exit and park its thread while keeping core 0's Ethernet OTA,
/// console, and kernel hotload responder alive on physical hardware.
extern "C" fn kernel_exit(code: i32) -> ! {
    if thread_is_rt() != 0 {
        let _ = <super::Arm64 as makepad_os_core::hal::Arch>::disable_irqs();
        sched_arm64::stop_faulted_rt();
    }
    APP_UNHEALTHY.store(true, Ordering::Release);
    discard_stage_streams();
    static PARKED: AtomicU32 = AtomicU32::new(0);
    kprintln!("[pal] the image exited with {} (keeping MakepadOS OTA + hotload live)", code);
    loop {
        sched_arm64::futex_wait(PARKED.as_ptr(), 0, -1);
    }
}

/// Phase A of a synchronous translation fault. IRQs and FIQs are masked on entry.
pub(super) fn demand_page(frame: &TrapFrame) -> PageIn {
    let ec = frame.esr >> 26;
    let iss = frame.esr & 0x1FF_FFFF;
    let is_abort = matches!(ec, 0x20 | 0x21 | 0x24 | 0x25);
    if is_abort && frame.far >> 48 == 0 {
        let dfsc = iss & 0x3F;
        let translation = matches!(dfsc, 0x04..=0x07);
        let write = matches!(ec, 0x24 | 0x25) && iss & (1 << 6) != 0;
        let exec = matches!(ec, 0x20 | 0x21);
        if translation {
            #[cfg(feature = "board-apple")]
            let mut retry = makepad_os_core::reclaim::Retry::new();
            loop {
                let step = page_in_step(frame.far, write, exec, Some(frame));
                let PageIn::Unbacked(error) = &step else { return step };
                // `REGIONS` was dropped with the step.
                #[cfg(feature = "board-apple")]
                if *error == HalError::OutOfMemory {
                    let _irq = store_mmap::unmask_if_sleepable(frame);
                    if super::reclaim::on_oom(&mut retry) { continue; }
                }
                report_unbacked(frame.far, *error);
                return step;
            }
        }
        // Only reclaim and its sampler clear the flag, on pages that stay mapped. Permission is
        // checked when the access runs again.
        #[cfg(feature = "board-apple")]
        if matches!(dfsc, 0x09..=0x0B) {
            super::reclaim::accessed(frame.far);
            return PageIn::Mapped;
        }
    }
    PageIn::NotMapped
}

pub(super) fn redirect_to_hook(frame: &mut TrapFrame, kind: u64) -> bool {
    let vector = match frame.esr >> 26 {
        0x20 | 0x21 | 0x24 | 0x25 => FAULT_VEC_PAGE_FAULT,
        0x3C => FAULT_VEC_BREAKPOINT,
        0x00 => FAULT_VEC_INVALID_OPCODE,
        0x2C => FAULT_VEC_SIMD,
        _ => FAULT_VEC_GENERAL_PROTECTION,
    };
    redirect_to_fault_hook(frame, vector, kind)
}

pub fn deliver_kick(frame: &mut TrapFrame) {
    let _ = redirect_to_fault_hook(frame, FAULT_VEC_KICK, 0);
}

/// Sends a guest thread to its fault hook instead of calling it here, on `SP_EL1` with IRQs
/// masked: saves the interrupted context as a `SavedFaultFrame` on the thread's guest fault
/// stack and rewrites `frame` so the `eret` enters `mkp_arm64_fault_trampoline` there, in thread mode
/// with IRQs and FIQs enabled. `false`: no hook, not guest code, or no room on that stack.
pub fn redirect_to_fault_hook(frame: &mut TrapFrame, vector: u64, kind: u64) -> bool {
    let hook = FAULT_HOOK.load(Ordering::Acquire);
    // Guest code only: the lower half, in EL1t or VHE EL2t (SP_EL0).
    if hook == 0 || frame.elr >> 48 != 0 || !super::context::is_kernel_thread_mode(frame.spsr) { return false; }
    let Some((fault_lo, fault_hi)) = sched_arm64::current_fault_stack() else { return false };
    // A handler that overflowed into the fault stack's guard: starting again at the top would
    // overwrite the frames of the hooks still running.
    if frame.sp_el0 >= fault_lo.saturating_sub(STACK_GUARD) && frame.sp_el0 <= fault_lo {
        return false;
    }
    // A fault inside a running hook nests below its frame.
    let from = if frame.sp_el0 > fault_lo && frame.sp_el0 <= fault_hi { frame.sp_el0 } else { fault_hi };
    let Some(target) = from.checked_sub(SAVED_FAULT_FRAME_SIZE as u64) else { return false };
    let target = target & !15;
    if target < fault_lo + FAULT_STACK_HEADROOM { return false; }
    let saved = SavedFaultFrame {
        trap: *frame,
        ctx: FaultContext { vector, error_code: frame.esr, cr2: frame.far, rip: frame.elr, rsp: frame.sp_el0, rbp: frame.x[29], rdi: frame.x[0], rsi: frame.x[1], lr: frame.x[30] },
        hook: hook as u64,
        kind,
    };
    // SAFETY: `target` is 16-byte aligned inside the current thread's pre-committed fault
    // stack, which only this thread uses, below every frame a running hook still needs.
    unsafe { (target as *mut SavedFaultFrame).write(saved) };
    frame.x[0] = target;
    frame.sp_el0 = target;
    frame.elr = vectors::fault_trampoline_pc();
    // Preserve the interrupted thread mode, enable scheduler interrupts (FIQ-only on page-16k), clear IL and SS.
    frame.spsr = super::Arm64::spsr_enable_irqs(frame.spsr) & !((1 << 20) | (1 << 21));
    true
}

// --- the store ---------------------------------------------------------------------------------------

pub(super) fn staging(len: usize) -> Result<Vec<u8>, HalError> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).map_err(|_| HalError::OutOfMemory)?;
    buf.resize(len, 0);
    Ok(buf)
}

/// A bounce buffer for `len` bytes of store I/O, in whole blocks: up to `BULK_IO_CHUNK`, less
/// when memory is short.
pub(super) fn bulk_buffer(len: usize) -> Result<Vec<u8>, HalError> {
    let mut size = len.min(BULK_IO_CHUNK).next_multiple_of(STORE_BLOCK_SIZE);
    loop {
        match staging(size) {
            Err(_) if size > STORE_BLOCK_SIZE => size = (size / 2).next_multiple_of(STORE_BLOCK_SIZE),
            r => return r,
        }
    }
}

fn copy_store_result(result: Result<(usize, Vec<u8>), HalError>, out: *mut u8) -> i64 {
    match result {
        Err(e) => -i64::from(errno(e)),
        Ok((need, buf)) => {
            if !buf.is_empty() {
                if let Err(e) = unsafe { try_copy_to_guest(out as usize, &buf) } { return i64::from(e); }
            }
            need as i64
        }
    }
}

extern "C" fn store_get(key: *const u8, key_len: usize, out: *mut u8, cap: usize) -> i64 {
    if thread_is_rt() != 0 { return -i64::from(EPERM); }
    boot_prof::measure_read(if cap == 0 { PalOp::GetStat } else { PalOp::GetData }, cap, || store_get_inner(key, key_len, out, cap))
}

/// The largest value `store_get` reads under `STORE`: the block cache keeps transfers up to this
/// size, so a repeat costs a copy.
#[cfg(feature = "board-apple")]
const LOCKED_GET_MAX: usize = makepad_os_core::block_cache::CACHE_INSERT_MAX_BYTES;
#[cfg(not(feature = "board-apple"))]
const LOCKED_GET_MAX: usize = usize::MAX;

/// Reads one version of a value: pinned, so neither a guest copy that faults nor another replace
/// disturbs it, and `STORE` is free between and, on a shared device, during its chunks.
fn get_pinned(key: &[u8], out: *mut u8, cap: usize) -> i64 {
    let meta = match store_mmap::open_snapshot(key) {
        Ok(meta) => meta,
        Err(e) => return -i64::from(errno(e)),
    };
    let n = if meta.byte_len > cap as u64 { meta.byte_len as i64 }
        else { store_mmap::read_pinned(meta.handle, 0, out, meta.byte_len as usize) };
    store_kv_close(meta.handle);
    n
}

fn store_get_inner(key: *const u8, key_len: usize, out: *mut u8, cap: usize) -> i64 {
    if key_len == 0 || key_len > STORE_MAX_KEY_LEN { return -i64::from(ENOENT); }
    let mut key_buf = [0; STORE_MAX_KEY_LEN];
    let key_buf = &mut key_buf[..key_len];
    if let Err(e) = unsafe { try_copy_from_guest(key_buf, key as usize) } { return i64::from(e); }
    if cap == 0 {
        return with_store(|s| s.open_kv_read(key_buf))
            .map_or_else(|e| -i64::from(errno(e)), |cur| cur.len() as i64);
    }
    let Ok(mut bounce) = staging(cap.min(EXT_IO_CHUNK).min(LOCKED_GET_MAX).next_multiple_of(STORE_BLOCK_SIZE)) else {
        return -i64::from(ENOMEM);
    };
    enum Step {
        Copy { off: usize, n: usize, need: usize },
        RestartChanged,
        RestartCrc,
        Pinned,
        Return(i64),
    }

    // A final Data chunk has already passed CRC validation. It needs no Done probe.
    let mut cursor = None;
    let mut restarts = 0u8;
    let mut retried_crc = false;
    let copy_out = |off: usize, bytes: &[u8]| unsafe { try_copy_to_guest(out as usize + off, bytes) };
    loop {
        let step = with_store(|s| {
            let cur = match &mut cursor {
                Some(cur) => cur,
                None => {
                    let cur = s.open_kv_read(key_buf)?;
                    let need = cur.len();
                    if need == 0 || need > cap { return Ok(Step::Return(need as i64)); }
                    if !guest_range_ok(out as usize, need) { return Ok(Step::Return(-i64::from(EFAULT))); }
                    if need > LOCKED_GET_MAX { return Ok(Step::Pinned); }
                    cursor.insert(cur)
                }
            };
            let need = cur.len();
            match s.read_kv_chunk(cur, &mut bounce) {
                Err(HalError::Corrupt) if !retried_crc && super::boot_store::recover_store_corrupt(s)? => {
                    retried_crc = true;
                    kprintln!("[store] CRC mismatch: retrying from SD with a fresh index");
                    Ok(Step::RestartCrc)
                }
                Err(HalError::Corrupt) => {
                    kprintln!("[store] get {:?}: payload CRC mismatch", core::str::from_utf8(key_buf).unwrap_or("?"));
                    Err(HalError::Corrupt)
                }
                Err(e) => Err(e),
                Ok(KvChunk::Data { off, n }) => Ok(Step::Copy { off, n, need }),
                Ok(KvChunk::Done) => Ok(Step::Return(need as i64)),
                Ok(KvChunk::Changed) => Ok(Step::RestartChanged),
            }
        });
        match step {
            Ok(Step::Copy { off, n, need }) => {
                if let Err(e) = copy_out(off, &bounce[..n]) { return i64::from(e); }
                if off + n == need { return need as i64; }
            }
            Ok(Step::RestartChanged) => {
                cursor = None;
                restarts += 1;
                if restarts == 3 {
                    // Pin the fourth generation: a replace can no longer race it.
                    drop(bounce);
                    return get_pinned(key_buf, out, cap);
                }
            }
            Ok(Step::Pinned) => {
                drop(bounce);
                return get_pinned(key_buf, out, cap);
            }
            Ok(Step::RestartCrc) => {
                cursor = None;
            }
            Ok(Step::Return(rc)) => return rc,
            Err(e) => return -i64::from(errno(e)),
        }
    }
}

extern "C" fn store_put(key: *const u8, key_len: usize, data: *const u8, data_len: usize) -> i32 {
    store_put_ident(key, key_len, data, data_len, ptr::null_mut())
}

extern "C" fn store_put_ident(key: *const u8, key_len: usize, data: *const u8, data_len: usize, out: *mut u64) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    boot_prof::measure_status(PalOp::Put, data_len, || store_put_inner(key, key_len, data, data_len, out))
}

/// A program changes the device's OTA key: only to one that works, at once and for later boots.
fn put_ota_key(data: *const u8, len: usize) -> Result<u64, i32> {
    let mut file = [0; OTA_KEY_FILE_MAX];
    let file = file.get_mut(..len).ok_or(-EINVAL)?;
    unsafe { try_copy_from_guest(file, data as usize) }?;
    let key = core::str::from_utf8(file).ok().and_then(canonicalize_ota_key_text).ok_or(-EINVAL)?;
    Board::put_ota_key(file, &key)
}

fn store_put_inner(key: *const u8, key_len: usize, data: *const u8, data_len: usize, out: *mut u64) -> i32 {
    // Fault in the result while the caller can still page it in, before committing.
    if !out.is_null() {
        let mut original = [0; size_of::<u64>()];
        if let Err(e) = unsafe { try_copy_from_guest(&mut original, out as usize) } { return e; }
        if let Err(e) = unsafe { try_copy_to_guest(out as usize, &original) } { return e; }
    }
    if key_len == 0 || key_len > STORE_MAX_KEY_LEN { return -EINVAL; }
    let mut key_buf = [0; STORE_MAX_KEY_LEN];
    let key_buf = &mut key_buf[..key_len];
    if let Err(e) = unsafe { try_copy_from_guest(key_buf, key as usize) } { return e; }
    if super::update::reserved_key(key_buf) { return -EINVAL; }
    if data_len > u32::MAX as usize { return -EINVAL; }
    if data_len != 0 && !guest_range_ok(data as usize, data_len) { return -EFAULT; }
    if key_buf == OTA_KEY_PATHS[0] {
        return match put_ota_key(data, data_len) {
            Ok(ident) => if out.is_null() { 0 } else { write_guest(out, ident) },
            Err(e) => e,
        };
    }
    // Copy before taking STORE: the source itself can be a store-backed
    // mapping. Use separate chunks so a large put needs no contiguous block.
    let mut chunks = Vec::new();
    if chunks.try_reserve_exact(data_len.div_ceil(EXT_IO_CHUNK)).is_err() { return -ENOMEM; }
    for off in (0..data_len).step_by(EXT_IO_CHUNK) {
        let n = (data_len - off).min(EXT_IO_CHUNK);
        let chunk = match guest_buffer(data.wrapping_add(off), n, true) { Ok(c) => c, Err(e) => return e };
        chunks.push(chunk);
    }
    let Ok(mut bounce) = staging(if chunks.len() > 1 { EXT_IO_CHUNK } else { 0 }) else { return -ENOMEM };
    let mut allocation = None;
    let result = with_store(|s| {
        let protected = pool_holds().lock().protects(key_buf);
        let exists = protected && s.stat_kv(key_buf)?.is_some();
        let allowed = pool_holds().lock().check_put(key_buf, exists);
        if let Err(e) = allowed { return Ok(Err(e)); }
        let result = match chunks.as_slice() {
            [] => s.put_kv_ident(key_buf, &[]),
            [only] => s.put_kv_ident(key_buf, only),
            _ => s.put_kv_stream_ident(key_buf, data_len, &mut bounce, |off, buf| {
                buf.copy_from_slice(&chunks[off / EXT_IO_CHUNK]);
                Ok(())
            }),
        };
        if let Err(HalError::NoSpace) = result { allocation = s.allocation_failure(); }
        result.map(Ok)
    });
    let ident = match result {
        Ok(Ok(ident)) => ident,
        Ok(Err(e)) => return e,
        Err(e) => {
            kprintln!("[store] put {:?} ({} bytes) failed: {:?}", core::str::from_utf8(key_buf).unwrap_or("?"), data_len, e);
            if let Some(a) = allocation {
                kprintln!("[store] blocks requested={} free={} pin_conflict={} largest_run={} pinned_free={}",
                    a.requested_blocks, a.free_blocks, a.pin_conflict, a.largest_run_blocks, a.pinned_free_blocks);
            }
            return -errno(e);
        }
    };
    if out.is_null() { 0 } else { write_guest(out, ident) }
}

extern "C" fn store_delete(key: *const u8, key_len: usize) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    boot_prof::measure_status(PalOp::Delete, 0, || store_delete_inner(key, key_len))
}

fn store_delete_inner(key: *const u8, key_len: usize) -> i32 {
    if key_len == 0 || key_len > STORE_MAX_KEY_LEN { return -EINVAL; }
    let mut key_buf = [0; STORE_MAX_KEY_LEN];
    let key_buf = &mut key_buf[..key_len];
    if let Err(e) = unsafe { try_copy_from_guest(key_buf, key as usize) } { return e; }
    if super::update::reserved_key(key_buf) { return -EINVAL; }
    let key_buf = &*key_buf;
    checked_status(with_store(|s| {
        let allowed = pool_holds().lock().check_delete(key_buf);
        if let Err(e) = allowed { return Ok(Err(e)); }
        s.delete_kv(key_buf).map(Ok)
    }))
}

extern "C" fn store_delete_prefix(prefix: *const u8, prefix_len: usize) -> i64 {
    if thread_is_rt() != 0 { return -i64::from(EPERM); }
    let mut name = [0; STORE_MAX_KEY_LEN];
    let prefix = match guest_key(prefix, prefix_len, &mut name) { Ok(prefix) => prefix, Err(e) => return i64::from(e) };
    let deleted = with_store(|s| {
        let allowed = pool_holds().lock().check_delete_prefix(prefix);
        if let Err(e) = allowed { return Ok(i64::from(e)); }
        s.delete_prefix(prefix).map(i64::from)
    });
    deleted.unwrap_or_else(|e| -i64::from(errno(e)))
}

// --- the code pool's Store protocol -------------------------------------------------------------

/// The status of a store step the code pool's rules may refuse first (`Ok(Err(-errno))`).
fn checked_status(result: Result<Result<(), i32>, HalError>) -> i32 {
    match result {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => e,
        Err(e) => -errno(e),
    }
}

/// A key of 1..=`STORE_MAX_KEY_LEN` bytes, copied from the caller.
fn guest_key(key: *const u8, key_len: usize, buf: &mut [u8; STORE_MAX_KEY_LEN]) -> Result<&[u8], i32> {
    if key_len == 0 || key_len > STORE_MAX_KEY_LEN { return Err(-EINVAL); }
    copy_in(&mut buf[..key_len], key)?;
    Ok(&buf[..key_len])
}

fn guest_selector(src: *const u8) -> Result<[u8; PAL_SELECTOR_LEN], i32> {
    let mut bytes = [0; PAL_SELECTOR_LEN];
    copy_in(&mut bytes, src)?;
    Ok(bytes)
}

/// Faults in a result record while the caller can still page it in, before committing.
fn probe_guest<T: PalValue>(out: *mut T) -> Result<(), i32> {
    let value = read_guest(out)?;
    copy_out(out, core::slice::from_ref(&value))
}

extern "C" fn store_compare_publish(key: *const u8, key_len: usize, expected: *const u8, candidate: *const u8, source_seq: u64, out: *mut StorePublishResult) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let mut name = [0; STORE_MAX_KEY_LEN];
    let key = match guest_key(key, key_len, &mut name) { Ok(key) => key, Err(e) => return e };
    let expected = match (!expected.is_null()).then(|| guest_selector(expected)).transpose() { Ok(bytes) => bytes, Err(e) => return e };
    let candidate = match guest_selector(candidate) { Ok(bytes) => bytes, Err(e) => return e };
    if !out.is_null() {
        if let Err(e) = probe_guest(out) { return e; }
    }
    let mut result = StorePublishResult::ZERO;
    let status = with_store(|s| {
        let named = pool_holds().lock().protect(key);
        if let Err(e) = named { return Ok(e); }
        result.source_seq = store_source_seq();
        let fence = store_source_fence(source_seq, result.source_seq, s.source_generation());
        let outcome = s.compare_put_selector(key, expected.as_ref().map(|b| b.as_slice()), fence, &candidate);
        Ok(publish_status(outcome, key, &mut result))
    }).unwrap_or_else(|e| -errno(e));
    result.store_seq = store_seq();
    if status >= 0 && !out.is_null() {
        if let Err(e) = copy_out(out, core::slice::from_ref(&result)) { return e; }
    }
    status
}

/// A conditional publish's `STORE_PUBLISH_*` status or negative errno. A write that began
/// fences the pool's collector.
fn publish_status(outcome: Result<PublishOutcome, PoolError>, key: &[u8], result: &mut StorePublishResult) -> i32 {
    match outcome {
        Ok(PublishOutcome::Committed { generation }) => {
            pool_holds().lock().published(key);
            result.generation = generation;
            STORE_PUBLISH_COMMITTED
        }
        Ok(PublishOutcome::Unchanged { observed }) => {
            if let Some(bytes) = observed.and_then(|selector| selector.encode().ok()) {
                result.observed = bytes;
                result.observed_len = PAL_SELECTOR_LEN as u32;
            }
            STORE_PUBLISH_MISMATCH
        }
        Ok(PublishOutcome::Unknown) => {
            pool_holds().lock().published(key);
            STORE_PUBLISH_INDETERMINATE
        }
        Err(PoolError::Wire(_)) => -EBADMSG,
        Err(PoolError::NoSpace) => -ENOSPC,
        Err(PoolError::ReadOnly) => -EROFS,
        Err(_) => -EIO,
    }
}

extern "C" fn store_hold(kind: u32, pool: *const u8, pool_len: usize, key: *const u8, key_len: usize, out: *mut StoreHold) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let mut pool_name = [0; STORE_MAX_KEY_LEN];
    let pool = match guest_key(pool, pool_len, &mut pool_name) { Ok(key) => key, Err(e) => return e };
    if let Err(e) = store_pool_namespace(pool) { return e; }
    let mut key_name = [0; STORE_MAX_KEY_LEN];
    let key = match key_len { 0 => &[][..], _ => match guest_key(key, key_len, &mut key_name) { Ok(key) => key, Err(e) => return e } };
    // The handle is the only way to release the hold.
    if let Err(e) = probe_guest(out) { return e; }
    let mut hold = StoreHold::ZERO;
    let taken = with_store(|s| {
        if matches!(kind, STORE_HOLD_LEASE | STORE_HOLD_COLLECT) {
            match s.stat_kv(pool)? {
                Some(rec) if rec.byte_len as usize == PAL_SELECTOR_LEN => {
                    s.get_kv(pool, &mut hold.selector)?;
                    if SelectorV2::decode(&hold.selector).is_err() { return Ok(Err(-EBADMSG)); }
                    hold.selector_len = PAL_SELECTOR_LEN as u32;
                }
                Some(_) => return Ok(Err(-EBADMSG)),
                None if kind == STORE_HOLD_LEASE => return Ok(Err(-ENOENT)),
                None => {}
            }
        }
        let bytes = if kind == STORE_HOLD_LEASE { &hold.selector[..] } else { key };
        let handle = pool_holds().lock().hold(kind, pool, bytes);
        Ok(handle)
    });
    hold.handle = match taken {
        Ok(Ok(handle)) => handle,
        Ok(Err(e)) => return e,
        Err(HalError::Corrupt) => return -EBADMSG,
        Err(e) => return -errno(e),
    };
    if let Err(e) = copy_out(out, core::slice::from_ref(&hold)) {
        let _ = pool_holds().lock().release(hold.handle);
        return e;
    }
    0
}

extern "C" fn store_release(handle: u64) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    pool_holds().lock().release(handle).err().unwrap_or(0)
}

extern "C" fn store_list_holds(pool: *const u8, pool_len: usize, out: *mut u8, cap: usize) -> i64 {
    if thread_is_rt() != 0 { return -i64::from(EPERM); }
    let mut pool_name = [0; STORE_MAX_KEY_LEN];
    let pool = match guest_key(pool, pool_len, &mut pool_name) { Ok(key) => key, Err(e) => return i64::from(e) };
    // Listed into a kernel buffer under the lock and copied out after it; a hold that came or
    // went between sizing and listing sizes again.
    let mut list = Vec::new();
    loop {
        let need = match pool_holds().lock().list(pool, &mut list) { Ok(n) => n, Err(e) => return i64::from(e) };
        if need == 0 || need > cap { return need as i64; }
        if need <= list.len() {
            return copy_out(out, &list[..need]).map_or_else(i64::from, |()| need as i64);
        }
        list = match staging(need) { Ok(v) => v, Err(e) => return -i64::from(errno(e)) };
    }
}

extern "C" fn store_collect_delete(handle: u64, key: *const u8, key_len: usize) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let mut name = [0; STORE_MAX_KEY_LEN];
    let key = match guest_key(key, key_len, &mut name) { Ok(key) => key, Err(e) => return e };
    checked_status(with_store(|s| {
        let allowed = pool_holds().lock().check_collect_delete(handle, key);
        if let Err(e) = allowed { return Ok(Err(e)); }
        s.delete_kv(key).map(Ok)
    }))
}

// --- streamed pool files (PAL v23) -------------------------------------------------------------

/// The open `store_stage_*` streams. Locked only to file a stream or take it out, never across
/// the store or a copy from the caller.
static STAGE: IrqSpinLock<StageTable, super::Arm64> = IrqSpinLock::new(StageTable::new());
/// The one reusable chunk buffer: a write takes it and puts it back, a concurrent write stages
/// through one of its own. Freed when the last stream ends.
static STAGE_BOUNCE: IrqSpinLock<Option<Vec<u8>>, super::Arm64> = IrqSpinLock::new(None);

extern "C" fn store_stage_open(key: *const u8, key_len: usize, total_len: u64, out_handle: *mut u64) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let mut name = [0; STORE_MAX_KEY_LEN];
    let key = match guest_key(key, key_len, &mut name) { Ok(key) => key, Err(e) => return e };
    if !key.starts_with(PAL_POOL_ROOT) || super::update::reserved_key(key) { return -EINVAL; }
    if let Err(e) = probe_guest(out_handle) { return e; }
    let opened = with_store(|s| {
        if !STAGE.lock().has_room() { return Ok(Err(-EAGAIN)); }
        if s.stat_kv(key)?.is_some() { return Ok(Err(-EEXIST)); }
        let allowed = pool_holds().lock().check_put(key, false);
        if let Err(e) = allowed { return Ok(Err(e)); }
        let stream = s.begin_kv_stream(key, total_len)?;
        let filed = STAGE.lock().insert(stream, store_mmap::mount_seq());
        Ok(filed.map_err(|(stream, e)| {
            s.abort_kv_stream(stream);
            e
        }))
    });
    let handle = match opened {
        Ok(Ok(handle)) => handle,
        Ok(Err(e)) => return e,
        Err(e) => return -errno(e),
    };
    let rc = write_guest(out_handle, handle);
    if rc != 0 { end_stream(handle); }
    rc
}

extern "C" fn store_stage_write(handle: u64, data: *const u8, len: usize) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    boot_prof::measure_status(PalOp::Put, len, || store_stage_write_inner(handle, data, len))
}

fn store_stage_write_inner(handle: u64, data: *const u8, len: usize) -> i32 {
    let (mut stream, mount) = match STAGE.lock().checkout(handle) { Ok(taken) => taken, Err(e) => return e };
    let wrote = stage_chunk(&mut stream, mount, data, len);
    let filed = match wrote {
        Ok(()) => STAGE.lock().checkin(handle, stream),
        Err(_) => {
            STAGE.lock().drop_busy(handle);
            Err(stream)
        }
    };
    if let Err(stream) = filed { discard_stream(stream, mount); }
    wrote.err().unwrap_or(0)
}

/// Copies `len` caller bytes into the bounce buffer, then writes them to the stream's blocks.
fn stage_chunk(stream: &mut KvStream, mount: u64, data: *const u8, len: usize) -> Result<(), i32> {
    if len > PAL_STAGE_CHUNK_MAX { return Err(-EINVAL); }
    if len != 0 && !guest_range_ok(data as usize, len) { return Err(-EFAULT); }
    let taken = STAGE_BOUNCE.lock().take();
    let mut bounce = match taken {
        Some(bounce) => bounce,
        None => staging(PAL_STAGE_CHUNK_MAX).map_err(|e| -errno(e))?,
    };
    // Copy before taking STORE: the source itself can be a store-backed mapping.
    // SAFETY: the range was checked above and only the fault-fixing copy reads it.
    let copied = unsafe { try_copy_from_guest(&mut bounce[..len], data as usize) };
    let wrote = copied.and_then(|()| match with_store(|s| {
        if mount != store_mmap::mount_seq() { return Ok(Err(-EBADF)); }
        s.write_kv_stream_chunk(stream, &bounce[..len]).map(Ok)
    }) {
        Ok(wrote) => wrote,
        Err(e) => Err(-errno(e)),
    });
    let spare = STAGE_BOUNCE.lock().replace(bounce);
    drop(spare);
    wrote
}

extern "C" fn store_stage_close(handle: u64, commit: u32, out_ident: *mut u64) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let taken = STAGE.lock().remove(handle);
    let (stream, mount) = match taken { Ok(taken) => taken, Err(e) => return e };
    let probed = if commit != 0 && !out_ident.is_null() { probe_guest(out_ident) } else { Ok(()) };
    let rc = if commit == 0 || probed.is_err() {
        discard_stream(stream, mount);
        probed.err().unwrap_or(0)
    } else {
        match with_store(|s| Ok(finish_stream(s, stream, mount))) {
            Ok(Ok(ident)) => if out_ident.is_null() { 0 } else { write_guest(out_ident, ident) },
            Ok(Err(e)) => e,
            Err(e) => -errno(e),
        }
    };
    free_idle_bounce();
    rc
}

/// Creates the stream's key in one commit, or discards it when the key appeared meanwhile or
/// the pool's rules now refuse it. The reservation ends either way.
fn finish_stream(s: &mut Store<'static, StoreDev>, stream: KvStream, mount: u64) -> Result<u64, i32> {
    if mount != store_mmap::mount_seq() { return Err(-EBADF); }
    let refused = match s.stat_kv(stream.key()) {
        Ok(Some(_)) => Some(-EEXIST),
        Ok(None) => pool_holds().lock().check_put(stream.key(), false).err(),
        Err(e) => Some(-errno(e)),
    };
    if let Some(e) = refused {
        s.abort_kv_stream(stream);
        return Err(e);
    }
    s.finish_kv_stream(stream).map_err(|e| -errno(e))
}

/// Ends a stream without creating its key. One from an earlier mount ended with that mount.
fn discard_stream(stream: KvStream, mount: u64) {
    let _ = with_store(|s| {
        if mount == store_mmap::mount_seq() { s.abort_kv_stream(stream); }
        Ok(())
    });
}

fn end_stream(handle: u64) {
    let taken = STAGE.lock().remove(handle);
    if let Ok((stream, mount)) = taken { discard_stream(stream, mount); }
    free_idle_bounce();
}

fn free_idle_bounce() {
    let idle = STAGE.lock().is_empty();
    let spare = if idle { STAGE_BOUNCE.lock().take() } else { None };
    drop(spare);
}

/// Discards every open stream when the image exits.
fn discard_stage_streams() {
    loop {
        let taken = STAGE.lock().take_any();
        let Some((stream, mount)) = taken else { break };
        discard_stream(stream, mount);
    }
    free_idle_bounce();
}

extern "C" fn store_list(prefix: *const u8, prefix_len: usize, out: *mut u8, cap: usize) -> i64 {
    if thread_is_rt() != 0 { return -i64::from(EPERM); }
    boot_prof::measure_read(PalOp::List, cap, || store_list_inner(prefix, prefix_len, out, cap))
}

fn store_list_inner(prefix: *const u8, prefix_len: usize, out: *mut u8, cap: usize) -> i64 {
    if prefix_len > STORE_MAX_KEY_LEN {
        if !guest_range_ok(prefix as usize, prefix_len) { return -i64::from(EFAULT); }
        return i64::from(status(with_store(|_| Ok(()))));
    }
    let mut buf = [0; STORE_MAX_KEY_LEN];
    let buf = &mut buf[..prefix_len];
    if let Err(e) = unsafe { try_copy_from_guest(buf, prefix as usize) } { return i64::from(e); }
    let result = with_store(|s| {
        let mut need = 0;
        s.for_each_kv(buf, |r| need += r.key().len() + 1)?;
        let mut staged = Vec::new();
        if need != 0 && need <= cap {
            staged.try_reserve_exact(need).map_err(|_| HalError::OutOfMemory)?;
            s.for_each_kv(buf, |r| { staged.extend_from_slice(r.key()); staged.push(0); })?;
        }
        Ok((need, staged))
    });
    copy_store_result(result, out)
}

/// A VM volume of 0 bytes is freed (`Store::alloc_or_free_extent`).
extern "C" fn store_alloc_ext(id: u64, bytes: u64, align_2m: u32, kind: u8, out_lba: *mut u64) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    if !out_lba.is_null() && !guest_range_ok(out_lba as usize, size_of::<u64>()) { return -EFAULT; }
    match with_store(|s| s.alloc_or_free_extent(id, bytes, align_2m != 0, kind)) {
        Err(e) => -errno(e),
        Ok(start) if !out_lba.is_null() => unsafe { try_copy_to_guest(out_lba as usize, &start.to_ne_bytes()) }.err().unwrap_or(0),
        Ok(_) => 0,
    }
}

fn extent_for_io(s: &mut Store<'_, StoreDev>, start: u64, len: usize) -> Result<(ExtentEntry, u64), HalError> {
    let e = s.extent_containing(start)?.ok_or(HalError::NotFound)?;
    let rel = start - e.start_block;
    if (len / STORE_BLOCK_SIZE) as u64 > e.block_count - rel { return Err(HalError::InvalidArg); }
    Ok((e, rel))
}

fn home_blocks() -> Result<u64, i32> {
    if thread_is_rt() != 0 { return Err(-EPERM); }
    read_home(|dev| Ok(dev.block_count())).map_err(|e| if e == HalError::NotFound { -ENODEV } else { -errno(e) })
}

extern "C" fn home_block_info(size: *mut u32, count: *mut u64) -> i32 {
    let blocks = match home_blocks() { Ok(n) => n, Err(e) => return e };
    if let Err(e) = copy_out(size, &[HOME_BLOCK_SIZE]) { return e; }
    write_guest(count, blocks)
}

extern "C" fn home_block_read(lba: u64, count: u32, dst: *mut u8, len: usize) -> i32 {
    if let Err(e) = home_blocks().and_then(|n| check_home_io(n, lba, count, len)) { return e; }
    let mut buf = match guest_buffer(dst, len, false) { Ok(b) => b, Err(e) => return e };
    if let Err(e) = read_home(|dev| dev.read_blocks(lba, &mut buf)) { return -errno(e); }
    copy_out(dst, &buf).err().unwrap_or(0)
}

extern "C" fn home_block_write(lba: u64, count: u32, src: *const u8, len: usize) -> i32 {
    if let Err(e) = home_blocks().and_then(|n| check_home_io(n, lba, count, len)) { return e; }
    let data = match guest_buffer(src, len, true) { Ok(b) => b, Err(e) => return e };
    status(with_home(|dev| dev.write_blocks(lba, &data)))
}

extern "C" fn home_block_flush() -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    match with_home(|dev| dev.flush()) {
        Err(HalError::NotFound) => -ENODEV,
        other => status(other),
    }
}

extern "C" fn store_read_ext(start_lba: u64, dst: *mut u8, len: usize) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    if len == 0 { return 0; }
    if len % STORE_BLOCK_SIZE != 0 { return -EINVAL; }
    if len != 0 && !guest_range_ok(dst as usize, len) { return -EFAULT; }
    let mut small = [0u8; STORE_BLOCK_SIZE];
    let mut heap;
    let buf: &mut [u8] = if len <= STORE_BLOCK_SIZE {
        &mut small
    } else {
        heap = match bulk_buffer(len) {
            Ok(v) => v,
            Err(_) => return -ENOMEM,
        };
        &mut heap
    };
    let mut off = 0;
    loop {
        let n = (len - off).min(buf.len());
        let block = (off / STORE_BLOCK_SIZE) as u64;
        #[cfg(feature = "board-apple")]
        let shared = store_mmap::read_extent_shared(&mut buf[..n], |s| {
            // The superblocks and bitmaps are rewritten in place: only `STORE` keeps those whole.
            if makepad_os_core::store::is_allowed_meta_read(s.superblock(), start_lba, (len / STORE_BLOCK_SIZE) as u64) { return Ok(None); }
            let (e, rel) = extent_for_io(s, start_lba, len)?;
            Ok(Some(e.start_block + rel + block))
        });
        #[cfg(not(feature = "board-apple"))]
        let shared = None;
        let res = shared.unwrap_or_else(|| with_store(|s| {
            if makepad_os_core::store::is_allowed_meta_read(s.superblock(), start_lba, (len / STORE_BLOCK_SIZE) as u64) {
                return s.device().read_blocks(start_lba + block, &mut buf[..n]);
            }
            let (e, rel) = extent_for_io(s, start_lba, len)?;
            s.read_extent(&e, rel + block, &mut buf[..n])
        }));
        if let Err(e) = res { return -errno(e); }
        if let Err(e) = unsafe { try_copy_to_guest(dst as usize + off, &buf[..n]) } { return e; }
        off += n;
        if off == len { return 0; }
    }
}

extern "C" fn store_find_extent(id: u64, out_lba: *mut u64, out_blocks: *mut u64, out_byte_len: *mut u64) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let e = match with_store(|s| s.find_extent(id)?.ok_or(HalError::NotFound)) {
        Ok(e) => e,
        Err(e) => return -errno(e),
    };
    for (p, value) in [(out_lba, e.start_block), (out_blocks, e.block_count), (out_byte_len, e.byte_len)] {
        if !p.is_null() {
            if let Err(e) = unsafe { try_copy_to_guest(p as usize, &value.to_ne_bytes()) } { return e; }
        }
    }
    0
}

// --- source patches through the board's maintenance responder (`ota_patch`) ----------------------

extern "C" fn ota_patch_poll(meta: *mut OtaPatchMeta, buf: *mut u8, cap: usize) -> i64 {
    super::ota_patch::poll(meta, buf, cap)
}
extern "C" fn ota_patch_ack(meta: *const OtaPatchMeta, status: u16, detail: u32) -> i32 {
    super::ota_patch::answer(meta, status, detail, ptr::null(), 0)
}
extern "C" fn ota_patch_reply(meta: *const OtaPatchMeta, status: u16, text: *const u8, text_len: usize) -> i32 {
    super::ota_patch::answer(meta, status, text_len as u32, text, text_len)
}
use super::raw_net::{net_rx_frame, net_tx_frame, net_mac, net_link_mbps};
extern "C" fn rt_core_ipi_count() -> u64 {
    (0..super::MAX_CPUS).filter(|&c| psci::role(c) == makepad_os_core::hal::CoreRole::HardRt).map(super::irq::sgi_count).sum()
}
extern "C" fn free_frames() -> u64 {
    mm_heap::free_frame_count()
}
// --- version 16: telemetry -------------------------------------------------------------------------

/// When the image last asked for telemetry: 0 never. Sensors that cost bus traffic are only
/// refreshed while somebody looks.
pub(super) static TELEMETRY_ASKED_NS: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "board-apple")]
const ARCH_TAG: u8 = PAL_ARCH_ARM64_APPLE;
#[cfg(all(feature = "board-virt", not(feature = "board-apple")))]
const ARCH_TAG: u8 = PAL_ARCH_ARM64_GENERIC;
#[cfg(not(any(feature = "board-apple", feature = "board-virt")))]
const ARCH_TAG: u8 = PAL_ARCH_ARM64_RK3399;

/// `(package milli-Celsius or i32::MIN, fan rpm or 0, when the package was read)`.
#[cfg(feature = "board-apple")]
fn board_sensors(_now: u64) -> (i32, u32, u64) {
    super::apple_boot::apple_hw::smc_readings()
}

/// The cached reading is at most `SENSOR_PERIOD_NS` old.
#[cfg(not(feature = "board-apple"))]
fn board_sensors(now: u64) -> (i32, u32, u64) {
    static PACKAGE_TEMP: CachedMilliC = CachedMilliC::new();
    (PACKAGE_TEMP.get(now, super::rk3399_boot::soc_temp_mc), 0, now)
}

/// 0 when the board does not know the core's clock.
#[cfg(feature = "board-apple")]
fn core_freq_mhz(c: usize) -> u32 {
    use super::apple_cpu_dvfs::{pstate_mhz, snapshots};
    let Some([little, big]) = snapshots() else { return 0 };
    let cluster = if psci::is_big(c) { big } else { little };
    pstate_mhz(cluster.cluster, cluster.cur_ps).unwrap_or(0)
}

#[cfg(not(feature = "board-apple"))]
fn core_freq_mhz(_c: usize) -> u32 {
    0
}

extern "C" fn sys_telemetry(out: *mut PalSysTelemetry) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let now = timer::monotonic_ns();
    TELEMETRY_ASKED_NS.store(now.max(1), Ordering::Relaxed);
    let free = mm_heap::free_frame_count();
    log_memory_moves(free);
    #[cfg(feature = "board-apple")]
    super::reclaim::sample_idle(now);
    let (pkg_temp_mc, fan_rpm, sampled_ns) = board_sensors(now);
    crate::drv::power::feed_package_temperature(pkg_temp_mc, sampled_ns, now);
    write_guest(out, PalSysTelemetry {
        abi_version: PAL_TELEMETRY_ABI,
        cpu_count: psci::online_count() as u32,
        uptime_ns: now,
        total_ram_bytes: BOOT_RAM.load(Ordering::Acquire),
        free_ram_bytes: free * mm_heap::PAGE as u64,
        store_read_bytes: STORE_IO.read_bytes.load(Ordering::Relaxed),
        store_write_bytes: STORE_IO.write_bytes.load(Ordering::Relaxed),
        store_read_ops: STORE_IO.read_ops.load(Ordering::Relaxed),
        store_write_ops: STORE_IO.write_ops.load(Ordering::Relaxed),
        net_rx_bytes: NET_IO.read_bytes.load(Ordering::Relaxed),
        net_tx_bytes: NET_IO.write_bytes.load(Ordering::Relaxed),
        pkg_temp_mc,
        fan_rpm,
        gpu_busy_pct_x10: -1,
        _reserved: 0,
    })
}

extern "C" fn cpu_core_stats(out: *mut PalCoreStat, cap: usize) -> usize {
    let mut n = 0;
    for (c, _) in psci::CPUS.iter().enumerate().filter(|(_, cpu)| cpu.mpidr.load(Ordering::Relaxed) != u64::MAX) {
        if n < cap {
            let record = PalCoreStat { arch_tag: ARCH_TAG, freq_mhz: core_freq_mhz(c), ..sched_arm64::core_stat(c) };
            if write_guest(out.wrapping_add(n), record) != 0 { return 0; }
        }
        n += 1;
    }
    n
}

extern "C" fn thread_list_stats(out: *mut PalThreadStat, cap: usize) -> usize {
    if thread_is_rt() != 0 { return 0; }
    list_threads(cap, sched_arm64::thread_stats, |at, records| copy_out(out.wrapping_add(at), records).is_ok())
}

extern "C" fn ota_patch_wait(last_seq: u32, timeout_ns: i64) -> u32 {
    super::ota_patch::wait(last_seq, timeout_ns)
}
extern "C" fn input_poll_events(out: *mut VirtioInputEvent, cap: usize, timeout_ns: i64) -> i64 {
    if thread_is_rt() != 0 { return -i64::from(EPERM); }
    // Only the nonblocking desktop poll proves UI progress. The blocking
    // HID reader is independent and can stay asleep across many frames.
    #[cfg(feature = "board-apple")]
    if timeout_ns == 0 { super::apple_boot::apple_wdt::ui_progress(); }
    if out.is_null() || cap == 0 {
        return 0;
    }
    // Keep guest memory out of the wait. Remaining events stay queued.
    let mut events = [VirtioInputEvent::default(); 256];
    let take = cap.min(events.len());
    if !guest_range_ok(out as usize, take * size_of::<VirtioInputEvent>()) { return -i64::from(EFAULT); }
    let n = Board::poll_input_events(&mut events[..take], timeout_ns);
    if n <= 0 { return n; }
    copy_out(out, &events[..n as usize]).map_or_else(i64::from, |()| n)
}
static WALL_CLOCK: AtomicWallClock = AtomicWallClock::new_fallback();
static CLOCK_WRITER: RankedIrqSpinLock<(), super::Arm64, { rank::IRQ_DEV }> = RankedIrqSpinLock::new(());
// Only boot and ordinary PAL threads use I2C0. Keep interrupts enabled during bus transactions.
#[cfg(not(feature = "board-apple"))]
static RTC: KMutex<Option<I2c<super::rk3399_boot::PhysMmio>>, { rank::KMUTEX_HW_BUS }> = KMutex::new(None);

#[cfg(not(feature = "board-apple"))]
pub(super) fn init_rtc(bus: I2c<super::rk3399_boot::PhysMmio>, secs: Option<u64>) {
    *RTC.lock() = Some(bus);
    let _writer = CLOCK_WRITER.lock();
    let now = timer::monotonic_ns();
    if let Some(s) = secs.filter(|s| (WALL_CLOCK_MIN_VALID_SECS..=WALL_CLOCK_MAX_VALID_SECS).contains(s)) {
        WALL_CLOCK.seed(s * NS_PER_SEC, now, WallClockSource::Rk808Rtc, true);
    } else {
        WALL_CLOCK.seed(WALL_CLOCK_FALLBACK_SECS * NS_PER_SEC, 0, WallClockSource::Fallback, true);
    }
}

/// Seeds the kernel wall clock from a platform boot timestamp (e.g. `/etc/boot-time` on Apple
/// Silicon before SNTP converges). Ignores implausible timestamps.
#[cfg(feature = "board-apple")]
pub(super) fn seed_wall_clock_secs(secs: u64) {
    if !(WALL_CLOCK_MIN_VALID_SECS..=WALL_CLOCK_MAX_VALID_SECS).contains(&secs) {
        return;
    }
    let _writer = CLOCK_WRITER.lock();
    WALL_CLOCK.seed(secs * NS_PER_SEC, timer::monotonic_ns(), WallClockSource::Fallback, true);
}

extern "C" fn wall_clock_secs() -> u64 { wall_clock_ns() / NS_PER_SEC }
extern "C" fn wall_clock_ns() -> u64 { WALL_CLOCK.now_ns(timer::monotonic_ns()) }

extern "C" fn wall_clock_info(out: *mut WallClockInfo) -> i32 {
    if out.is_null() || !out.is_aligned() { return -EINVAL; }
    write_guest(out, WALL_CLOCK.snapshot(timer::monotonic_ns()))
}

extern "C" fn wall_clock_adjust(offset: i64, threshold: u64, flags: u32) -> i32 {
    if thread_is_rt() != 0 { return -1; } // EPERM
    let _stepped = {
        let _writer = CLOCK_WRITER.lock();
        match WALL_CLOCK.adjust(timer::monotonic_ns(), offset, threshold, flags) {
            Ok(stepped) => stepped,
            Err(e) => return -errno(e),
        }
    };
    #[cfg(not(feature = "board-apple"))]
    if _stepped && flags & WALL_ADJ_FLAG_SYNC_RTC != 0 {
        // Sample under the bus lock so concurrent writebacks persist in order.
        let result = RTC.lock().as_mut().map(|bus| rk808_rtc::write_utc_secs(bus, wall_clock_secs()));
        if let Some(Err(e)) = result {
            kprintln!("[time] RK808 RTC writeback failed: {:?}", e);
        }
    }
    0
}

extern "C" fn tpm_transceive(_: *const u8, _: usize, _: *mut u8, _: usize) -> i32 { -ENODEV }

// --- Version 8: USB class devices (`makepad_os_usb_class`, on the DWC3 threads) -------------------

// The registry may sleep or hold a class lock. Give it only initialized
// kernel slices, and copy guest bytes before entry or after it returns.
macro_rules! usb_pal_list {
    ($($name:ident: $t:ty => $f:ident;)*) => {$(
        extern "C" fn $name(out: *mut $t, cap: usize) -> usize {
            if thread_is_rt() != 0 { return 0; }
            let Ok(mut buf) = guest_buffer(out, cap, false) else { return 0 };
            let n = usb::$f::<UsbPlatform>(&mut buf);
            if copy_out(out, &buf[..n.min(cap)]).is_err() { return 0; }
            n
        }
    )*};
}

usb_pal_list! {
    usb_audio_list: UsbAudioDeviceInfo => audio_list;
    usb_midi_list: UsbMidiPortInfo => midi_list;
    usb_video_list: UsbVideoDeviceInfo => video_list;
    usb_blk_list: UsbBlkDeviceInfo => blk_list;
    usb_serial_list: UsbSerialPortInfo => serial_list;
    usb_device_list: UsbDeviceSummary => device_list;
}

extern "C" fn usb_audio_open(dev_id: u32, cfg: *const UsbAudioStreamCfg) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    read_guest(cfg).map_or_else(|e| e, |cfg| usb::audio_open::<UsbPlatform>(dev_id, &cfg))
}

extern "C" fn usb_audio_io(handle: u32, buf: *mut f32, frames: usize, timeout_ns: i64) -> i64 {
    if thread_is_rt() != 0 { return -i64::from(EPERM); }
    let channels = match usb::audio_channels::<UsbPlatform>(handle) {
        Ok(c) => usize::from(c),
        Err(e) => return i64::from(e),
    };
    let frame_bytes = channels * size_of::<u32>();
    let Some(len) = frames.checked_mul(frame_bytes) else { return -i64::from(EINVAL) };
    if len != 0 && !guest_range_ok(buf as usize, len) { return -i64::from(EFAULT); }
    // Same sample chunk as the ring conversion. Wait only for the first batch.
    let mut bits = [0u32; 256];
    let mut done = 0;
    while done < frames {
        let n = (frames - done).min(bits.len() / channels);
        let chunk = &mut bits[..n * channels];
        let guest = (buf as usize + done * frame_bytes) as *mut u32;
        let capture = handle & 1 != 0;
        if !capture && copy_in(chunk, guest).is_err() { return -i64::from(EFAULT); }
        let moved = usb::audio_io::<UsbPlatform>(handle, chunk, if done == 0 { timeout_ns } else { 0 });
        if moved <= 0 { return if done == 0 { moved } else { done as i64 }; }
        let moved = moved as usize;
        if moved > n { return -i64::from(EIO); }
        if capture && copy_out(guest, &chunk[..moved * channels]).is_err() { return -i64::from(EFAULT); }
        done += moved;
        if moved != n { break; }
    }
    done as i64
}

extern "C" fn usb_audio_close(handle: u32) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    usb::audio_close::<UsbPlatform>(handle)
}

extern "C" fn usb_midi_recv(out: *mut UsbMidiEvent, cap: usize, timeout_ns: i64) -> i64 {
    if thread_is_rt() != 0 { return -i64::from(EPERM); }
    let mut buf = match guest_buffer(out, cap, false) { Ok(b) => b, Err(e) => return i64::from(e) };
    let n = usb::midi_recv::<UsbPlatform>(&mut buf, timeout_ns);
    if n > 0 && copy_out(out, &buf[..n as usize]).is_err() { return -i64::from(EFAULT); }
    n
}

extern "C" fn usb_midi_send(port_id: u32, packets: *const [u8; 4], count: usize) -> i64 {
    if thread_is_rt() != 0 { return -i64::from(EPERM); }
    guest_buffer(packets, count, true).map_or_else(i64::from, |buf| usb::midi_send::<UsbPlatform>(port_id, &buf))
}

extern "C" fn usb_video_open(dev_id: u32, cfg: *const UsbVideoStreamCfg) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    read_guest(cfg).map_or_else(|e| e, |cfg| usb::video_open::<UsbPlatform>(dev_id, &cfg))
}

extern "C" fn usb_video_read_frame(handle: u32, meta: *mut UsbVideoFrameMeta, dst: *mut u8, cap: usize, timeout_ns: i64) -> i64 {
    if thread_is_rt() != 0 { return -i64::from(EPERM); }
    if !guest_range_ok(meta as usize, size_of::<UsbVideoFrameMeta>()) { return -i64::from(EFAULT); }
    let mut buf = match guest_buffer(dst, cap, false) { Ok(b) => b, Err(e) => return i64::from(e) };
    let mut info = UsbVideoFrameMeta::default();
    let n = usb::video_read_frame::<UsbPlatform>(handle, &mut info, &mut buf, timeout_ns);
    if n > 0 && copy_out(dst, &buf[..n as usize]).is_err() { return -i64::from(EFAULT); }
    if (n >= 0 || n == -i64::from(ENOSPC)) && write_guest(meta, info) != 0 { return -i64::from(EFAULT); }
    n
}

extern "C" fn usb_video_close(handle: u32) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    usb::video_close::<UsbPlatform>(handle)
}

extern "C" fn usb_blk_read(dev_id: u32, start_block: u64, dst: *mut u8, bytes: usize) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let mut buf = match guest_buffer(dst, bytes, false) { Ok(b) => b, Err(e) => return e };
    let rc = usb::blk_read::<UsbPlatform>(dev_id, start_block, &mut buf);
    if rc == 0 && copy_out(dst, &buf).is_err() { return -EFAULT; }
    rc
}

extern "C" fn usb_blk_write(dev_id: u32, start_block: u64, src: *const u8, bytes: usize, flags: u32) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    guest_buffer(src, bytes, true).map_or_else(|e| e, |buf| usb::blk_write::<UsbPlatform>(dev_id, start_block, &buf, flags))
}

extern "C" fn usb_serial_config(port_id: u32, cfg: *const UsbSerialConfig) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    read_guest(cfg).map_or_else(|e| e, |cfg| usb::serial_config::<UsbPlatform>(port_id, &cfg))
}

extern "C" fn usb_serial_io(port_id: u32, buf: *mut u8, len: usize, flags: u32, timeout_ns: i64) -> i64 {
    if thread_is_rt() != 0 { return -i64::from(EPERM); }
    if flags & USB_SERIAL_IO_POLL != 0 { return usb::serial_poll::<UsbPlatform>(port_id, timeout_ns); }
    let write = flags & USB_SERIAL_IO_WRITE != 0;
    let mut data = match guest_buffer(buf, len, write) { Ok(b) => b, Err(e) => return i64::from(e) };
    if write { return usb::serial_write::<UsbPlatform>(port_id, &data, timeout_ns); }
    let n = usb::serial_read::<UsbPlatform>(port_id, &mut data, timeout_ns);
    if n > 0 && copy_out(buf, &data[..n as usize]).is_err() { return -i64::from(EFAULT); }
    n
}

/// One operation on the rear port in device mode, `USB_XFER_GADGET`.
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
fn usb_gadget_call(dev_id: u32, xfer: &mut UsbXferReq) -> Result<(), i32> {
    use makepad_os_dwc3_gadget::port::{answers, CALL_MAX};
    let len = xfer.len as usize;
    if dev_id != USB_DEV_GADGET || len > CALL_MAX { return Err(-EINVAL); }
    let [a, b, c, d, e, f, g, h] = xfer.setup;
    let (op, arg) = (u32::from_le_bytes([a, b, c, d]), u32::from_le_bytes([e, f, g, h]));
    let ptr = xfer.data as *mut u8;
    let mut data = guest_buffer(ptr, len, !answers(op))?;
    let n = super::dwc3_gadget::call(op, arg, &mut data);
    if n < 0 { return Err(n as i32); }
    if answers(op) { copy_out(ptr, &data[..(n as usize).min(len)])?; }
    xfer.actual = n as u32;
    Ok(())
}

extern "C" fn usb_device_xfer(dev_id: u32, req: *mut UsbXferReq) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let mut xfer = match read_guest(req) { Ok(r) => r, Err(e) => return e };
    xfer.actual = 0;
    let transfer = |xfer: &mut UsbXferReq| -> Result<(), i32> {
        #[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
        if xfer.kind == USB_XFER_GADGET {
            return usb_gadget_call(dev_id, xfer);
        }
        let (direction, len) = match xfer.kind {
            USB_XFER_CONTROL => {
                let length = u16::from_le_bytes([xfer.setup[6], xfer.setup[7]]);
                if u32::from(length) > xfer.len { return Err(-EINVAL); }
                (xfer.setup[0], usize::from(length))
            }
            USB_XFER_BULK | USB_XFER_INTERRUPT => (xfer.endpoint, xfer.len as usize),
            _ => return Err(-EINVAL),
        };
        let input = direction & 0x80 != 0;
        let dst = xfer.data as *mut u8;
        let mut data = guest_buffer(dst, len, !input)?;
        let rc = usb::device_xfer::<UsbPlatform>(usb::Caller::of(thread_current()), dev_id, xfer, &mut data);
        if rc != 0 { return Err(rc); }
        if input { copy_out(dst, &data[..xfer.actual as usize])?; }
        Ok(())
    };
    xfer.status = transfer(&mut xfer).err().unwrap_or(0);
    if write_guest(req, xfer) != 0 { return -EFAULT; }
    xfer.status
}

extern "C" fn pci_device_count() -> u32 {
    if thread_is_rt() != 0 { return 0; }
    #[cfg(feature = "board-apple")]
    { 0 }
    #[cfg(not(feature = "board-apple"))]
    { super::dho900_hw::pci_device_count() }
}
extern "C" fn pci_device_info(index: u32, out: *mut PciDeviceDesc) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    if out.is_null() {
        return -EINVAL;
    }
    #[cfg(feature = "board-apple")]
    { let _ = index; -ENODEV }
    #[cfg(not(feature = "board-apple"))]
    match super::dho900_hw::pci_device_info(index) {
        Some(desc) => write_guest(out, desc),
        None => -ENODEV,
    }
}
// The board PCI service exposes only its endpoint, with no upstream
// functions in the PAL index space and no runtime rail control.
extern "C" fn pci_parent_index(index: u32, out: *mut u32) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    if out.is_null() { return -EFAULT; }
    #[cfg(not(feature = "board-apple"))]
    if super::dho900_hw::pci_device_info(index).is_some() {
        return write_guest(out, u32::MAX);
    }
    #[cfg(feature = "board-apple")]
    let _ = index;
    -ENODEV
}
extern "C" fn pci_set_power_state(_index: u32, _d_state: u8) -> i32 {
    if thread_is_rt() != 0 { -EPERM } else { -ENOSYS }
}
extern "C" fn pci_config_read32(index: u32, offset: u16, out: *mut u32) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    if out.is_null() {
        return -EINVAL;
    }
    #[cfg(feature = "board-apple")]
    { let _ = (index, offset); -ENODEV }
    #[cfg(not(feature = "board-apple"))]
    match super::dho900_hw::pci_config_read32(index, offset) {
        Some(v) => write_guest(out, v),
        None => -ENODEV,
    }
}
extern "C" fn pci_config_write32(index: u32, offset: u16, val: u32) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    #[cfg(feature = "board-apple")]
    { let _ = (index, offset, val); -ENODEV }
    #[cfg(not(feature = "board-apple"))]
    if super::dho900_hw::pci_config_write32(index, offset, val) {
        0
    } else {
        -ENODEV
    }
}
extern "C" fn pci_map_bar(index: u32, bar: u8, _wc: u32, va: *mut u64, size: *mut u64) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    if va.is_null() || size.is_null() {
        return -EINVAL;
    }
    #[cfg(feature = "board-apple")]
    { let _ = (index, bar); -ENODEV }
    #[cfg(not(feature = "board-apple"))]
    match super::dho900_hw::pci_map_bar(index, bar) {
        Some((v, s)) => {
            if write_guest(va, v) != 0 { return -EFAULT; }
            write_guest(size, s)
        }
        None => -ENODEV,
    }
}
extern "C" fn pci_enable_irq(_index: u32, _entry: u16, _handle: *mut u32) -> i32 {
    -ENODEV
}
extern "C" fn pci_irq_wait(_handle: u32, _last_seq: u32, _timeout_ns: i64) -> i64 {
    -(ENODEV as i64)
}

// --- DMA: contiguous frames, Normal non-cacheable (the RK3399's masters do not snoop) -------------------

pub(super) static DMA: KMutex<Vec<DmaBuf>, { rank::KMUTEX_DMA }> = KMutex::new(Vec::new());

pub(super) struct DmaBuf {
    pub va: u64,
    pub pa: u64,
    pub order: usize,
    /// Engines at work on it. It is not freed under them.
    pub pins: u32,
}

/// Keeps the DMA buffer at this address while an engine reads it.
struct DmaPin(u64);

impl DmaPin {
    /// Pins the buffer that holds `dma`, with how far the buffer goes on from there.
    fn take(dma: u64) -> Option<(Self, u64)> {
        DMA.lock().iter_mut().find_map(|buf| {
            let end = buf.pa + (Board::LEAF << buf.order);
            if !(buf.pa..end).contains(&dma) { return None; }
            buf.pins += 1;
            Some((Self(buf.va), end - dma))
        })
    }
}

impl Drop for DmaPin {
    fn drop(&mut self) {
        if let Some(buf) = DMA.lock().iter_mut().find(|buf| buf.va == self.0) { buf.pins -= 1; }
    }
}

extern "C" fn dma_alloc(len: usize, flags: u32, out_va: *mut u64, out_dma: *mut u64) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    if len == 0 || out_va.is_null() || out_dma.is_null() {
        return -EINVAL;
    }
    if !guest_range_ok(out_va as usize, size_of::<u64>()) || !guest_range_ok(out_dma as usize, size_of::<u64>()) {
        return -EFAULT;
    }
    let (mut va, mut dma) = (0, 0);
    let result = Board::dma_alloc(len, flags, &mut va, &mut dma);
    if result != 0 { return result; }
    if write_guest(out_dma, dma) != 0 || write_guest(out_va, va) != 0 {
        dma_free(va);
        return -EFAULT;
    }
    0
}

extern "C" fn dma_free(va: u64) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let found = {
        let mut list = DMA.lock();
        let at = list.iter().position(|d| d.va == va);
        if at.is_some_and(|i| list[i].pins != 0) { return -EBUSY; }
        at.map(|i| list.swap_remove(i))
    };
    match found {
        Some(DmaBuf { va, pa, order, .. }) => {
            Board::release_dma_alias(va, pa, order);
            mm_heap::free_frames(pa, order);
            0
        }
        None => -EINVAL,
    }
}

extern "C" fn dma_sync(_va: u64, _len: usize, _flags: u32) -> i32 {
    -ENOSYS
}

// --- the SoC's hardware H.264 encoder ----------------------------------------------------------

extern "C" fn h264_encoder_id() -> u32 {
    if thread_is_rt() != 0 { return 0; }
    Board::h264_encoder_id()
}

/// How far the picture at `dma` goes on when it lies in one of the HDMI head's buffers and the
/// head scans one of them out now. Those buffers belong to the head for as long as the kernel
/// runs, so an unplug during the encode leaves the engine reading RAM nobody else was given.
#[cfg(all(feature = "board-rk3399", not(any(feature = "board-apple", feature = "board-virt"))))]
fn hdmi_picture(dma: u64) -> Option<u64> {
    use super::dho900_display::{scanout_for_handoff, SCANOUT_REGIONS};
    // Before the display is up, asking for its scanout would reset the VOPs.
    if Board::framebuffer().0.present == 0 { return None; }
    let regions = scanout_for_handoff();
    // The panel's buffer, the head's, then {window 0, window 2, IOMMU} of VOPL and of VOPB.
    ranges::scanout_picture(&regions[1..SCANOUT_REGIONS - 6], regions[SCANOUT_REGIONS - 3], dma)
}
#[cfg(not(all(feature = "board-rk3399", not(any(feature = "board-apple", feature = "board-virt")))))]
fn hdmi_picture(_dma: u64) -> Option<u64> { None }

extern "C" fn h264_encode_dma(req: *const H264EncodeRequest, out: *mut u8, cap: usize, out_key: *mut u32) -> i64 {
    if thread_is_rt() != 0 { return -i64::from(EPERM); }
    if req.is_null() || out.is_null() || cap == 0 || out_key.is_null() { return -i64::from(EINVAL); }
    if !guest_range_ok(req as usize, size_of::<H264EncodeRequest>()) || !guest_range_ok(out as usize, cap)
        || !guest_range_ok(out_key as usize, size_of::<u32>()) {
        return -i64::from(EFAULT);
    }
    let req = match read_guest(req) {
        Ok(req) => req,
        Err(e) => return i64::from(e),
    };
    // The engine reads physical memory: only the caller's own DMA buffers, and the picture the
    // image draws on the external display.
    let (_pin, len) = match DmaPin::take(req.dma) {
        Some((pin, len)) => (Some(pin), len),
        None => match hdmi_picture(req.dma) {
            Some(len) => (None, len),
            None => return -i64::from(EINVAL),
        },
    };
    let mut fault = 0;
    let done = Board::h264_encode(&req, len, cap, &mut |at, bytes| match copy_out(out.wrapping_add(at), bytes) {
        Ok(()) => true,
        Err(e) => {
            fault = e;
            false
        }
    });
    match done {
        _ if fault != 0 => i64::from(fault),
        Ok((bytes, key)) => match write_guest(out_key, u32::from(key)) {
            0 => bytes as i64,
            e => i64::from(e),
        },
        Err(e) => i64::from(e),
    }
}

// --- version 5: Hard-RT threads and the CPU topology -------------------------------------------
// A72 workers own RT entries until destroy releases the core for the next job.

extern "C" fn rt_thread_spawn(cfg: *const RtThreadConfig, entry: extern "C" fn(*mut u8), arg: *mut u8) -> u64 {
    use makepad_os_core::rt::{CoreClass, SmtPolicy, RT_CORE_AUTO};
    if thread_is_rt() != 0 || !guest_entry(entry as usize as u64) { return 0; }
    let Ok(cfg) = read_guest(cfg) else { return 0 };
    // Avoid pulling in the cold ELF for a probe on a machine without a suitable RT core.
    let Ok((policy, class)) = cfg.validate() else { return 0 };
    if policy == SmtPolicy::PairCoRun || class == CoreClass::Little { return 0; }
    if !psci::online_cpus().any(|slot| {
        slot != 0 && (cfg.core_hint == RT_CORE_AUTO || cfg.core_hint as usize == slot)
            && psci::role(slot) == makepad_os_core::hal::CoreRole::HardRt
    }) { return 0; }
    if super::jit_image_load::prepare_rt().is_err() { return 0; }
    let tls = *IMAGE_TLS.lock();
    #[cfg(feature = "board-apple")]
    super::reclaim::rt_begins();
    let id = sched_arm64::spawn_rt(&cfg, entry, arg, &tls);
    #[cfg(feature = "board-apple")]
    if id.is_none() { super::reclaim::rt_ended(); }
    id.unwrap_or(0)
}
extern "C" fn rt_thread_destroy(id: u64) -> i32 {
    let r = sched_arm64::rt_thread_destroy(id);
    // Both mean that this call removed the thread.
    #[cfg(feature = "board-apple")]
    if r == 0 || r == -EIO { super::reclaim::rt_ended(); }
    r
}
extern "C" fn rt_thread_spawn_pair(cfg: *const RtThreadConfig, _e0: extern "C" fn(*mut u8), _a0: *mut u8, _e1: extern "C" fn(*mut u8), _a1: *mut u8, _out: *mut [u64; 2]) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    use makepad_os_core::rt::{RtError, SmtPolicy};
    let cfg = match read_guest(cfg) { Ok(c) => c, Err(e) => return e };
    match cfg.validate() {
        Ok((SmtPolicy::PairCoRun, _)) => RtError::NoSmtPair.errno(),
        _ => RtError::InvalidConfig.errno(),
    }
}
extern "C" fn cpu_topology(out: *mut CpuTopoEntry, cap: usize) -> usize {
    use makepad_os_core::{arm64::RtPhase, hal::CoreRole, rt::CpuRuntimeState};
    let mut n = 0;
    for (slot, cpu) in psci::CPUS.iter().enumerate().filter(|(_, c)| c.mpidr.load(Ordering::Relaxed) != u64::MAX) {
        if n < cap && !out.is_null() {
            let online = psci::is_online(slot);
            let state = match psci::role(slot) {
                CoreRole::HardRt if sched_arm64::rt_phase(slot) == RtPhase::Draining => CpuRuntimeState::Draining,
                CoreRole::HardRt => CpuRuntimeState::HardRt,
                CoreRole::OsJit => CpuRuntimeState::OsJit,
            };
            let entry = CpuTopoEntry {
                core_id: slot as u32, phys_core_id: slot as u32, apic_id: cpu.mpidr.load(Ordering::Relaxed) as u32,
                smt_idx: 0, core_class: if psci::is_big(slot) { 1 } else { 2 }, state: state as u8, online: online as u8,
            };
            let Some(addr) = (out as usize).checked_add(n * size_of::<CpuTopoEntry>()) else { return 0 };
            if write_guest(addr as *mut CpuTopoEntry, entry) != 0 { return 0; }
        }
        n += 1;
    }
    n
}

// --- version 6 and 15: hardware hypervisor (-ENOSYS without EL2) & writable store extents --------

/// Apple Silicon has the VHE world switch; it needs a boot that kept EL2.
#[cfg(feature = "board-apple")]
type HvPort = super::apple_el2::AppleEl2Port;
#[cfg(not(feature = "board-apple"))]
type HvPort = super::hv_pal::NoEl2;

/// Without an EL2 world switch there is no port, and every call but the caps query is -ENOSYS.
static HV: KMutex<Hypervisor<HvPort>, { rank::KMUTEX_LIFECYCLE }> = KMutex::new(Hypervisor::new(None));

/// The hypervisor, after its one look for EL2 and at what a guest can use there.
fn hv() -> impl core::ops::DerefMut<Target = Hypervisor<HvPort>> {
    let mut hv = HV.lock();
    if let Some(icc) = hv.probe() { kprintln!("[el2] {icc}"); }
    hv
}

/// The common refusals, before any argument is looked at.
fn vm_gate() -> Result<(), i32> {
    if thread_is_rt() != 0 { return Err(-EPERM); }
    hv().available().map(drop).map_err(|e| -e)
}

fn vm_call(f: impl FnOnce() -> Result<(), i32>) -> i32 {
    vm_gate().and_then(|()| f()).err().unwrap_or(0)
}

extern "C" fn vm_create(flags: u32, out_vm_id: *mut u32) -> i32 {
    vm_call(|| {
        if !guest_range_ok(out_vm_id as usize, size_of::<u32>()) { return Err(-EFAULT); }
        let id = hv().create(flags).map_err(|e| -e)?;
        let rc = write_guest(out_vm_id, id);
        if rc != 0 {
            let _ = hv().destroy(id);
            return Err(rc);
        }
        Ok(())
    })
}

extern "C" fn vm_map_mem(vm_id: u32, gpa: u64, len: u64, flags: u32, out_host_va: *mut u64) -> i32 {
    vm_call(|| {
        if !guest_range_ok(out_host_va as usize, size_of::<u64>()) { return Err(-EFAULT); }
        // Zeroing takes a while and must not hold up the other VMs.
        let plan = hv().plan_map(vm_id, gpa, len, flags).map_err(|e| -e)?;
        let ram = plan.back().map_err(|e| -e)?;
        let va = hv().map_new(ram).map_err(|e| -e)?;
        copy_out(out_host_va, &[va])
    })
}

/// Keeps the ranges off the stack of every other control operation. They are not allocated: a
/// discard has to work when memory has run out.
#[inline(never)]
fn vm_discard(vm_id: u32, src: *const makepad_os_core::hv::HvMemRange, count: usize) -> Result<(), i32> {
    use makepad_os_core::hv::{HvMemRange, HV_DISCARD_MAX};
    let mut ranges = [HvMemRange::default(); HV_DISCARD_MAX];
    let ranges = ranges.get_mut(..count).filter(|r| !r.is_empty()).ok_or(-EINVAL)?;
    for (i, range) in ranges.iter_mut().enumerate() { *range = read_guest(src.wrapping_add(i))?; }
    hv().discard(vm_id, ranges).map_err(|e| -e)
}

extern "C" fn vm_vcpu_ctl(vm_id: u32, vcpu_id: u32, op: u32, arg_ptr: *mut u8, arg_len: usize) -> i32 {
    use makepad_os_core::hv::{
        HvCaps, VcpuRegs, VcpuRegsArm64, VCPU_CTL_CREATE, VCPU_CTL_GET_REGS, VCPU_CTL_GET_REGS_ARM64, VCPU_CTL_KICK,
        VCPU_CTL_QUERY_CAPS, VCPU_CTL_SET_REGS, VCPU_CTL_SET_REGS_ARM64,
        HvMemRange, VCPU_CTL_DISCARD_RAM, VCPU_CTL_RAM_STATS,
        HvSharedFrame, VCPU_CTL_ALLOC_FRAME, VCPU_CTL_FREE_FRAME, VCPU_CTL_IMPORT_FRAME, VCPU_CTL_REVOKE_FRAMES,
    };
    if thread_is_rt() != 0 { return -EPERM; }
    if op == VCPU_CTL_QUERY_CAPS {
        if arg_len < size_of::<HvCaps>() { return -EINVAL; }
        let caps = hv().caps();
        return write_guest(arg_ptr.cast(), caps);
    }
    vm_call(|| match op {
        VCPU_CTL_CREATE => hv().create_vcpu(vm_id, vcpu_id).map_err(|e| -e),
        VCPU_CTL_KICK => hv().kick(vm_id, vcpu_id).map_err(|e| -e),
        VCPU_CTL_GET_REGS => {
            if arg_len < size_of::<VcpuRegs>() { return Err(-EINVAL); }
            let regs = hv().get_regs(vm_id, vcpu_id).map_err(|e| -e)?;
            copy_out(arg_ptr.cast(), &[regs])
        }
        VCPU_CTL_SET_REGS => {
            if arg_len < size_of::<VcpuRegs>() { return Err(-EINVAL); }
            let regs = read_guest(arg_ptr.cast::<VcpuRegs>())?;
            hv().set_regs(vm_id, vcpu_id, &regs).map_err(|e| -e)
        }
        VCPU_CTL_GET_REGS_ARM64 => {
            if arg_len < size_of::<VcpuRegsArm64>() { return Err(-EINVAL); }
            let regs = hv().get_regs_arm64(vm_id, vcpu_id).map_err(|e| -e)?;
            copy_out(arg_ptr.cast(), &[regs])
        }
        VCPU_CTL_SET_REGS_ARM64 => {
            if arg_len < size_of::<VcpuRegsArm64>() { return Err(-EINVAL); }
            let regs = read_guest(arg_ptr.cast::<VcpuRegsArm64>())?;
            hv().set_regs_arm64(vm_id, vcpu_id, &regs).map_err(|e| -e)
        }
        VCPU_CTL_ALLOC_FRAME => {
            if vcpu_id != 0 || arg_len != size_of::<HvSharedFrame>() { return Err(-EINVAL); }
            if !guest_range_ok(arg_ptr as usize, arg_len) { return Err(-EFAULT); }
            let frame = hv().alloc_frame(vm_id).map_err(|e| -e)?;
            if let Err(e) = copy_out(arg_ptr.cast(), &[frame]) {
                let _ = hv().free_frame(vm_id, frame);
                return Err(e);
            }
            Ok(())
        }
        VCPU_CTL_IMPORT_FRAME | VCPU_CTL_REVOKE_FRAMES | VCPU_CTL_FREE_FRAME => {
            if vcpu_id != 0 || arg_len != size_of::<HvSharedFrame>() { return Err(-EINVAL); }
            let frame = read_guest(arg_ptr.cast::<HvSharedFrame>())?;
            match op {
                VCPU_CTL_IMPORT_FRAME => hv().import_frame(vm_id, frame),
                VCPU_CTL_REVOKE_FRAMES => hv().revoke_frames(vm_id, frame.ipa, frame.len),
                _ => hv().free_frame(vm_id, frame),
            }.map_err(|e| -e)
        }
        VCPU_CTL_DISCARD_RAM => {
            if vcpu_id != 0 || arg_len % size_of::<HvMemRange>() != 0 { return Err(-EINVAL); }
            vm_discard(vm_id, arg_ptr.cast(), arg_len / size_of::<HvMemRange>())
        }
        VCPU_CTL_RAM_STATS => {
            if vcpu_id != 0 || arg_len != size_of::<makepad_os_core::hv::HvRamStats>() { return Err(-EINVAL); }
            let stats = hv().ram_stats(vm_id).map_err(|e| -e)?;
            copy_out(arg_ptr.cast(), &[stats])
        }
        // The sregs and xstate records are x86 state.
        _ => Err(-ENOSYS),
    })
}

extern "C" fn vm_vcpu_run(vm_id: u32, vcpu_id: u32, run: *mut VcpuRunState) -> i32 {
    vm_call(|| {
        let mut state = read_guest(run.cast_const())?;
        let mut cpu = hv().start_run(vm_id, vcpu_id, &mut state).map_err(|e| -e)?;
        let result = cpu.enter(&mut state, |ipa, page| hv().cow(vm_id, ipa, page));
        hv().finish_run(cpu);
        result.map_err(|e| -e)?;
        copy_out(run, &[state])
    })
}

/// The interrupt controller is the VMM's: it raises a vCPU's IRQ line with `VCPU_ARM64_VIRQ`
/// on each entry, so there is no kernel interrupt state to inject into.
extern "C" fn vm_inject_irq(_vm_id: u32, _vcpu_id: u32, _irq: *const IrqInject) -> i32 {
    vm_call(|| Err(-ENOSYS))
}

extern "C" fn vm_destroy(vm_id: u32) -> i32 {
    vm_call(|| hv().destroy(vm_id).map_err(|e| -e))
}

// Version 15, slots 109..=113.
extern "C" fn vm_freeze(vm_id: u32, out_template_id: *mut u32) -> i32 {
    vm_call(|| {
        // The handle stays the same. Fault the output before consuming the VM.
        copy_out(out_template_id, &[vm_id])?;
        hv().freeze(vm_id).map(drop).map_err(|e| -e)
    })
}
extern "C" fn vm_clone(template_id: u32, out_vm_id: *mut u32) -> i32 {
    vm_call(|| {
        if !guest_range_ok(out_vm_id as usize, size_of::<u32>()) { return Err(-EFAULT); }
        let id = hv().clone_vm(template_id).map_err(|e| -e)?;
        if let Err(e) = copy_out(out_vm_id, &[id]) {
            let _ = hv().destroy(id);
            return Err(e);
        }
        Ok(())
    })
}
extern "C" fn vm_template_drop(template_id: u32) -> i32 {
    vm_call(|| hv().template_drop(template_id).map_err(|e| -e))
}
extern "C" fn vm_mem_read(vm_id: u32, gpa: u64, dst: *mut u8, len: usize) -> i32 {
    vm_call(|| {
        let mut buf = guest_buffer(dst.cast_const(), len, false)?;
        hv().mem_read(vm_id, gpa, &mut buf).map_err(|e| -e)?;
        copy_out(dst, &buf)
    })
}
extern "C" fn vm_mem_write(vm_id: u32, gpa: u64, src: *const u8, len: usize) -> i32 {
    vm_call(|| {
        let buf = guest_buffer(src, len, true)?;
        let (port, pages) = hv().plan_write(vm_id, gpa, buf.len()).map_err(|e| -e)?;
        let mut pages = NewPages::new(port, pages).map_err(|e| -e)?;
        hv().mem_write(vm_id, gpa, &buf, &mut pages).map_err(|e| -e)
    })
}

extern "C" fn store_write_ext(start_lba: u64, src: *const u8, len: usize, flush: u32) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    if len % (PAGE as usize) != 0 || (len != 0 && src.is_null()) {
        return -EINVAL;
    }
    if len == 0 { return status(with_store(|s| if flush != 0 { s.flush() } else { Ok(()) })); }
    if !guest_range_ok(src as usize, len) { return -EFAULT; }
    let Ok(mut buf) = bulk_buffer(len) else { return -ENOMEM };
    for off in (0..len).step_by(buf.len()) {
        let n = (len - off).min(buf.len());
        if let Err(e) = unsafe { try_copy_from_guest(&mut buf[..n], src as usize + off) } { return e; }
        if let Err(e) = with_store(|s| {
            let (e, rel) = extent_for_io(s, start_lba, len)?;
            s.write_extent(&e, rel + (off / STORE_BLOCK_SIZE) as u64, &buf[..n])
        }) { return -errno(e); }
    }
    if flush != 0 { status(with_store(|s| s.flush())) } else { 0 }
}

// --- version 26: the board's, -ENODEV without them ---------------------------------------------

extern "C" fn platform_irq_attach(source: u32, trigger: u32, out_handle: *mut u32) -> i32 { Board::platform_irq_attach(source, trigger, out_handle) }
extern "C" fn platform_irq_wait(handle: u32, last_seq: u32, timeout_ns: i64) -> i64 { Board::platform_irq_wait(handle, last_seq, timeout_ns) }
extern "C" fn platform_irq_ack(handle: u32, seq: u32) -> i32 { Board::platform_irq_ack(handle, seq) }
extern "C" fn lease_submit(req: *const PalLeaseSubmit) -> i32 { Board::lease_submit(req) }
extern "C" fn lease_return(token: *const PalLeaseToken, op: u32) -> i32 { Board::lease_return(token, op) }
extern "C" fn clock_page_info(out: *mut PalClockPageInfo) -> i32 { Board::clock_page_info(out) }
extern "C" fn rt_channel_try_submit(channel: u32, msg: *const u8, len: usize) -> i32 {
    // The channel drives an actuator: never from a thread that nothing would stop.
    if !sched_arm64::may_actuate() { return -EPERM; }
    Board::rt_channel_try_submit(channel, msg, len)
}
extern "C" fn rt_channel_poll(channel: u32, out: *mut u8, cap: usize) -> i64 { Board::rt_channel_poll(channel, out, cap) }

// --- the table --------------------------------------------------------------------------------------------


// Every PAL entry fits the AAPCS64 argument registers. Switch stack banks in an
// assembly veneer before Rust can acquire an allocator, MMU or store lock. A
// page-in on the caller's stack must never recursively acquire one of those locks.
// An entry called from kernel code is already on SP_EL1.
//
// The outermost call ends in `leave_pal`, which masks interrupts and returns the DAIF to go
// back to. They come on again only when the frame is popped, so an interrupt sees either a
// masked exit or the two instructions of the tail, which `finish_tail` completes for it.
core::arch::global_asm!(r#"
    .text
    .balign 4
arm64_enter_pal:
    mrs x17,spsel
    cbnz x17,1f
    msr spsel,#1
    stp x29,x30,[sp,#-16]!
    blr x16
    stp x0,x1,[sp,#-16]!
    bl {leave_pal}
    mov x17,x0
    ldp x0,x1,[sp],#16
    ldp x29,x30,[sp],#16
    msr daif,x17
    .global arm64_pal_tail
arm64_pal_tail:
    msr spsel,#0
    ret
    .global arm64_pal_tail_end
arm64_pal_tail_end:
1:  br x16
"#, leave_pal = sym leave_pal);

extern "C" fn leave_pal() -> u64 {
    use makepad_os_core::hal::Arch;
    let daif: u64;
    // SAFETY: reads this core's interrupt masks.
    unsafe { core::arch::asm!("mrs {}, daif", out(reg) daif, options(nomem, nostack, preserves_flags)) };
    let _ = super::Arm64::disable_irqs();
    // DAIF has the mask bits where SPSR has them.
    sched_arm64::leave_pal(super::Arm64::spsr_irqs_enabled(daif));
    daif
}

/// Ends the PAL veneer's tail in the frame of an interrupt taken there.
pub(super) fn finish_tail(frame: &mut TrapFrame) {
    extern "C" {
        fn arm64_pal_tail();
        fn arm64_pal_tail_end();
    }
    let pc = |label: unsafe extern "C" fn()| label as usize as u64;
    if let Some((elr, spsr)) = makepad_os_core::arm64::finish_pal_tail(frame.elr, frame.spsr, frame.x[30], pc(arm64_pal_tail)..pc(arm64_pal_tail_end)) {
        (frame.elr, frame.spsr) = (elr, spsr);
    }
}
macro_rules! pal_table {
    ($($name:ident),* $(,)?) => {
        $(core::arch::global_asm!(concat!(".text\n.balign 4\n.global arm64_pal_", stringify!($name),
            "\narm64_pal_", stringify!($name), ":\nadrp x16,{f}\nadd x16,x16,:lo12:{f}\nb arm64_enter_pal"), f = sym $name);)*

        pub(super) fn build() -> KernelPalTable {
            let (fb, fb_va) = Board::framebuffer();
            let mut table = KernelPalTable {
                magic: KERNEL_PAL_MAGIC, version: KERNEL_PAL_VERSION,
                cpu_count: psci::online_count() as u32, page_size: MMAP_PAGE, total_ram_bytes: BOOT_RAM.load(Ordering::Acquire),
                jit_eh_frame_hdr_va: 0, jit_eh_frame_hdr_len: 0,
                jit_image_base: 0, jit_image_len: 0, fb, fb_va,
                jit_phdrs_va: 0, jit_phdrs_count: 0, jit_phdrs_entsize: 0,
                boot_slot: BOOT_SLOT.load(Ordering::Acquire), boot_flags: BOOT_FLAGS.load(Ordering::Acquire),
                boot_epoch: boot_epoch(), jit_image_sha256: [0; 32], $($name),*
            };
            // The initializer type-checks every target against its ABI field. The
            // corresponding veneer above preserves that signature and its arguments.
            $({
                extern "C" { #[link_name = concat!("arm64_pal_", stringify!($name))] fn veneer(); }
                table.$name = unsafe { core::mem::transmute(veneer as unsafe extern "C" fn()) };
            })*
            table
        }
    };
}

pal_table!(
    wx_reserve_unit, wx_protect_rx, wx_retire_unit, icache_sync, vm_map_anon,
    vm_unmap, vm_protect, vm_reserve_arena_4g, heap_alloc, heap_dealloc,
    heap_realloc, thread_spawn, thread_join, thread_detach, thread_current,
    thread_yield, thread_set_name, thread_get_name, thread_kick, thread_is_rt,
    futex_wait, futex_wake, monotonic_ns, getrandom, sample_drain,
    install_fault_hook, console_write, kernel_exit, store_get, store_put,
    store_delete, store_list, store_alloc_ext, store_read_ext, store_find_extent,
    ota_patch_poll, ota_patch_ack, net_rx_frame, net_tx_frame, rt_core_ipi_count,
    free_frames, ota_patch_wait, input_poll_events, net_mac, wall_clock_secs,
    pci_device_count, pci_device_info, pci_config_read32, pci_config_write32, pci_map_bar,
    pci_enable_irq, pci_irq_wait, dma_alloc, dma_free, rt_thread_spawn,
    rt_thread_spawn_pair, rt_thread_stop, rt_thread_join, rt_thread_destroy, rt_kick_watchdog,
    cpu_topology, vm_create, vm_map_mem, vm_vcpu_ctl, vm_vcpu_run, vm_inject_irq, vm_destroy,
    store_write_ext, wall_clock_ns, wall_clock_adjust, wall_clock_info, tpm_transceive,
    usb_audio_list, usb_audio_open, usb_audio_io, usb_audio_close,
    usb_midi_list, usb_midi_recv, usb_midi_send,
    usb_video_list, usb_video_open, usb_video_read_frame, usb_video_close,
    usb_blk_list, usb_blk_read, usb_blk_write,
    usb_serial_list, usb_serial_config, usb_serial_io,
    usb_device_list, usb_device_xfer,
    kernel_self_update_stage, kernel_self_update_kexec, kernel_self_update_commit, kernel_self_update_status,
    thread_set_sched, thread_current_cpu, thread_cpu_ns,
    reboot_mode, boot_notify,
    store_kv_open, store_read_kv_range, vm_map_store_kv, store_kv_close, store_seq, store_source_seq, vm_map_copy, store_put_ident, store_kv_stat,
    vm_freeze, vm_clone, vm_template_drop, vm_mem_read, vm_mem_write,
    sys_telemetry, cpu_core_stats, thread_list_stats,
    home_block_info, home_block_read, home_block_write, home_block_flush,
    pci_parent_index, pci_set_power_state,
    dma_sync,
    store_compare_publish, store_hold, store_release, store_list_holds, store_collect_delete,
    code_publish_sync, code_publish_caps,
    store_delete_prefix,
    vm_mincore,
    store_stage_open,
    store_stage_write,
    store_stage_close,
    net_link_mbps,
    ota_patch_reply,
    h264_encoder_id, h264_encode_dma,
    platform_irq_attach, platform_irq_wait, platform_irq_ack, lease_submit, lease_return,
    clock_page_info, rt_channel_try_submit, rt_channel_poll,
);
use super::update::{kernel_self_update_commit, kernel_self_update_kexec, kernel_self_update_stage, kernel_self_update_status};

static APP_FIRST_FRAME_SEEN: AtomicBool = AtomicBool::new(false);
static APP_VERIFIED: AtomicBool = AtomicBool::new(false);
static APP_UNHEALTHY: AtomicBool = AtomicBool::new(false);

pub(super) fn app_first_frame_seen() -> bool { APP_FIRST_FRAME_SEEN.load(Ordering::Acquire) }
pub(super) fn app_verified() -> bool { APP_VERIFIED.load(Ordering::Acquire) }
pub(super) fn app_unhealthy() -> bool { APP_UNHEALTHY.load(Ordering::Acquire) }
#[cfg(not(feature = "board-apple"))]
pub(super) fn or_boot_flags(mask: u32) { BOOT_FLAGS.fetch_or(mask & !BOOT_FLAG_HW_CSPRNG, Ordering::AcqRel); }
#[cfg(not(feature = "board-apple"))]
pub(super) fn wall_clock_secs_kernel() -> u64 { wall_clock_secs() }

/// An update build stands in for the app these boards' watchdogs wait for. The RK3399's is fed by
/// its OTA responder, app or not.
fn update_build_progress() {
    #[cfg(feature = "board-apple")]
    super::apple_boot::apple_wdt::ui_progress();
    #[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
    super::rk3399_boot::boot_progress();
}

extern "C" fn boot_notify(event: u32) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    match event {
        BOOT_NOTIFY_APP_FIRST_FRAME => {
            if !APP_FIRST_FRAME_SEEN.swap(true, Ordering::AcqRel) {
                boot_prof::mark("first_frame");
                boot_prof::dump_at_first_frame();
            }
        }
        BOOT_NOTIFY_APP_VERIFIED => APP_VERIFIED.store(true, Ordering::Release),
        BOOT_NOTIFY_APP_EXITED | BOOT_NOTIFY_APP_FAILED => APP_UNHEALTHY.store(true, Ordering::Release),
        BOOT_NOTIFY_UPDATE_BUILDING => {
            let trial = BOOT_FLAGS.load(Ordering::Acquire) & BOOT_FLAG_TRIAL_BOOT != 0;
            if update_build_feeds_watchdog(trial, app_first_frame_seen(), app_unhealthy()) { update_build_progress(); }
        }
        _ => return -EINVAL,
    }
    0
}

extern "C" fn reboot_mode(mode: u32) -> i32 {
    if thread_is_rt() != 0 { return -1; }
    Board::reboot(mode, BOOT_FLAGS.load(Ordering::Acquire))
}

static BOOT_SLOT: AtomicU32 = AtomicU32::new(0);
static BOOT_FLAGS: AtomicU32 = AtomicU32::new(0);

#[cfg(any(feature = "board-rk3399", feature = "board-apple"))]
pub(super) fn hw_csprng_ready() -> bool {
    BOOT_FLAGS.load(Ordering::Acquire) & BOOT_FLAG_HW_CSPRNG != 0
}

pub(super) fn set_boot_identity(slot: u32, flags: u32) {
    BOOT_SLOT.store(slot, Ordering::Release);
    // What this kernel found out about its own hardware: a boot identity neither asserts nor clears it.
    const HARDWARE_FLAGS: u32 = BOOT_FLAG_HW_CSPRNG | BOOT_FLAG_H264_ENCODER;
    BOOT_FLAGS.update(Ordering::AcqRel, Ordering::Acquire, |old| (old & HARDWARE_FLAGS) | (flags & !HARDWARE_FLAGS));
}

static BOOT_RAM: AtomicU64 = AtomicU64::new(0);
static BOOT_EPOCH: AtomicU64 = AtomicU64::new(0);

pub(super) fn boot_epoch() -> u64 {
    BOOT_EPOCH.load(Ordering::Acquire)
}
pub fn init(ram: u64, epoch: u64) {
    reseed(&mut crate::entropy::RNG.lock());
    const RT_POOL_ALLOC_ORDER: usize = mm_heap::order_for(RT_POOL_BYTES, mm_heap::PAGE);
    if let Some(pa) = mm_heap::alloc_frames(RT_POOL_ALLOC_ORDER) {
        let base = mmu::phys_to_virt(pa);
        unsafe { ptr::write_bytes(base as *mut u8, 0, RT_POOL_BYTES) };
        let pages: [_; 1 << RT_POOL_ORDER] = core::array::from_fn(|i| VirtAddr(base + i as u64 * PAGE));
        RT_POOL.lock().prepopulate_rt_pool(&pages);
        RT_POOL_BASE.store(base, Ordering::Release);
    }
    BOOT_RAM.store(ram, Ordering::Relaxed);
    BOOT_EPOCH.store(epoch, Ordering::Release);
}

pub(super) fn read_store_value(s: &mut Store<'_, StoreDev>, key: &[u8]) -> Result<Vec<u8>, HalError> {
    let n = usize::try_from(s.stat_kv(key)?.ok_or(HalError::NotFound)?.byte_len).map_err(|_| HalError::Corrupt)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(n).map_err(|_| HalError::OutOfMemory)?;
    bytes.resize(n, 0);
    if s.get_kv(key, &mut bytes)? != n { return Err(HalError::Corrupt); }
    Ok(bytes)
}

#[cfg(not(feature = "board-apple"))]
pub use super::jit_image_load::start_jit_host_from_store;
