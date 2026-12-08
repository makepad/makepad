//! The arm64 `KernelPalTable`: the kernel services the resident JIT image calls, as plain
//! function pointers. Memory (dual-view W^X code units, demand-paged anonymous memory, DMA),
//! the boot store, scheduling and raw Ethernet are shared by all resident threads.
//!
//! Every region is demand-paged: its frames come in the data or instruction abort of the first
//! touch (`try_fault_hook`), zeroed. A code unit's frame is mapped twice: read+execute (or what
//! `wx_protect_rx` set) at its address, read+write `WX_ALIAS_DELTA` above it; never both at one
//! address.

use super::rk3399_boot::with_store;
use super::vectors::{TrapFrame, FRAME_SIZE};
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
use makepad_os_core::sync::{IrqSpinLock, TicketSpinLock};
use makepad_os_usb_class::raw as usb_raw;
use super::dwc3_usb::Arm64UsbPlatform as UsbPlatform;

const PAGE: u64 = 4096;
const BLOCK_2M: u64 = 2 << 20;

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

static REGIONS: TicketSpinLock<Vec<Region>> = TicketSpinLock::new(Vec::new());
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
    let regions = REGIONS.lock();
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
        let mut regions = REGIONS.lock();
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
        let mut regions = REGIONS.lock();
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
    let mut regions = REGIONS.lock();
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
    let mut regions = REGIONS.lock();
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
    let mut regions = REGIONS.lock();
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
    // The writes went through the alias: clean those lines, then the code view's I-cache.
    if (VA_JIT_RX_BASE..VA_JIT_RW_BASE).contains(&rx_addr) && mmu::translate(rx_addr + WX_ALIAS_DELTA).is_some() {
        mmu::dcache_clean_range(rx_addr + WX_ALIAS_DELTA, len);
    }
    mmu::icache_sync_range(rx_addr, len);
}

extern "C" fn vm_map_anon(hint: u64, len: usize, prot: u32, flags: u32) -> u64 {
    let Some((_, len)) = page_span(0, len) else { return 0 };
    if prot & (PAL_PROT_WRITE | PAL_PROT_EXEC) == (PAL_PROT_WRITE | PAL_PROT_EXEC) { return 0; }
    let fixed = flags & (PAL_MAP_FIXED | PAL_MAP_FIXED_NOREPLACE) != 0;
    let mut regions = REGIONS.lock();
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
    let mut regions = REGIONS.lock();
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
    let mut regions = REGIONS.lock();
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
    REGIONS.lock().push(Region { base, len: SFI_ARENA_SIZE, kind: Kind::Anon(PAL_PROT_READ | PAL_PROT_WRITE) });
    base
}

// --- the heap ----------------------------------------------------------------------------------------

// Use the same precommitted 64-page HardRt slab budget as the x86 PAL. RT
// allocations and cross-core frees never grow it or enter the ordinary heap.
use makepad_os_core::{hal::VirtAddr, slab::{class_for, PoolKind, SlabPageSource, SlabPool}};
const RT_POOL_ORDER: usize = 6;
const RT_POOL_BYTES: usize = (PAGE as usize) << RT_POOL_ORDER;
static RT_POOL: TicketSpinLock<SlabPool<4096>> = TicketSpinLock::new(SlabPool::new(PoolKind::HardRt, 0));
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
    let Ok(slot) = RT_POOL.lock().alloc_slot(class, &mut FixedPages, super::core_index() as u16) else { return ptr::null_mut() };
    unsafe { ptr::write_bytes(slot as *mut u8, 0, l.size()) };
    slot as *mut u8
}

extern "C" fn heap_dealloc(ptr: *mut u8, size: usize, align: usize) {
    if inside_rt_pool(ptr) {
        unsafe { RT_POOL.lock().free_slot(ptr as usize, &mut FixedPages) };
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

static IMAGE_TLS: TicketSpinLock<ElfTlsInfo> = TicketSpinLock::new(ElfTlsInfo::NONE);
use sched_arm64::{futex_wait, futex_wake, rt_kick_watchdog, rt_thread_destroy, rt_thread_join, rt_thread_stop,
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
    if !ptr.is_null() {
        // SAFETY: the caller's bytes.
        uart8250::write_bytes(unsafe { core::slice::from_raw_parts(ptr, len) });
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
pub fn try_fault_hook(frame: &mut TrapFrame) -> bool {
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
    deliver_fault(frame, vector)
}

pub fn deliver_kick(frame: &mut TrapFrame) {
    let _ = deliver_fault(frame, FAULT_VEC_KICK);
}

fn deliver_fault(frame: &mut TrapFrame, vector: u64) -> bool {
    let hook = FAULT_HOOK.load(Ordering::Acquire);
    if hook == 0 || frame.elr >> 48 != 0 { return false; }
    let banked = frame.spsr & 1 == 0;
    let sp = if banked { frame.sp_el0 } else { frame as *mut TrapFrame as u64 + FRAME_SIZE as u64 };
    let mut ctx = FaultContext { vector, error_code: frame.esr, cr2: frame.far, rip: frame.elr, rsp: sp, rbp: frame.x[29], rdi: frame.x[0], rsi: frame.x[1] };
    // SAFETY: the hook the image installed, with the PAL's signature.
    let hook: PalFaultHandler = unsafe { core::mem::transmute::<usize, PalFaultHandler>(hook) };
    match hook(&mut ctx) {
        PalFaultAction::Die => false,
        PalFaultAction::Retry => true,
        PalFaultAction::Ignore => {
            if vector == FAULT_VEC_BREAKPOINT { frame.elr += 4; }
            true
        }
        PalFaultAction::Resume => {
            if banked { frame.sp_el0 = ctx.rsp; } else if ctx.rsp != sp {
                // The frame lives on that stack: moving it is not possible from here.
                return false;
            }
            frame.elr = ctx.rip;
            frame.x[29] = ctx.rbp;
            frame.x[0] = ctx.rdi;
            frame.x[1] = ctx.rsi;
            true
        }
    }
}

// --- the store ---------------------------------------------------------------------------------------

fn bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if ptr.is_null() || len == 0 {
        &[]
    } else {
        // SAFETY: the caller's buffer.
        unsafe { core::slice::from_raw_parts(ptr, len) }
    }
}

fn bytes_mut<'a>(ptr: *mut u8, len: usize) -> &'a mut [u8] {
    if ptr.is_null() || len == 0 {
        &mut []
    } else {
        // SAFETY: the caller's buffer.
        unsafe { core::slice::from_raw_parts_mut(ptr, len) }
    }
}

extern "C" fn store_get(key: *const u8, key_len: usize, out: *mut u8, cap: usize) -> i64 {
    let key = bytes(key, key_len);
    match with_store(|s| {
        let rec = s.stat_kv(key)?.ok_or(HalError::NotFound)?;
        let need = rec.byte_len as usize;
        if need <= cap {
            s.get_kv(key, bytes_mut(out, cap))?;
        }
        Ok(need)
    }) {
        Ok(n) => n as i64,
        Err(e) => -(errno(e) as i64),
    }
}

extern "C" fn store_put(key: *const u8, key_len: usize, data: *const u8, data_len: usize) -> i32 {
    let key = bytes(key, key_len);
    if ota_safe::reserved_key(key) { return -EINVAL; }
    status(with_store(|s| s.put_kv(key, bytes(data, data_len))))
}

extern "C" fn store_delete(key: *const u8, key_len: usize) -> i32 {
    let key = bytes(key, key_len);
    if ota_safe::reserved_key(key) { return -EINVAL; }
    status(with_store(|s| s.delete_kv(key)))
}

/// The keys under `prefix`, each NUL-terminated; returns the bytes they need and copies them
/// only if that fits `cap`.
extern "C" fn store_list(prefix: *const u8, prefix_len: usize, out: *mut u8, cap: usize) -> i64 {
    let prefix = bytes(prefix, prefix_len);
    let out = bytes_mut(out, cap);
    match with_store(|s| {
        let mut need = 0usize;
        s.for_each_kv(prefix, |r| need += r.key().len() + 1)?;
        if need <= out.len() {
            let mut at = 0;
            s.for_each_kv(prefix, |r| {
                let k = r.key();
                out[at..at + k.len()].copy_from_slice(k);
                out[at + k.len()] = 0;
                at += k.len() + 1;
            })?;
        }
        Ok(need)
    }) {
        Ok(n) => n as i64,
        Err(e) => -(errno(e) as i64),
    }
}

extern "C" fn store_alloc_ext(id: u64, bytes: u64, align_2m: u32, kind: u8, out_lba: *mut u64) -> i32 {
    match with_store(|s| s.alloc_extent(id, bytes, align_2m != 0, kind)) {
        Ok(e) => {
            if !out_lba.is_null() {
                // SAFETY: the caller's out pointer.
                unsafe { out_lba.write(e.start_block) };
            }
            0
        }
        Err(e) => -errno(e),
    }
}

extern "C" fn store_read_ext(start_lba: u64, dst: *mut u8, len: usize) -> i32 {
    let dst = bytes_mut(dst, len);
    status(with_store(|s| {
        let mut found = None;
        s.for_each_extent(|e| {
            if start_lba >= e.start_block && start_lba < e.start_block + e.block_count {
                found = Some(*e);
            }
        })?;
        let e = found.ok_or(HalError::NotFound)?;
        s.read_extent(&e, start_lba - e.start_block, dst)
    }))
}

extern "C" fn store_find_extent(id: u64, out_lba: *mut u64, out_blocks: *mut u64, out_byte_len: *mut u64) -> i32 {
    match with_store(|s| s.find_extent(id)?.ok_or(HalError::NotFound)) {
        Ok(e) => {
            // SAFETY: the caller's out pointers, each optional.
            unsafe {
                for (p, v) in [(out_lba, e.start_block), (out_blocks, e.block_count), (out_byte_len, e.byte_len)] {
                    if !p.is_null() {
                        p.write(v);
                    }
                }
            }
            0
        }
        Err(e) => -errno(e),
    }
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
static CLOCK_WRITER: IrqSpinLock<(), super::Arm64> = IrqSpinLock::new(());
// Only boot and ordinary PAL threads use I2C0. Keep interrupts enabled during bus transactions.
static RTC: TicketSpinLock<Option<I2c<super::rk3399_boot::PhysMmio>>> = TicketSpinLock::new(None);

pub(super) fn init_rtc(bus: I2c<super::rk3399_boot::PhysMmio>, secs: Option<u64>) {
    let _writer = CLOCK_WRITER.lock();
    let now = timer::monotonic_ns();
    if let Some(s) = secs.filter(|s| (WALL_CLOCK_MIN_VALID_SECS..=WALL_CLOCK_MAX_VALID_SECS).contains(s)) {
        WALL_CLOCK.seed(s * NS_PER_SEC, now, WallClockSource::Rk808Rtc, true);
    } else {
        WALL_CLOCK.seed(WALL_CLOCK_FALLBACK_SECS * NS_PER_SEC, 0, WallClockSource::Fallback, true);
    }
    *RTC.lock() = Some(bus);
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
            unsafe { usb_raw::$f(out, cap) }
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

static DMA: TicketSpinLock<Vec<(u64, u64, usize)>> = TicketSpinLock::new(Vec::new()); // (va, pa, order)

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
    let data = bytes(src, len);
    status(with_store(|s| {
        if !data.is_empty() {
            let mut found = None;
            s.for_each_extent(|e| {
                if start_lba >= e.start_block && start_lba < e.start_block + e.block_count {
                    found = Some(*e);
                }
            })?;
            let e = found.ok_or(HalError::NotFound)?;
            s.write_extent(&e, start_lba - e.start_block, data)?;
        }
        if flush != 0 {
            s.flush()?;
        }
        Ok(())
    }))
}

// --- the table --------------------------------------------------------------------------------------------


// Every PAL entry fits the AAPCS64 argument registers. Switch stack banks in an
// assembly veneer before Rust can acquire an allocator, MMU or store lock. A
// page-in on the caller's stack must never recursively acquire one of those locks.
// An entry called from an exception hook is already on SP_EL1.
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
static HOST_TID: TicketSpinLock<Option<u64>> = TicketSpinLock::new(None);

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
        let mut regions = REGIONS.lock();
        release_pages(self.base, self.mapped);
        regions.retain(|r| !(r.base == self.base && matches!(r.kind, Kind::Image(_))));
    }
}

pub fn start_jit_host_from_bytes(elf: &[u8], source: &str) -> Result<u64, &'static str> {
    let mut resident = HOST_TID.lock();
    if resident.is_some() { return Err("resident JIT is already running"); }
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
            let mut regions = REGIONS.lock();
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
    *resident = Some(tid);
    kprintln!("[jit] {} at {:#x}, {} KiB, tid {}", source, parsed.entry_va, (end - base) >> 10, tid);
    Ok(tid)
}
