//! The arm64 `KernelPalTable`: the kernel services the resident JIT image calls, as plain
//! function pointers. Memory (dual-view W^X code units, demand-paged anonymous memory, DMA),
//! the heap, clocks, the console, the boot store and the fault hook are real. Threads, the
//! network, input and PCI are not on this board yet: they answer `-ENOSYS`, `-ENODEV` or 0.
//!
//! Every region is demand-paged: its frames come in the data or instruction abort of the first
//! touch (`try_fault_hook`), zeroed. A code unit's frame is mapped twice: read+execute (or what
//! `wx_protect_rx` set) at its address, read+write `WX_ALIAS_DELTA` above it; never both at one
//! address.

use super::rk3399_boot::with_store;
use super::vectors::{TrapFrame, FRAME_SIZE};
use super::{mm_heap, mmu, psci, timer, uart8250};
use alloc::alloc::{alloc_zeroed, dealloc, realloc, Layout};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use makepad_os_core::abi::*;
use makepad_os_core::ota::OtaPatchMeta;
use makepad_os_core::arm64::PteFlags;
use makepad_os_core::hal::HalError;
use makepad_os_core::sync::TicketSpinLock;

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
    Alias,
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
static NEXT_ARENA: AtomicU64 = AtomicU64::new(VA_SFI_BASE + SFI_ARENA_STRIDE - SFI_ARENA_SIZE / 2);

fn page_span(addr: u64, len: usize) -> Option<(u64, u64)> {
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
    for va in (base..base + len).step_by(PAGE as usize) {
        if let Ok((pa, true)) = mmu::unmap_page(va) {
            mm_heap::free_frames(pa, 0);
        }
    }
}

/// Demand paging: maps a zeroed frame at the page of `va` if a region holds it. `false` if no
/// region does, or the access is not one the region allows.
fn page_in(va: u64, write: bool, exec: bool) -> bool {
    let regions = REGIONS.lock();
    let Some(r) = find(&regions, va) else { return false };
    let page = va & !(PAGE - 1);
    // The two views of a code page share one frame.
    let (rx_va, flags_rx, alias_va) = match r.kind {
        Kind::Anon(prot) => {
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
        Kind::Alias => {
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
    // Already there (another core won the race, or only the other view is missing).
    let existing = mmu::translate(rx_va).or_else(|| alias_va.and_then(mmu::translate));
    let pa = match existing {
        Some(pa) => pa & !(PAGE - 1),
        None => {
            let Some(pa) = mm_heap::alloc_frames(0) else { return false };
            // SAFETY: a fresh frame, reached through the direct map.
            unsafe { core::ptr::write_bytes(mmu::phys_to_virt(pa) as *mut u8, 0, PAGE as usize) };
            pa
        }
    };
    let owned_by_rx = alias_va.is_none() || existing.is_none();
    if let Some(f) = flags_rx {
        if mmu::translate(rx_va).is_none() && mmu::map_page_owned(rx_va, pa, f, owned_by_rx).is_err() {
            return false;
        }
    }
    if let Some(a) = alias_va {
        // The alias owns the frame when the code view has none (protection "none").
        let alias_owns = flags_rx.is_none() && existing.is_none();
        if mmu::translate(a).is_none() && mmu::map_page_owned(a, pa, PteFlags::JitRw, alias_owns).is_err() {
            return false;
        }
    }
    true
}

// --- virtual memory and dual-view code ------------------------------------------------------------

extern "C" fn wx_reserve_unit(at_hint: u64, code_len: usize, rest_len: usize, out_rw_alias: *mut u64) -> u64 {
    let code = (code_len as u64).next_multiple_of(PAGE);
    let rest = (rest_len as u64).next_multiple_of(PAGE);
    let total = code + rest;
    if total == 0 {
        return 0;
    }
    let mut base;
    loop {
        let next = NEXT_UNIT.load(Ordering::Acquire);
        base = if at_hint % PAGE == 0 && at_hint >= next { at_hint } else { next.next_multiple_of(BLOCK_2M) };
        let end = base + total;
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
        regions.push(Region { base: base + WX_ALIAS_DELTA, len: code, kind: Kind::Alias });
    }
    if rest != 0 {
        regions.push(Region { base: base + code, len: rest, kind: Kind::Anon(PAL_PROT_READ | PAL_PROT_WRITE) });
    }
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
    drop(regions);
    for va in (base..base + len).step_by(PAGE as usize) {
        if mmu::translate(va).is_none() {
            continue;
        }
        let r = match code_flags(prot) {
            Some(f) => mmu::protect_page(va, f),
            // No view: the alias keeps the frame alive, and takes it over if the view owned it.
            None => mmu::unmap_page(va).and_then(|(pa, owned)| {
                if owned {
                    let alias = va + WX_ALIAS_DELTA;
                    let _ = mmu::unmap_page(alias);
                    mmu::map_page_owned(alias, pa, PteFlags::JitRw, true)
                } else {
                    Ok(())
                }
            }),
        };
        if let Err(e) = r {
            return -errno(e);
        }
    }
    0
}

extern "C" fn wx_retire_unit(rx_base: u64, code_len: usize, rest_len: usize) {
    let code = (code_len as u64).next_multiple_of(PAGE);
    let total = code + (rest_len as u64).next_multiple_of(PAGE);
    {
        let mut regions = REGIONS.lock();
        regions.retain(|r| {
            let in_unit = r.base >= rx_base && r.base < rx_base + total;
            let in_alias = r.base >= rx_base + WX_ALIAS_DELTA && r.base < rx_base + WX_ALIAS_DELTA + code;
            !(in_unit || in_alias)
        });
    }
    // The code view first (it may or may not own its frame), then the alias.
    release_pages(rx_base, total);
    release_pages(rx_base + WX_ALIAS_DELTA, code);
}

extern "C" fn icache_sync(rx_addr: u64, len: usize) {
    // The writes went through the alias: clean those lines, then the code view's I-cache.
    if let Some(_) = mmu::translate(rx_addr + WX_ALIAS_DELTA) {
        mmu::dcache_clean_range(rx_addr + WX_ALIAS_DELTA, len);
    }
    mmu::icache_sync_range(rx_addr, len);
}

extern "C" fn vm_map_anon(hint: u64, len: usize, prot: u32, flags: u32) -> u64 {
    let Some((_, len)) = page_span(0, len) else { return 0 };
    let base = if flags & (PAL_MAP_FIXED | PAL_MAP_FIXED_NOREPLACE) != 0 {
        if hint % PAGE != 0 {
            return 0;
        }
        hint
    } else {
        let b = NEXT_MMAP.fetch_add(len.next_multiple_of(BLOCK_2M), Ordering::AcqRel);
        if b + len > VA_MMAP_END {
            return 0;
        }
        b
    };
    let mut regions = REGIONS.lock();
    let overlaps = regions.iter().any(|r| r.base < base + len && base < r.base + r.len);
    if overlaps {
        if flags & PAL_MAP_FIXED == 0 {
            return 0;
        }
        // Replace: drop what was there.
        split_at(&mut regions, base);
        split_at(&mut regions, base + len);
        regions.retain(|r| !(r.base >= base && r.base < base + len));
        drop(regions);
        release_pages(base, len);
        regions = REGIONS.lock();
    }
    if flags & PAL_MAP_DECOMMIT == 0 || !overlaps {
        regions.push(Region { base, len, kind: Kind::Anon(prot) });
    }
    base
}

extern "C" fn vm_unmap(addr: u64, len: usize) -> i32 {
    let Some((base, len)) = page_span(addr, len) else { return -EINVAL };
    {
        let mut regions = REGIONS.lock();
        split_at(&mut regions, base);
        split_at(&mut regions, base + len);
        regions.retain(|r| !(r.base >= base && r.base < base + len && matches!(r.kind, Kind::Anon(_))));
    }
    release_pages(base, len);
    0
}

extern "C" fn vm_protect(addr: u64, len: usize, prot: u32) -> i32 {
    let Some((base, len)) = page_span(addr, len) else { return -EINVAL };
    {
        let mut regions = REGIONS.lock();
        split_at(&mut regions, base);
        split_at(&mut regions, base + len);
        for r in regions.iter_mut().filter(|r| r.base >= base && r.base < base + len) {
            match r.kind {
                Kind::Anon(_) => r.kind = Kind::Anon(prot),
                _ => return -EINVAL,
            }
        }
    }
    for va in (base..base + len).step_by(PAGE as usize) {
        if mmu::translate(va).is_none() {
            continue;
        }
        let r = match anon_flags(prot) {
            Some(f) => mmu::protect_page(va, f),
            None => mmu::unmap_page(va).map(|(pa, owned)| {
                if owned {
                    mm_heap::free_frames(pa, 0)
                }
            }),
        };
        if let Err(e) = r {
            return -errno(e);
        }
    }
    0
}

extern "C" fn vm_reserve_arena_4g() -> u64 {
    // A 4 GiB arena, demand-paged read+write, at an 8 GiB stride: guards on both sides.
    let base = NEXT_ARENA.fetch_add(SFI_ARENA_STRIDE, Ordering::AcqRel);
    if base + SFI_ARENA_SIZE > VA_HEAP_BASE {
        return 0;
    }
    REGIONS.lock().push(Region { base, len: SFI_ARENA_SIZE, kind: Kind::Anon(PAL_PROT_READ | PAL_PROT_WRITE) });
    base
}

// --- the heap ----------------------------------------------------------------------------------------

fn layout(size: usize, align: usize) -> Option<Layout> {
    Layout::from_size_align(size.max(1), align.max(1)).ok()
}

extern "C" fn heap_alloc(size: usize, align: usize) -> *mut u8 {
    // SAFETY: a non-zero layout.
    layout(size, align).map_or(core::ptr::null_mut(), |l| unsafe { alloc_zeroed(l) })
}

extern "C" fn heap_dealloc(ptr: *mut u8, size: usize, align: usize) {
    if let (false, Some(l)) = (ptr.is_null(), layout(size, align)) {
        // SAFETY: the caller's block from `heap_alloc` with this layout.
        unsafe { dealloc(ptr, l) }
    }
}

extern "C" fn heap_realloc(ptr: *mut u8, old_size: usize, align: usize, new_size: usize) -> *mut u8 {
    if ptr.is_null() {
        return heap_alloc(new_size, align);
    }
    // SAFETY: as above.
    layout(old_size, align).map_or(core::ptr::null_mut(), |l| unsafe { realloc(ptr, l, new_size.max(1)) })
}

// --- threads (not yet on arm64), clocks, entropy --------------------------------------------------------

extern "C" fn thread_spawn(_entry: extern "C" fn(*mut u8), _arg: *mut u8, _stack: usize, _detached: u32) -> u64 {
    0
}
extern "C" fn thread_join(_tid: u64) -> i32 {
    -ENOSYS
}
extern "C" fn thread_detach(_tid: u64) -> i32 {
    -ENOSYS
}
extern "C" fn thread_current() -> u64 {
    super::core_index() as u64 + 1
}
extern "C" fn thread_yield() {
    // SAFETY: a hint.
    unsafe { core::arch::asm!("yield", options(nomem, nostack)) }
}
extern "C" fn thread_set_name(_ptr: *const u8, _len: usize) {}
extern "C" fn thread_get_name(_tid: u64, _out: *mut u8, _cap: usize) -> usize {
    0
}
extern "C" fn thread_kick(_tid: u64) -> i32 {
    -ENOSYS
}
extern "C" fn thread_is_rt() -> u32 {
    (psci::role(super::core_index()) == makepad_os_core::hal::CoreRole::HardRt) as u32
}

extern "C" fn futex_wait(addr: *const u32, expected: u32, timeout_ns: i64) -> i32 {
    // One thread per core, no scheduler yet: spin on the word until it changes or time is up.
    const EAGAIN: i32 = 11;
    const ETIMEDOUT: i32 = 110;
    // SAFETY: the caller's futex word.
    let word = unsafe { &*(addr as *const core::sync::atomic::AtomicU32) };
    if word.load(Ordering::Acquire) != expected {
        return -EAGAIN;
    }
    let deadline = (timeout_ns >= 0).then(|| timer::monotonic_ns() + timeout_ns as u64);
    while word.load(Ordering::Acquire) == expected {
        if deadline.is_some_and(|d| timer::monotonic_ns() >= d) {
            return -ETIMEDOUT;
        }
        // SAFETY: wait for an event (a store to a monitored line or the tick).
        unsafe { core::arch::asm!("yield", options(nomem, nostack)) }
    }
    0
}
extern "C" fn futex_wake(_addr: *const u32, _count: u32) -> u32 {
    0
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

/// 0 powers the board off; any other code resets it (a failed run starts over).
extern "C" fn kernel_exit(code: i32) -> ! {
    kprintln!("[pal] the image exited with {}", code);
    timer::stop();
    if code == 0 {
        psci::system_off()
    } else {
        psci::system_reset()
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
        let translation_or_permission = matches!(dfsc, 0x04..=0x07 | 0x0C..=0x0F);
        let write = matches!(ec, 0x24 | 0x25) && iss & (1 << 6) != 0;
        let exec = matches!(ec, 0x20 | 0x21);
        if translation_or_permission && page_in(frame.far, write, exec) {
            return true;
        }
    }
    let hook = FAULT_HOOK.load(Ordering::Acquire);
    if hook == 0 || frame.elr >> 48 != 0 {
        return false;
    }
    let vector = match ec {
        0x20 | 0x21 | 0x24 | 0x25 => FAULT_VEC_PAGE_FAULT,
        0x3C => FAULT_VEC_BREAKPOINT,
        0x00 => FAULT_VEC_INVALID_OPCODE,
        0x2C => FAULT_VEC_SIMD,
        _ => FAULT_VEC_GENERAL_PROTECTION,
    };
    // The interrupted stack pointer: the frame sits right below it (EL1h).
    let sp = frame as *mut TrapFrame as u64 + FRAME_SIZE as u64;
    let mut ctx = FaultContext { vector, error_code: frame.esr, cr2: frame.far, rip: frame.elr, rsp: sp, rbp: frame.x[29], rdi: frame.x[0], rsi: frame.x[1] };
    // SAFETY: the hook the image installed, with the PAL's signature.
    let hook: PalFaultHandler = unsafe { core::mem::transmute::<usize, PalFaultHandler>(hook) };
    match hook(&mut ctx) {
        PalFaultAction::Die => false,
        PalFaultAction::Retry => true,
        PalFaultAction::Ignore => {
            frame.elr += 4;
            true
        }
        PalFaultAction::Resume => {
            if ctx.rsp != sp {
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
    status(with_store(|s| s.put_kv(bytes(key, key_len), bytes(data, data_len))))
}

extern "C" fn store_delete(key: *const u8, key_len: usize) -> i32 {
    status(with_store(|s| s.delete_kv(bytes(key, key_len))))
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
extern "C" fn net_rx_frame(_out: *mut u8, _cap: usize, _timeout_ns: i64) -> i64 {
    -(ENODEV as i64)
}
extern "C" fn net_tx_frame(_frame: *const u8, _len: usize) -> i32 {
    -ENODEV
}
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
extern "C" fn net_mac(_out: *mut u8) -> i32 {
    -ENODEV
}
extern "C" fn wall_clock_secs() -> u64 {
    WALL_CLOCK_FALLBACK_SECS + timer::monotonic_ns() / 1_000_000_000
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
// The board runs one fixed thread per core (no scheduler yet): an RT thread cannot be created
// at run time here, and the topology lists the cores with the role they booted with.

extern "C" fn rt_thread_spawn(_cfg: *const RtThreadConfig, _entry: extern "C" fn(*mut u8), _arg: *mut u8) -> u64 {
    0
}
extern "C" fn rt_thread_spawn_pair(_cfg: *const RtThreadConfig, _e0: extern "C" fn(*mut u8), _a0: *mut u8, _e1: extern "C" fn(*mut u8), _a1: *mut u8, _out: *mut [u64; 2]) -> i32 {
    -ENOSYS
}
extern "C" fn rt_thread_stop(_handle: u64) -> i32 {
    -ENOSYS
}
extern "C" fn rt_thread_join(_handle: u64, _timeout_ns: i64) -> i32 {
    -ENOSYS
}
extern "C" fn rt_thread_destroy(_handle: u64) -> i32 {
    -ENOSYS
}
extern "C" fn rt_kick_watchdog() {}
extern "C" fn cpu_topology(out: *mut CpuTopoEntry, cap: usize) -> usize {
    use makepad_os_core::hal::CoreRole;
    use makepad_os_core::rt::CpuRuntimeState;
    let mut n = 0;
    for (slot, cpu) in psci::CPUS.iter().enumerate().filter(|(_, c)| c.mpidr.load(Ordering::Relaxed) != u64::MAX) {
        if n < cap && !out.is_null() {
            let state = if psci::role(slot) == CoreRole::HardRt { CpuRuntimeState::HardRt } else { CpuRuntimeState::OsJit };
            let online = cpu.online.load(Ordering::Acquire);
            // SAFETY: the caller's buffer of `cap` entries.
            unsafe { out.add(n).write(CpuTopoEntry { core_id: slot as u32, phys_core_id: slot as u32, apic_id: cpu.mpidr.load(Ordering::Relaxed) as u32, smt_idx: 0, core_class: 0, state: state as u8, online: online as u8 }) };
        }
        n += 1;
    }
    n
}

// --- the table --------------------------------------------------------------------------------------------


pub fn build(total_ram_bytes: u64) -> &'static KernelPalTable {
    let (fb, fb_va) = super::dho900_display::fb_info();
    let t = Box::leak(Box::new(KernelPalTable {
        magic: KERNEL_PAL_MAGIC,
        version: KERNEL_PAL_VERSION,
        cpu_count: psci::online_count() as u32,
        page_size: PAGE,
        total_ram_bytes,
        jit_eh_frame_hdr_va: 0,
        jit_eh_frame_hdr_len: 0,
        jit_image_base: 0,
        jit_image_len: 0,
        fb,
        fb_va,
        jit_phdrs_va: 0,
        jit_phdrs_count: 0,
        jit_phdrs_entsize: 0,
        boot_slot: 0,
        boot_flags: 0,
        boot_epoch: 0,
        wx_reserve_unit,
        wx_protect_rx,
        wx_retire_unit,
        icache_sync,
        vm_map_anon,
        vm_unmap,
        vm_protect,
        vm_reserve_arena_4g,
        heap_alloc,
        heap_dealloc,
        heap_realloc,
        thread_spawn,
        thread_join,
        thread_detach,
        thread_current,
        thread_yield,
        thread_set_name,
        thread_get_name,
        thread_kick,
        thread_is_rt,
        futex_wait,
        futex_wake,
        monotonic_ns,
        getrandom,
        sample_drain,
        install_fault_hook,
        console_write,
        kernel_exit,
        store_get,
        store_put,
        store_delete,
        store_list,
        store_alloc_ext,
        store_read_ext,
        store_find_extent,
        ota_patch_poll,
        ota_patch_ack,
        net_rx_frame,
        net_tx_frame,
        rt_core_ipi_count,
        free_frames,
        ota_patch_wait,
        input_poll_events,
        net_mac,
        wall_clock_secs,
        pci_device_count,
        pci_device_info,
        pci_config_read32,
        pci_config_write32,
        pci_map_bar,
        pci_enable_irq,
        pci_irq_wait,
        dma_alloc,
        dma_free,
        rt_thread_spawn,
        rt_thread_spawn_pair,
        rt_thread_stop,
        rt_thread_join,
        rt_thread_destroy,
        rt_kick_watchdog,
        cpu_topology,
    }));
    t
}
