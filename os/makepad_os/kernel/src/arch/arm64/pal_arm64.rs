//! The arm64 `KernelPalTable`: the kernel services the resident JIT image calls, as plain
//! function pointers. Memory (dual-view W^X code units, demand-paged anonymous memory, DMA),
//! the boot store, scheduling and raw Ethernet are shared by all resident threads.
//!
//! Every region is demand-paged: its frames come in the data or instruction abort of the first
//! touch (`try_fault_hook`), zeroed. A code unit's frame is mapped twice: read+execute (or what
//! `wx_protect_rx` set) at its address, read+write `WX_ALIAS_DELTA` above it; never both at one
//! address.

use super::rk3399_boot::{with_store, StoreDev};
use super::sched_arm64::KMutex;
use super::vectors::uaccess::{guest_range_ok, try_copy_from_guest, try_copy_to_guest};
use makepad_os_core::store::{ExtentEntry, Store, STORE_BLOCK_SIZE, STORE_MAX_KEY_LEN};
use super::vectors::{self, SavedFaultFrame, TrapFrame, FAULT_STACK_HEADROOM, SAVED_FAULT_FRAME_SIZE};
use super::{mm_heap, mmu, ota_safe, psci, sched_arm64, timer, uart8250};
use makepad_os_core::elf::{ElfTlsInfo, ParsedElf64, EM_AARCH64, PF_W, PF_X};
use alloc::alloc::{alloc_zeroed, dealloc, realloc, Layout};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ptr;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use makepad_os_core::abi::*;
use makepad_os_core::wall_clock::*;
use makepad_os_rk3399_soc::{i2c::I2c, rk808_rtc};
use makepad_os_core::ota::OtaPatchMeta;
use makepad_os_core::arm64::PteFlags;
use makepad_os_core::hal::HalError;
use makepad_os_core::lockdep::rank;
use makepad_os_core::sync::{IrqGuard, IrqSpinLock, RankedIrqSpinLock, LOCK_FLAG_NO_ALLOC, LOCK_FLAG_RT_SAFE};
use makepad_os_usb_class::raw as usb_raw;
use super::dwc3_usb::Arm64UsbPlatform as UsbPlatform;

const PAGE: u64 = 4096;
const BLOCK_2M: u64 = 2 << 20;

const EFAULT: i32 = 14;
const _: () = assert!(vectors::uaccess::EFAULT == -EFAULT);
const EXT_IO_CHUNK: usize = 64 << 10;
const _: () = assert!(EXT_IO_CHUNK % STORE_BLOCK_SIZE == 0);

const ENOENT: i32 = 2;
const EIO: i32 = 5;
const ENOMEM: i32 = 12;
const EEXIST: i32 = 17;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const ENOSPC: i32 = 28;
const ENOSYS: i32 = 38;

fn errno(e: HalError) -> i32 {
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

// --- regions -------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// `PAL_PROT_*` of anonymous memory.
    Anon(u32),
    /// The code part of a unit: its view's protection (0 none, 1 read-only, 2 read+execute).
    Code(u8),
    /// The write alias of a unit's code part.
    Alias { rest: u64 },
    UnitData { unit: u64 },
    Stack,
    Image(u32),
}

#[derive(Clone, Copy, Debug)]
struct Region {
    base: u64,
    len: u64,
    kind: Kind,
}

/// Lock order: `REGIONS -> {HEAP, mmu::LOCK} -> BUDDY`. Taken only through `lock_regions`.
static REGIONS: IrqSpinLock<Vec<Region>, super::Arm64> = IrqSpinLock::new(Vec::new());
/// The core holding `REGIONS`, `u32::MAX` when none. A fault this core takes while it holds
/// the lock (a recursive `page_in`) panics with a report instead of spinning on itself.
static REGIONS_OWNER: AtomicU32 = AtomicU32::new(u32::MAX);

/// `REGIONS` held, with `REGIONS_OWNER` set to this core and IRQs+FIQs masked throughout.
struct RegionsGuard {
    guard: Option<IrqGuard<'static, Vec<Region>, super::Arm64>>,
    saved: usize,
}

impl core::ops::Deref for RegionsGuard {
    type Target = Vec<Region>;
    fn deref(&self) -> &Vec<Region> {
        self.guard.as_deref().unwrap()
    }
}

impl core::ops::DerefMut for RegionsGuard {
    fn deref_mut(&mut self) -> &mut Vec<Region> {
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

fn lock_regions() -> RegionsGuard {
    lock_regions_checked(None)
}
static NEXT_UNIT: AtomicU64 = AtomicU64::new(VA_JIT_RX_BASE);
static NEXT_MMAP: AtomicU64 = AtomicU64::new(VA_MMAP_BASE);
static NEXT_ARENA: AtomicU64 = AtomicU64::new(VA_SFI_BASE);

fn page_span(addr: u64, len: usize) -> Option<(u64, u64)> {
    if len == 0 { return None; }
    let base = addr & !(PAGE - 1);
    let end = addr.checked_add(len as u64)?.checked_next_multiple_of(PAGE)?;
    (end > base).then_some((base, end - base))
}

fn anon_flags(prot: u32) -> Option<PteFlags> {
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

fn find(regions: &[Region], va: u64) -> Option<Region> {
    regions.iter().copied().find(|r| va >= r.base && va - r.base < r.len)
}

/// Splits the regions at `at` so a range can change on its own.
fn split_at(regions: &mut Vec<Region>, at: u64) {
    if let Some(i) = regions.iter().position(|r| at > r.base && at - r.base < r.len) {
        let r = regions[i];
        regions[i].len = at - r.base;
        regions.push(Region { base: at, len: r.base + r.len - at, kind: r.kind });
    }
}

/// Unmaps every page of `[base, base + len)` and frees the frames the mappings own.
fn release_pages(base: u64, len: u64) {
    mmu::unmap_range_batched(base, len, |pa| mm_heap::free_frames(pa, 0));
}

/// Demand paging: maps a zeroed frame at the page of `va` if a region holds it. `false` if no
/// region does, or the access is not one the region allows.
fn page_in(va: u64, write: bool, exec: bool) -> bool {
    let regions = lock_regions_checked(Some((va, write, exec)));
    let Some(r) = find(&regions, va) else { return false };
    let page = va & !(PAGE - 1);
    // The two views of a code page share one frame.
    let (rx_va, flags_rx, alias_va) = match r.kind {
        Kind::UnitData { .. } => {
            if exec { return false; }
            (page, Some(PteFlags::JitRw), None)
        }
        Kind::Stack => {
            if exec || page < r.base + STACK_GUARD { return false; }
            (page, Some(PteFlags::JitRw), None)
        }
        Kind::Image(prot) | Kind::Anon(prot) => {
            let Some(f) = anon_flags(prot) else { return false };
            if (write && !f.writable()) || (exec && !f.executable()) {
                return false;
            }
            (page, Some(f), None)
        }
        Kind::Code(prot) => {
            let f = code_flags(prot);
            if write || f.is_none() || (exec && !f.is_some_and(|f| f.executable())) {
                return false;
            }
            (page, f, Some(page + WX_ALIAS_DELTA))
        }
        Kind::Alias { .. } => {
            if exec {
                return false;
            }
            let rx = page - WX_ALIAS_DELTA;
            let prot = match find(&regions, rx).map(|r| r.kind) {
                Some(Kind::Code(p)) => p,
                _ => return false,
            };
            (rx, code_flags(prot), Some(page))
        }
    };
    // The permanent write alias owns each code frame, even when the executable
    // view temporarily has protection NONE. Only ordinary mappings own themselves.
    let owner = alias_va.unwrap_or(rx_va);
    let pa = match mmu::translate(owner) {
        Some(pa) => pa,
        None => {
            let Some(pa) = mm_heap::alloc_frames(0) else { return false };
            unsafe { core::ptr::write_bytes(mmu::phys_to_virt(pa) as *mut u8, 0, PAGE as usize) };
            let flags = if alias_va.is_some() { PteFlags::JitRw } else { flags_rx.unwrap() };
            if mmu::map_page_owned(owner, pa, flags, true).is_err() {
                mm_heap::free_frames(pa, 0);
                return false;
            }
            pa
        }
    };
    if let (Some(_), Some(flags)) = (alias_va, flags_rx) {
        if mmu::translate(rx_va).is_none() && mmu::map_page(rx_va, pa, flags).is_err() { return false; }
    }
    true
}

const STACK_GUARD: u64 = 64 << 10;

/// Includes an unmapped guard at the low end. The address range can be reused only
/// after the dispatcher has returned to its permanent stack and dropped the thread.
pub(super) struct StackMapping { base: u64, len: u64 }
impl StackMapping {
    pub fn new(size: usize, commit: bool) -> Option<Self> {
        let len = (size as u64).checked_next_multiple_of(PAGE)?.checked_add(STACK_GUARD)?;
        let mut regions = lock_regions();
        let mut base = VA_STACK_BASE;
        loop {
            let end = base.checked_add(len)?;
            if end > VA_HEAP_BASE { return None; }
            match regions.iter().find(|r| r.base < end && base < r.base + r.len) {
                Some(r) => base = r.base + r.len,
                None => break,
            }
        }
        regions.try_reserve(1).ok()?;
        regions.push(Region { base, len, kind: Kind::Stack });
        drop(regions);
        let stack = Self { base, len };
        if commit {
            for va in (stack.lo()..stack.hi()).step_by(PAGE as usize) {
                if !page_in(va, true, false) { return None; }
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
        release_pages(self.lo(), self.hi() - self.lo());
        regions.retain(|r| !(r.base == self.base && r.kind == Kind::Stack));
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
    let Some(code) = (code_len as u64).checked_next_multiple_of(PAGE) else { return 0 };
    let Some(rest) = (rest_len as u64).checked_next_multiple_of(PAGE) else { return 0 };
    let Some(total) = code.checked_add(rest) else { return 0 };
    if total == 0 {
        return 0;
    }
    let mut base;
    loop {
        let next = NEXT_UNIT.load(Ordering::Acquire);
        if at_hint != 0 && (at_hint % PAGE != 0 || at_hint < next) { return 0; }
        base = if at_hint != 0 { at_hint } else { next.next_multiple_of(BLOCK_2M) };
        let Some(end) = base.checked_add(total) else { return 0 };
        if end > VA_JIT_RX_BASE + WX_ALIAS_DELTA {
            return 0;
        }
        if NEXT_UNIT.compare_exchange(next, end, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            break;
        }
    }
    let mut regions = lock_regions();
    if code != 0 {
        regions.push(Region { base, len: code, kind: Kind::Code(2) });
        regions.push(Region { base: base + WX_ALIAS_DELTA, len: code, kind: Kind::Alias { rest } });
    }
    if rest != 0 {
        regions.push(Region { base: base + code, len: rest, kind: Kind::UnitData { unit: base } });
    }
    drop(regions);
    if !out_rw_alias.is_null() {
        // SAFETY: the caller's out pointer.
        unsafe { out_rw_alias.write(base + WX_ALIAS_DELTA) };
    }
    base
}

extern "C" fn wx_protect_rx(rx_addr: u64, len: usize, prot: u8) -> i32 {
    if prot > 2 {
        return -EINVAL;
    }
    let Some((base, len)) = page_span(rx_addr, len) else { return -EINVAL };
    let mut regions = lock_regions();
    // The whole range must be code.
    let mut va = base;
    while va < base + len {
        match find(&regions, va) {
            Some(r) if matches!(r.kind, Kind::Code(_)) => va = r.base + r.len,
            _ => return -EINVAL,
        }
    }
    split_at(&mut regions, base);
    split_at(&mut regions, base + len);
    for r in regions.iter_mut().filter(|r| r.base >= base && r.base < base + len) {
        r.kind = Kind::Code(prot);
    }
    mmu::protect_range_batched(base, len, code_flags(prot), |pa| mm_heap::free_frames(pa, 0))
        .map_or_else(|e| -errno(e), |()| 0)
}

extern "C" fn wx_retire_unit(rx_base: u64, code_len: usize, rest_len: usize) {
    let Some(code) = (code_len as u64).checked_next_multiple_of(PAGE) else { return };
    let Some(rest) = (rest_len as u64).checked_next_multiple_of(PAGE) else { return };
    let Some(total) = code.checked_add(rest) else { return };
    if rx_base < VA_JIT_RX_BASE || rx_base.checked_add(total).is_none_or(|end| end > VA_JIT_RW_BASE) { return; }
    let alias = rx_base + WX_ALIAS_DELTA;
    let mut regions = lock_regions();
    let matches_unit = if code != 0 {
        regions.iter().any(|r| r.base == alias && r.len == code && r.kind == Kind::Alias { rest })
    } else {
        regions.iter().any(|r| r.base == rx_base && r.len == rest && r.kind == Kind::UnitData { unit: rx_base })
    };
    if !matches_unit { return; }
    regions.retain(|r| !(rx_base..rx_base + total).contains(&r.base) && !(alias..alias + code).contains(&r.base));
    // The code view first (it may or may not own its frame), then the alias.
    release_pages(rx_base, total);
    release_pages(rx_base + WX_ALIAS_DELTA, code);
}

extern "C" fn icache_sync(rx_addr: u64, len: usize) {
    // The writes went through the alias: clean those lines via the direct-map PA (PIPT D-cache,
    // never faults even if the alias VA is concurrently unmapped), then sync the code view's I-cache.
    if len != 0
        && rx_addr >= VA_JIT_RX_BASE
        && rx_addr.checked_add(len as u64).is_some_and(|end| end <= VA_JIT_RW_BASE)
    {
        let alias_start = rx_addr + WX_ALIAS_DELTA;
        let alias_end = alias_start + len as u64;
        let page_base = alias_start & !(PAGE - 1);
        let pages = ((alias_end.next_multiple_of(PAGE) - page_base) / PAGE) as usize;
        mmu::for_each_mapped_page(page_base, pages, |page_va, page_pa| {
            let seg_start = page_va.max(alias_start);
            let seg_end = (page_va + PAGE).min(alias_end);
            if seg_end > seg_start {
                let direct_va = mmu::phys_to_virt(page_pa) + (seg_start - page_va);
                mmu::dcache_clean_range(direct_va, (seg_end - seg_start) as usize);
            }
        });
    }
    mmu::icache_sync_range(rx_addr, len);
}

extern "C" fn vm_map_anon(hint: u64, len: usize, prot: u32, flags: u32) -> u64 {
    let Some((_, len)) = page_span(0, len) else { return 0 };
    if prot & (PAL_PROT_WRITE | PAL_PROT_EXEC) == (PAL_PROT_WRITE | PAL_PROT_EXEC) { return 0; }
    let fixed = flags & (PAL_MAP_FIXED | PAL_MAP_FIXED_NOREPLACE) != 0;
    let mut regions = lock_regions();
    let base = if fixed {
        if hint % PAGE != 0 {
            return 0;
        }
        hint
    } else {
        let Some(stride) = len.checked_next_multiple_of(BLOCK_2M) else { return 0 };
        let mut candidate = NEXT_MMAP.load(Ordering::Acquire);
        loop {
            let Some(end) = candidate.checked_add(stride) else { return 0 };
            if end > VA_MMAP_END { return 0; }
            if let Some(hit) = regions.iter().find(|r| r.base < candidate + len && candidate < r.base + r.len) {
                let Some(skip) = (hit.base + hit.len).checked_next_multiple_of(BLOCK_2M) else { return 0 };
                candidate = skip.max(end);
                continue;
            }
            NEXT_MMAP.fetch_max(end, Ordering::AcqRel);
            break candidate;
        }
    };
    if !mutable_window(base, len) { return 0; }
    if flags & PAL_MAP_DECOMMIT != 0 {
        if flags & PAL_MAP_FIXED == 0 { return 0; }
        release_pages(base, len);
        return base;
    }
    let overlaps = regions.iter().any(|r| r.base < base + len && base < r.base + r.len);
    if overlaps {
        if flags & PAL_MAP_FIXED == 0 {
            return 0;
        }
        // Replace: drop what was there.
        split_at(&mut regions, base);
        split_at(&mut regions, base + len);
        regions.retain(|r| !(r.base >= base && r.base < base + len));
        release_pages(base, len);
    }
    if fixed && base >= VA_MMAP_BASE && base < VA_MMAP_END {
        if let Some(advance) = (base + len).checked_next_multiple_of(BLOCK_2M) {
            NEXT_MMAP.fetch_max(advance.min(VA_MMAP_END), Ordering::AcqRel);
        }
    }
    regions.push(Region { base, len, kind: Kind::Anon(prot) });
    base
}

extern "C" fn vm_unmap(addr: u64, len: usize) -> i32 {
    let Some((base, len)) = page_span(addr, len) else { return -EINVAL };
    if base != addr || !mutable_window(base, len) { return -EINVAL; }
    let mut regions = lock_regions();
    split_at(&mut regions, base);
    split_at(&mut regions, base + len);
    regions.retain(|r| !(r.base >= base && r.base < base + len && matches!(r.kind, Kind::Anon(_))));
    release_pages(base, len);
    0
}

extern "C" fn vm_protect(addr: u64, len: usize, prot: u32) -> i32 {
    let Some((base, len)) = page_span(addr, len) else { return -EINVAL };
    if base != addr || prot & (PAL_PROT_WRITE | PAL_PROT_EXEC) == (PAL_PROT_WRITE | PAL_PROT_EXEC) { return -EINVAL; }
    if (VA_JIT_RX_BASE..VA_JIT_RW_BASE).contains(&base) {
        if prot & PAL_PROT_WRITE != 0 { return -EINVAL; }
        let view = if prot & PAL_PROT_EXEC != 0 { 2 } else { u8::from(prot & PAL_PROT_READ != 0) };
        return wx_protect_rx(base, len as usize, view);
    }
    if !mutable_window(base, len) { return -EINVAL; }
    let mut regions = lock_regions();
    let mut at = base;
    while at < base + len {
        let Some(r) = find(&regions, at).filter(|r| matches!(r.kind, Kind::Anon(_))) else { return -EINVAL };
        at = r.base + r.len;
    }
    split_at(&mut regions, base);
    split_at(&mut regions, base + len);
    for r in regions.iter_mut().filter(|r| r.base >= base && r.base < base + len) { r.kind = Kind::Anon(prot); }
    mmu::protect_range_batched(base, len, anon_flags(prot), |pa| mm_heap::free_frames(pa, 0))
        .map_or_else(|e| -errno(e), |()| 0)
}

extern "C" fn vm_reserve_arena_4g() -> u64 {
    // A 4 GiB arena, demand-paged read+write, at an 8 GiB stride: guards on both sides.
    let Ok(base) = NEXT_ARENA.try_update(Ordering::AcqRel, Ordering::Acquire, |base| {
        base.checked_add(SFI_ARENA_STRIDE).filter(|end| *end <= VA_DOM_STATIC_BASE)
    }) else { return 0 };
    lock_regions().push(Region { base, len: SFI_ARENA_SIZE, kind: Kind::Anon(PAL_PROT_READ | PAL_PROT_WRITE) });
    base
}

// --- the heap ----------------------------------------------------------------------------------------

// Use the same precommitted 64-page HardRt slab budget as the x86 PAL. RT
// allocations and cross-core frees never grow it or enter the ordinary heap.
use makepad_os_core::{hal::VirtAddr, slab::{class_for, pool_of, PoolKind, RemoteFreeStacks, SlabPageSource, SlabPool, SLAB_CLASS_COUNT}};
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

fn inside_rt_pool(ptr: *mut u8) -> bool {
    let base = RT_POOL_BASE.load(Ordering::Acquire);
    base != 0 && (ptr as u64).wrapping_sub(base) < RT_POOL_BYTES as u64
}

fn layout(size: usize, align: usize) -> Option<Layout> {
    Layout::from_size_align(size.max(1), align.max(1)).ok()
}

extern "C" fn heap_alloc(size: usize, align: usize) -> *mut u8 {
    let Some(l) = layout(size, align) else { return ptr::null_mut() };
    if thread_is_rt() == 0 { return unsafe { alloc_zeroed(l) }; }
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
    unsafe { ptr::write_bytes(slot, 0, l.size()) };
    slot
}

extern "C" fn heap_dealloc(ptr: *mut u8, size: usize, align: usize) {
    if inside_rt_pool(ptr) {
        if thread_is_rt() == 0 {
            let Some((PoolKind::HardRt, class)) = (unsafe { pool_of::<4096>(ptr) }) else { return };
            unsafe { RT_REMOTE_FREE.push(class, ptr) };
        } else {
            unsafe { RT_POOL.lock().free_slot(ptr as usize, &mut FixedPages) };
        }
        return;
    }
    if let (false, Some(l)) = (ptr.is_null(), layout(size, align)) {
        // SAFETY: the caller's block from `heap_alloc` with this layout.
        unsafe { dealloc(ptr, l) }
    }
}

extern "C" fn heap_realloc(ptr: *mut u8, old_size: usize, align: usize, new_size: usize) -> *mut u8 {
    if ptr.is_null() {
        return heap_alloc(new_size, align);
    }
    if inside_rt_pool(ptr) || thread_is_rt() != 0 {
        let new = heap_alloc(new_size, align);
        if !new.is_null() {
            unsafe { ptr::copy_nonoverlapping(ptr, new, old_size.min(new_size)) };
            heap_dealloc(ptr, old_size, align);
        }
        return new;
    }
    // SAFETY: as above.
    layout(old_size, align).map_or(core::ptr::null_mut(), |l| unsafe { realloc(ptr, l, new_size.max(1)) })
}

// --- threads and clocks ---------------------------------------------------------------------------

static IMAGE_TLS: KMutex<ElfTlsInfo, { rank::KMUTEX_DMA }> = KMutex::new(ElfTlsInfo::NONE);
// The guest's futex entries guard every user-word read; kernel callers use `sched_arm64::futex_*`.
use sched_arm64::{futex_wait_user as futex_wait, futex_wake_user as futex_wake, rt_kick_watchdog, rt_thread_destroy, rt_thread_join, rt_thread_stop,
    thread_cpu_ns, thread_current, thread_current_cpu, thread_detach, thread_get_name, thread_is_rt, thread_join, thread_kick,
    thread_set_name, thread_set_sched, yield_now as thread_yield};

extern "C" fn thread_spawn(entry: extern "C" fn(*mut u8), arg: *mut u8, stack: usize, detached: u32) -> u64 {
    let tls = *IMAGE_TLS.lock();
    sched_arm64::spawn_jit_thread(entry, arg, stack, detached != 0, &tls).unwrap_or(0)
}

extern "C" fn monotonic_ns() -> u64 {
    timer::monotonic_ns()
}

static RNG: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

/// Not cryptographic: the counter's jitter stirred through splitmix64. The RK3399's crypto
/// block has a true RNG; a driver for it replaces this.
extern "C" fn getrandom(dst: *mut u8, len: usize) -> usize {
    for i in 0..len {
        let s = RNG.fetch_add(0x9E37_79B9_7F4A_7C15 ^ timer::counter(), Ordering::Relaxed);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        // SAFETY: the caller's buffer of `len` bytes.
        unsafe { dst.add(i).write((z ^ (z >> 31)) as u8) };
    }
    len
}
extern "C" fn sample_drain(_tid: u64, _out: *mut [u64; 2], _cap: usize) -> usize {
    0
}

// --- faults, console, exit ------------------------------------------------------------------------------

static FAULT_HOOK: AtomicUsize = AtomicUsize::new(0);

extern "C" fn install_fault_hook(cb: PalFaultHandler) {
    FAULT_HOOK.store(cb as usize, Ordering::Release);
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
    static PARKED: AtomicU32 = AtomicU32::new(0);
    kprintln!("[pal] the image exited with {} (keeping MakepadOS OTA + hotload live)", code);
    loop {
        sched_arm64::futex_wait(PARKED.as_ptr(), 0, -1);
    }
}

/// From the vectors: demand paging for the regions above, then the image's fault hook for a
/// fault in its own code (lower half). `true`: handled, return to the frame.
pub fn try_fault_hook(frame: &mut TrapFrame, kind: u64) -> bool {
    let ec = frame.esr >> 26;
    let iss = frame.esr & 0x1FF_FFFF;
    let is_abort = matches!(ec, 0x20 | 0x21 | 0x24 | 0x25);
    if is_abort && frame.far >> 48 == 0 {
        let dfsc = iss & 0x3F;
        let translation = matches!(dfsc, 0x04..=0x07);
        let write = matches!(ec, 0x24 | 0x25) && iss & (1 << 6) != 0;
        let exec = matches!(ec, 0x20 | 0x21);
        if translation && page_in(frame.far, write, exec) {
            return true;
        }
    }
    let vector = match ec {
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
/// stack and rewrites `frame` so the `eret` enters `mkp_arm64_fault_trampoline` there, in EL1t
/// with IRQs and FIQs enabled. `false`: no hook, not guest code, or no room on that stack.
pub fn redirect_to_fault_hook(frame: &mut TrapFrame, vector: u64, kind: u64) -> bool {
    let hook = FAULT_HOOK.load(Ordering::Acquire);
    // Guest code only: the lower half, in exactly EL1t (SP_EL0).
    if hook == 0 || frame.elr >> 48 != 0 || (frame.spsr & 0x1F) != 0x04 { return false; }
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
        ctx: FaultContext { vector, error_code: frame.esr, cr2: frame.far, rip: frame.elr, rsp: frame.sp_el0, rbp: frame.x[29], rdi: frame.x[0], rsi: frame.x[1] },
        hook: hook as u64,
        kind,
    };
    // SAFETY: `target` is 16-byte aligned inside the current thread's pre-committed fault
    // stack, which only this thread uses, below every frame a running hook still needs.
    unsafe { (target as *mut SavedFaultFrame).write(saved) };
    frame.x[0] = target;
    frame.sp_el0 = target;
    frame.elr = vectors::fault_trampoline_pc();
    // Keep M[3:0] = EL1t; clear DAIF.I and DAIF.F, IL and SS.
    frame.spsr &= !((0b11 << 6) | (1 << 20) | (1 << 21));
    true
}

// --- the store ---------------------------------------------------------------------------------------

fn staging(len: usize) -> Result<Vec<u8>, HalError> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).map_err(|_| HalError::OutOfMemory)?;
    buf.resize(len, 0);
    Ok(buf)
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
    if key_len == 0 || key_len > STORE_MAX_KEY_LEN { return -i64::from(ENOENT); }
    let mut key_buf = [0; STORE_MAX_KEY_LEN];
    let key_buf = &mut key_buf[..key_len];
    if let Err(e) = unsafe { try_copy_from_guest(key_buf, key as usize) } { return i64::from(e); }
    let result = with_store(|s| {
        let need = s.stat_kv(key_buf)?.ok_or(HalError::NotFound)?.byte_len as usize;
        let mut buf = Vec::new();
        if need != 0 && need <= cap {
            buf = staging(need)?;
            s.get_kv(key_buf, &mut buf)?;
        }
        Ok((need, buf))
    });
    copy_store_result(result, out)
}

extern "C" fn store_put(key: *const u8, key_len: usize, data: *const u8, data_len: usize) -> i32 {
    if key_len == 0 || key_len > STORE_MAX_KEY_LEN { return -EINVAL; }
    if data_len > makepad_os_core::ota::STORE_PUT_MAX_BYTES { return -ENOMEM; }
    let mut key_buf = [0; STORE_MAX_KEY_LEN];
    let key_buf = &mut key_buf[..key_len];
    if let Err(e) = unsafe { try_copy_from_guest(key_buf, key as usize) } { return e; }
    if ota_safe::reserved_key(key_buf) { return -EINVAL; }
    if data_len != 0 && !guest_range_ok(data as usize, data_len) { return -EFAULT; }
    let Ok(mut buf) = staging(data_len) else { return -ENOMEM };
    if let Err(e) = unsafe { try_copy_from_guest(&mut buf, data as usize) } { return e; }
    status(with_store(|s| s.put_kv(key_buf, &buf)))
}

extern "C" fn store_delete(key: *const u8, key_len: usize) -> i32 {
    if key_len == 0 || key_len > STORE_MAX_KEY_LEN { return -EINVAL; }
    let mut key_buf = [0; STORE_MAX_KEY_LEN];
    let key_buf = &mut key_buf[..key_len];
    if let Err(e) = unsafe { try_copy_from_guest(key_buf, key as usize) } { return e; }
    if ota_safe::reserved_key(key_buf) { return -EINVAL; }
    status(with_store(|s| s.delete_kv(key_buf)))
}

extern "C" fn store_list(prefix: *const u8, prefix_len: usize, out: *mut u8, cap: usize) -> i64 {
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

extern "C" fn store_alloc_ext(id: u64, bytes: u64, align_2m: u32, kind: u8, out_lba: *mut u64) -> i32 {
    if !out_lba.is_null() && !guest_range_ok(out_lba as usize, size_of::<u64>()) { return -EFAULT; }
    match with_store(|s| s.alloc_extent(id, bytes, align_2m != 0, kind)) {
        Err(e) => -errno(e),
        Ok(e) if !out_lba.is_null() => unsafe { try_copy_to_guest(out_lba as usize, &e.start_block.to_ne_bytes()) }.err().unwrap_or(0),
        Ok(_) => 0,
    }
}

fn extent_for_io(s: &mut Store<'_, StoreDev>, start: u64, len: usize) -> Result<(ExtentEntry, u64), HalError> {
    let mut found = None;
    s.for_each_extent(|e| {
        if let Some(rel) = start.checked_sub(e.start_block).filter(|&n| n < e.block_count) {
            found = Some((*e, rel));
        }
    })?;
    let (e, rel) = found.ok_or(HalError::NotFound)?;
    if (len / STORE_BLOCK_SIZE) as u64 > e.block_count - rel { return Err(HalError::InvalidArg); }
    Ok((e, rel))
}

extern "C" fn store_read_ext(start_lba: u64, dst: *mut u8, len: usize) -> i32 {
    if len % STORE_BLOCK_SIZE != 0 { return -EINVAL; }
    if len != 0 && !guest_range_ok(dst as usize, len) { return -EFAULT; }
    let Ok(mut buf) = staging(len.min(EXT_IO_CHUNK)) else { return -ENOMEM };
    let mut off = 0;
    loop {
        let n = (len - off).min(buf.len());
        let res = with_store(|s| {
            let (e, rel) = extent_for_io(s, start_lba, len)?;
            s.read_extent(&e, rel + (off / STORE_BLOCK_SIZE) as u64, &mut buf[..n])
        });
        if let Err(e) = res { return -errno(e); }
        if let Err(e) = unsafe { try_copy_to_guest(dst as usize + off, &buf[..n]) } { return e; }
        off += n;
        if off == len { return 0; }
    }
}

extern "C" fn store_find_extent(id: u64, out_lba: *mut u64, out_blocks: *mut u64, out_byte_len: *mut u64) -> i32 {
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

// --- not on this board yet ------------------------------------------------------------------------------

extern "C" fn ota_patch_poll(_meta: *mut OtaPatchMeta, _buf: *mut u8, _cap: usize) -> i64 {
    0
}
extern "C" fn ota_patch_ack(_meta: *const OtaPatchMeta, _status: u16, _detail: u32) -> i32 {
    -(ENODEV)
}
use ota_safe::{net_rx_frame, net_tx_frame, net_mac};
extern "C" fn rt_core_ipi_count() -> u64 {
    (0..super::MAX_CPUS).filter(|&c| psci::role(c) == makepad_os_core::hal::CoreRole::HardRt).map(super::irq::sgi_count).sum()
}
extern "C" fn free_frames() -> u64 {
    mm_heap::free_frame_count()
}
extern "C" fn ota_patch_wait(last_seq: u32, _timeout_ns: i64) -> u32 {
    last_seq
}
extern "C" fn input_poll_events(out: *mut VirtioInputEvent, cap: usize, _timeout_ns: i64) -> i64 {
    if out.is_null() || cap == 0 {
        return 0;
    }
    // SAFETY: caller's output slice of `cap` events.
    let slice = unsafe { core::slice::from_raw_parts_mut(out, cap) };
    super::dho900_hw::poll_input_events(slice) as i64
}
static WALL_CLOCK: AtomicWallClock = AtomicWallClock::new_fallback();
static CLOCK_WRITER: RankedIrqSpinLock<(), super::Arm64, { rank::IRQ_DEV }> = RankedIrqSpinLock::new(());
// Only boot and ordinary PAL threads use I2C0. Keep interrupts enabled during bus transactions.
static RTC: KMutex<Option<I2c<super::rk3399_boot::PhysMmio>>, { rank::KMUTEX_HW_BUS }> = KMutex::new(None);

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

extern "C" fn wall_clock_secs() -> u64 { wall_clock_ns() / NS_PER_SEC }
extern "C" fn wall_clock_ns() -> u64 { WALL_CLOCK.now_ns(timer::monotonic_ns()) }

extern "C" fn wall_clock_info(out: *mut WallClockInfo) -> i32 {
    if out.is_null() || !out.is_aligned() { return -EINVAL; }
    unsafe { out.write(WALL_CLOCK.snapshot(timer::monotonic_ns())) };
    0
}

extern "C" fn wall_clock_adjust(offset: i64, threshold: u64, flags: u32) -> i32 {
    if thread_is_rt() != 0 { return -1; } // EPERM
    let stepped = {
        let _writer = CLOCK_WRITER.lock();
        match WALL_CLOCK.adjust(timer::monotonic_ns(), offset, threshold, flags) {
            Ok(stepped) => stepped,
            Err(e) => return -errno(e),
        }
    };
    if stepped && flags & WALL_ADJ_FLAG_SYNC_RTC != 0 {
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

/// Each entry hands its pointers to `makepad_os_usb_class::raw`, which refuses null or
/// misaligned ones; the image owns the memory it passes, as for every other entry.
macro_rules! usb_pal {
    ($($name:ident($($arg:ident: $t:ty),*) -> $r:ty => $f:ident;)*) => {$(
        extern "C" fn $name($($arg: $t),*) -> $r {
            // SAFETY: the PAL contract, the image passes memory it owns for the counts it gives.
            unsafe { usb_raw::$f::<UsbPlatform>($($arg),*) }
        }
    )*};
}

macro_rules! usb_pal_list {
    ($($name:ident: $t:ty => $f:ident;)*) => {$(
        extern "C" fn $name(out: *mut $t, cap: usize) -> usize {
            // SAFETY: the PAL contract, `out` holds `cap` records.
            unsafe { usb_raw::$f::<UsbPlatform>(out, cap) }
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

usb_pal! {
    usb_audio_open(dev_id: u32, cfg: *const UsbAudioStreamCfg) -> i32 => audio_open;
    usb_audio_io(handle: u32, buf: *mut f32, frames: usize, timeout_ns: i64) -> i64 => audio_io;
    usb_midi_recv(out: *mut UsbMidiEvent, cap: usize, timeout_ns: i64) -> i64 => midi_recv;
    usb_midi_send(port_id: u32, packets: *const [u8; 4], count: usize) -> i64 => midi_send;
    usb_video_open(dev_id: u32, cfg: *const UsbVideoStreamCfg) -> i32 => video_open;
    usb_video_read_frame(handle: u32, meta: *mut UsbVideoFrameMeta, dst: *mut u8, cap: usize, timeout_ns: i64) -> i64 => video_read_frame;
    usb_blk_read(dev_id: u32, start_block: u64, dst: *mut u8, bytes: usize) -> i32 => blk_read;
    usb_blk_write(dev_id: u32, start_block: u64, src: *const u8, bytes: usize, flags: u32) -> i32 => blk_write;
    usb_serial_config(port_id: u32, cfg: *const UsbSerialConfig) -> i32 => serial_config;
    usb_serial_io(port_id: u32, buf: *mut u8, len: usize, flags: u32, timeout_ns: i64) -> i64 => serial_io;
    usb_device_xfer(dev_id: u32, req: *mut UsbXferReq) -> i32 => device_xfer;
}

extern "C" fn usb_audio_close(handle: u32) -> i32 {
    usb_raw::audio_close::<UsbPlatform>(handle)
}

extern "C" fn usb_video_close(handle: u32) -> i32 {
    usb_raw::video_close::<UsbPlatform>(handle)
}
extern "C" fn pci_device_count() -> u32 {
    super::dho900_hw::pci_device_count()
}
extern "C" fn pci_device_info(index: u32, out: *mut PciDeviceDesc) -> i32 {
    if out.is_null() {
        return -EINVAL;
    }
    match super::dho900_hw::pci_device_info(index) {
        Some(desc) => {
            // SAFETY: caller's out pointer.
            unsafe { out.write_unaligned(desc) };
            0
        }
        None => -ENODEV,
    }
}
extern "C" fn pci_config_read32(index: u32, offset: u16, out: *mut u32) -> i32 {
    if out.is_null() {
        return -EINVAL;
    }
    match super::dho900_hw::pci_config_read32(index, offset) {
        Some(v) => {
            // SAFETY: caller's out pointer.
            unsafe { out.write_unaligned(v) };
            0
        }
        None => -ENODEV,
    }
}
extern "C" fn pci_config_write32(index: u32, offset: u16, val: u32) -> i32 {
    if super::dho900_hw::pci_config_write32(index, offset, val) {
        0
    } else {
        -ENODEV
    }
}
extern "C" fn pci_map_bar(index: u32, bar: u8, _wc: u32, va: *mut u64, size: *mut u64) -> i32 {
    if va.is_null() || size.is_null() {
        return -EINVAL;
    }
    match super::dho900_hw::pci_map_bar(index, bar) {
        Some((v, s)) => {
            // SAFETY: caller's out pointers.
            unsafe {
                va.write_unaligned(v);
                size.write_unaligned(s);
            }
            0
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

static DMA: KMutex<Vec<(u64, u64, usize)>, { rank::KMUTEX_DMA }> = KMutex::new(Vec::new()); // (va, pa, order)

extern "C" fn dma_alloc(len: usize, flags: u32, out_va: *mut u64, out_dma: *mut u64) -> i32 {
    if len == 0 || out_va.is_null() || out_dma.is_null() {
        return -EINVAL;
    }
    let order = mm_heap::order_for(len, PAGE as usize);
    let Some(pa) = mm_heap::alloc_frames(order) else { return -ENOMEM };
    if flags & DMA_FLAG_BELOW_4G != 0 && pa + ((PAGE as u64) << order) > 1 << 32 {
        // Every bank of this board is below 4 GiB; anything else is a bug worth refusing.
        mm_heap::free_frames(pa, order);
        return -ENOMEM;
    }
    let bytes = PAGE << order;
    // SAFETY: fresh frames through the direct map, zeroed before the NC alias exists.
    unsafe { core::ptr::write_bytes(mmu::phys_to_virt(pa) as *mut u8, 0, bytes as usize) };
    match mmu::map_dma_nc(pa, bytes) {
        Ok(va) => {
            DMA.lock().push((va, pa, order));
            // SAFETY: the caller's out pointers.
            unsafe {
                out_va.write(va);
                out_dma.write(pa);
            }
            0
        }
        Err(e) => {
            mm_heap::free_frames(pa, order);
            -errno(e)
        }
    }
}

extern "C" fn dma_free(va: u64) -> i32 {
    let found = {
        let mut list = DMA.lock();
        list.iter().position(|d| d.0 == va).map(|i| list.swap_remove(i))
    };
    match found {
        Some((va, pa, order)) => {
            mmu::unmap_dma_nc(va, PAGE << order);
            // Lines the CPU may have fetched speculatively through the direct map are stale.
            mmu::dcache_invalidate_range(mmu::phys_to_virt(pa), (PAGE << order) as usize);
            mm_heap::free_frames(pa, order);
            0
        }
        None => -EINVAL,
    }
}

// --- version 5: Hard-RT threads and the CPU topology -------------------------------------------
// A72 workers own RT entries until destroy releases the core for the next job.

extern "C" fn rt_thread_spawn(cfg: *const RtThreadConfig, entry: extern "C" fn(*mut u8), arg: *mut u8) -> u64 {
    let Some(cfg) = (unsafe { cfg.as_ref() }) else { return 0 };
    let tls = *IMAGE_TLS.lock();
    sched_arm64::spawn_rt(cfg, entry, arg, &tls).unwrap_or(0)
}
extern "C" fn rt_thread_spawn_pair(cfg: *const RtThreadConfig, _e0: extern "C" fn(*mut u8), _a0: *mut u8, _e1: extern "C" fn(*mut u8), _a1: *mut u8, _out: *mut [u64; 2]) -> i32 {
    use makepad_os_core::rt::{RtError, SmtPolicy};
    match unsafe { cfg.as_ref() }.and_then(|cfg| cfg.validate().ok()) {
        Some((SmtPolicy::PairCoRun, _)) => RtError::NoSmtPair.errno(),
        _ => RtError::InvalidConfig.errno(),
    }
}
extern "C" fn cpu_topology(out: *mut CpuTopoEntry, cap: usize) -> usize {
    use makepad_os_core::hal::CoreRole;
    use makepad_os_core::rt::CpuRuntimeState;
    let mut n = 0;
    for (slot, cpu) in psci::CPUS.iter().enumerate().filter(|(_, c)| c.mpidr.load(Ordering::Relaxed) != u64::MAX) {
        if n < cap && !out.is_null() {
            let state = if psci::role(slot) == CoreRole::HardRt { CpuRuntimeState::HardRt } else { CpuRuntimeState::OsJit };
            let online = cpu.online.load(Ordering::Acquire);
            // SAFETY: the caller's buffer of `cap` entries.
            unsafe { out.add(n).write(CpuTopoEntry { core_id: slot as u32, phys_core_id: slot as u32, apic_id: cpu.mpidr.load(Ordering::Relaxed) as u32, smt_idx: 0, core_class: if psci::role(slot) == CoreRole::HardRt { 1 } else { 2 }, state: state as u8, online: online as u8 }) };
        }
        n += 1;
    }
    n
}

// --- version 6: hardware hypervisor (-ENOSYS until EL2) & writable store extents -----------------

extern "C" fn vm_create(_flags: u32, _out_vm_id: *mut u32) -> i32 {
    -ENOSYS
}
extern "C" fn vm_map_mem(_vm_id: u32, _gpa: u64, _len: u64, _flags: u32, _out_host_va: *mut u64) -> i32 {
    -ENOSYS
}
extern "C" fn vm_vcpu_ctl(_vm_id: u32, _vcpu_id: u32, op: u32, arg_ptr: *mut u8, arg_len: usize) -> i32 {
    use makepad_os_core::hv::{HvBackendKind, HvCaps, HV_ABI_VERSION, VCPU_CTL_QUERY_CAPS};
    if op == VCPU_CTL_QUERY_CAPS {
        if arg_ptr.is_null() || arg_len < core::mem::size_of::<HvCaps>() {
            return -EINVAL;
        }
        let caps = HvCaps {
            abi_version: HV_ABI_VERSION,
            backend: HvBackendKind::None as u32,
            max_vcpus: 0,
            max_asid_or_vpid: 0,
            features: 0,
            phys_addr_bits: 40,
            _pad: 0,
        };
        // SAFETY: caller's output pointer verified non-null and sized for HvCaps.
        unsafe { (arg_ptr as *mut HvCaps).write_unaligned(caps) };
        return 0;
    }
    -ENOSYS
}
extern "C" fn vm_vcpu_run(_vm_id: u32, _vcpu_id: u32, _run: *mut VcpuRunState) -> i32 {
    -ENOSYS
}
extern "C" fn vm_inject_irq(_vm_id: u32, _vcpu_id: u32, _irq: *const IrqInject) -> i32 {
    -ENOSYS
}
extern "C" fn vm_destroy(_vm_id: u32) -> i32 {
    -ENOSYS
}
extern "C" fn store_write_ext(start_lba: u64, src: *const u8, len: usize, flush: u32) -> i32 {
    if len % (PAGE as usize) != 0 || (len != 0 && src.is_null()) {
        return -EINVAL;
    }
    if len == 0 { return status(with_store(|s| if flush != 0 { s.flush() } else { Ok(()) })); }
    if !guest_range_ok(src as usize, len) { return -EFAULT; }
    let Ok(mut buf) = staging(len.min(EXT_IO_CHUNK)) else { return -ENOMEM };
    for off in (0..len).step_by(EXT_IO_CHUNK) {
        let n = (len - off).min(buf.len());
        if let Err(e) = unsafe { try_copy_from_guest(&mut buf[..n], src as usize + off) } { return e; }
        if let Err(e) = with_store(|s| {
            let (e, rel) = extent_for_io(s, start_lba, len)?;
            s.write_extent(&e, rel + (off / STORE_BLOCK_SIZE) as u64, &buf[..n])
        }) { return -errno(e); }
    }
    if flush != 0 { status(with_store(|s| s.flush())) } else { 0 }
}

// --- the table --------------------------------------------------------------------------------------------


// Every PAL entry fits the AAPCS64 argument registers. Switch stack banks in an
// assembly veneer before Rust can acquire an allocator, MMU or store lock. A
// page-in on the caller's stack must never recursively acquire one of those locks.
// An entry called from kernel code is already on SP_EL1.
core::arch::global_asm!(r#"
    .text
    .balign 4
arm64_enter_pal:
    mrs x17,spsel
    cbnz x17,1f
    msr spsel,#1
    stp x29,x30,[sp,#-16]!
    blr x16
    ldp x29,x30,[sp],#16
    msr spsel,#0
    ret
1:  br x16
"#);
macro_rules! pal_table {
    ($($name:ident),* $(,)?) => {
        $(core::arch::global_asm!(concat!(".text\n.balign 4\n.global arm64_pal_", stringify!($name),
            "\narm64_pal_", stringify!($name), ":\nadrp x16,{f}\nadd x16,x16,:lo12:{f}\nb arm64_enter_pal"), f = sym $name);)*

        fn build(total_ram_bytes: u64, epoch: u64) -> KernelPalTable {
            let (fb, fb_va) = super::dho900_display::fb_info();
            let mut table = KernelPalTable {
                magic: KERNEL_PAL_MAGIC, version: KERNEL_PAL_VERSION,
                cpu_count: psci::online_count() as u32, page_size: PAGE, total_ram_bytes,
                jit_eh_frame_hdr_va: 0, jit_eh_frame_hdr_len: 0,
                jit_image_base: 0, jit_image_len: 0, fb, fb_va,
                jit_phdrs_va: 0, jit_phdrs_count: 0, jit_phdrs_entsize: 0,
                boot_slot: BOOT_SLOT.load(Ordering::Acquire), boot_flags: BOOT_FLAGS.load(Ordering::Acquire),
                boot_epoch: epoch, $($name),*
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
);
use ota_safe::{kernel_self_update_commit, kernel_self_update_kexec, kernel_self_update_stage, kernel_self_update_status};

static BOOT_SLOT: AtomicU32 = AtomicU32::new(0);
static BOOT_FLAGS: AtomicU32 = AtomicU32::new(0);

pub(super) fn set_boot_identity(slot: u32, flags: u32) {
    BOOT_SLOT.store(slot, Ordering::Release);
    BOOT_FLAGS.store(flags, Ordering::Release);
}

static BOOT_RAM: AtomicU64 = AtomicU64::new(0);
static BOOT_EPOCH: AtomicU64 = AtomicU64::new(0);

pub(super) fn boot_epoch() -> u64 {
    BOOT_EPOCH.load(Ordering::Acquire)
}
/// The resident JIT host: `HOST_TID_NONE`, `HOST_TID_STARTING` while one launch owns the slot,
/// then its first thread's id. Lockless, so no lock is held across the launch's waits.
const HOST_TID_NONE: u64 = 0;
const HOST_TID_STARTING: u64 = u64::MAX;
static HOST_TID_STATE: AtomicU64 = AtomicU64::new(HOST_TID_NONE);

pub fn init(ram: u64, epoch: u64) {
    if let Some(pa) = mm_heap::alloc_frames(RT_POOL_ORDER) {
        let base = mmu::phys_to_virt(pa);
        unsafe { ptr::write_bytes(base as *mut u8, 0, RT_POOL_BYTES) };
        let pages: [_; 1 << RT_POOL_ORDER] = core::array::from_fn(|i| VirtAddr(base + i as u64 * PAGE));
        RT_POOL.lock().prepopulate_rt_pool(&pages);
        RT_POOL_BASE.store(base, Ordering::Release);
    }
    BOOT_RAM.store(ram, Ordering::Relaxed);
    BOOT_EPOCH.store(epoch, Ordering::Release);
}

pub fn read_store_value(key: &[u8]) -> Result<Vec<u8>, HalError> {
    with_store(|s| {
        let n = usize::try_from(s.stat_kv(key)?.ok_or(HalError::NotFound)?.byte_len).map_err(|_| HalError::Corrupt)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(n).map_err(|_| HalError::OutOfMemory)?;
        bytes.resize(n, 0);
        if s.get_kv(key, &mut bytes)? != n { return Err(HalError::Corrupt); }
        Ok(bytes)
    })
}

pub fn start_jit_host_from_store(key: &[u8]) -> Result<u64, &'static str> {
    let name = makepad_os_core::ota::store_key(key).ok_or("invalid JIT store key")?;
    let image = read_store_value(key).map_err(|e| match e {
        HalError::NotFound => "JIT image absent", HalError::OutOfMemory => "no memory for JIT image",
        _ => "cannot read JIT image",
    })?;
    start_jit_host_from_bytes(&image, name)
}

// Private until the first thread is published. Drop rolls back only mappings made
// by this attempt. Collisions with an early identity block must never unmap it.
struct ImageMapping {
    base: u64,
    mapped: u64,
}

impl Drop for ImageMapping {
    fn drop(&mut self) {
        let mut regions = lock_regions();
        release_pages(self.base, self.mapped);
        regions.retain(|r| !(r.base == self.base && matches!(r.kind, Kind::Image(_))));
    }
}

pub fn start_jit_host_from_bytes(elf: &[u8], source: &str) -> Result<u64, &'static str> {
    if HOST_TID_STATE
        .compare_exchange(HOST_TID_NONE, HOST_TID_STARTING, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err("resident JIT is already running");
    }
    /// Gives the slot back on a failed launch. Declared before `mappings`, so on an error
    /// return the partial `ImageMapping`s are unmapped (under `REGIONS`) before the slot frees.
    struct HostLaunchGuard(bool);
    impl Drop for HostLaunchGuard {
        fn drop(&mut self) {
            if self.0 {
                HOST_TID_STATE.store(HOST_TID_NONE, Ordering::Release);
            }
        }
    }
    let mut launch_guard = HostLaunchGuard(true);
    let parsed = ParsedElf64::parse_in_range(elf, EM_AARCH64, VA_JIT_HOST_BASE, VA_JIT_HOST_END)
        .map_err(|_| "invalid static AArch64 JIT image")?;
    if parsed.entry_va & 3 != 0 { return Err("unaligned AArch64 entry"); }
    let phoff = u64::from_le_bytes(elf[32..40].try_into().unwrap()) as usize;
    let entsize = u16::from_le_bytes(elf[54..56].try_into().unwrap()) as usize;
    let count = u16::from_le_bytes(elf[56..58].try_into().unwrap()) as usize;
    let mut headers = Vec::<u64>::new();
    headers.try_reserve_exact(count * entsize / 8).map_err(|_| "no memory for program headers")?;
    for word in elf[phoff..phoff + count * entsize].chunks_exact(8) {
        headers.push(u64::from_le_bytes(word.try_into().unwrap()));
    }

    let mut mappings = Vec::new();
    mappings.try_reserve_exact(parsed.segment_count).map_err(|_| "no memory for image mappings")?;
    for seg in parsed.segments() {
        let lo = seg.aligned_vaddr(PAGE);
        let hi = (seg.vaddr + seg.memsz).next_multiple_of(PAGE);
        let prot = PAL_PROT_READ | if seg.flags & PF_X != 0 { PAL_PROT_EXEC } else if seg.flags & PF_W != 0 { PAL_PROT_WRITE } else { 0 };
        let flags = anon_flags(prot).unwrap();
        let file_end = seg.vaddr + seg.filesz;
        {
            let mut regions = lock_regions();
            if regions.iter().any(|r| r.base < hi && lo < r.base + r.len)
                || (lo..hi).step_by(PAGE as usize).any(|p| mmu::translate(p).is_some()) {
                return Err("JIT image overlaps an existing mapping");
            }
            regions.try_reserve(1).map_err(|_| "no memory for image reservation")?;
            regions.push(Region { base: lo, len: hi - lo, kind: Kind::Image(prot) });
        }
        mappings.push(ImageMapping { base: lo, mapped: 0 });
        if seg.filesz == 0 { continue; }
        for page in (lo..file_end).step_by(PAGE as usize) {
            let pa = mm_heap::alloc_frames(0).ok_or("no frame for JIT image")?;
            let alias = mmu::phys_to_virt(pa);
            let start = page.max(seg.vaddr);
            let n = (file_end.min(page + PAGE) - start) as usize;
            unsafe {
                core::ptr::write_bytes(alias as *mut u8, 0, PAGE as usize);
                core::ptr::copy_nonoverlapping(elf.as_ptr().add((seg.offset + start - seg.vaddr) as usize),
                    (alias + start - page) as *mut u8, n);
            }
            if mmu::map_page_owned(page, pa, flags, true).is_err() {
                mm_heap::free_frames(pa, 0);
                return Err("cannot map JIT image");
            }
            mappings.last_mut().unwrap().mapped += PAGE;
            if flags.executable() {
                mmu::dcache_clean_range(alias, PAGE as usize);
                mmu::icache_sync_range(page, PAGE as usize);
            }
        }
    }

    let base = parsed.segments().iter().map(|s| s.vaddr).min().unwrap();
    let end = parsed.segments().iter().map(|s| s.vaddr + s.memsz).max().unwrap();
    let mut table = Box::new(build(BOOT_RAM.load(Ordering::Acquire), BOOT_EPOCH.load(Ordering::Acquire)));
    table.jit_image_base = base;
    table.jit_image_len = end - base;
    table.jit_eh_frame_hdr_va = parsed.eh_frame_hdr_va;
    table.jit_eh_frame_hdr_len = parsed.eh_frame_hdr_len;
    table.jit_phdrs_va = headers.as_ptr() as u64;
    table.jit_phdrs_count = count as u32;
    table.jit_phdrs_entsize = entsize as u32;
    // Wait for parallel touch + PCIe BAR0/BAR1 discovery (if still running) right before launching
    // the app entry thread so `dho900_bridge` immediately sees Xilinx XDMA + Zynq FPGA BARs.
    super::dho900_hw::wait_ready();

    let entry = unsafe { core::mem::transmute::<usize, extern "C" fn(*mut u8)>(parsed.entry_va as usize) };
    let tid = sched_arm64::spawn_jit_before_publish(entry, ptr::from_mut(&mut *table).cast(), JIT_STACK_MAX, true, &parsed.tls, || {
        *IMAGE_TLS.lock() = parsed.tls;
        super::dho900_display::release_to_userspace();
        super::dho900_hw::release_to_userspace();
    }).ok_or("cannot create first JIT thread")?;
    // The table, its aligned PHDRs and image pages belong to this resident until kexec.
    core::mem::forget(table);
    core::mem::forget(headers);
    for m in mappings { core::mem::forget(m); }
    launch_guard.0 = false;
    HOST_TID_STATE.store(tid, Ordering::Release);
    kprintln!("[jit] {} at {:#x}, {} KiB, tid {}", source, parsed.entry_va, (end - base) >> 10, tid);
    Ok(tid)
}
