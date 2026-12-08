//! Live console snapshot and the warm-boot crash record. Fatal writers never wait for a
//! lock that might have been held by the faulting instruction.
//!
//! `RAMOOPS` is the area the stock Linux kernels on this board give ramoops (`mem_address`
//! 0x110000: one 128 KiB dump record, then a 512 KiB console zone, then pmsg). The crash record
//! uses the dump record's 128 KiB. The console zone holds a copy of this console in Linux's
//! `persistent_ram` format: it survives a watchdog reset or a warm power cycle, so after a hang
//! the next stock boot shows the last MakepadOS console in `/sys/fs/pstore/console-ramoops-0`.
//!
//! Fatal takeover: the first core to fault owns `FATAL_OWNER`; its report goes lock-free into
//! `CRASH_BUF`, and `finish_fatal` flushes what is not yet in the crash record, under `STORE`
//! when that lock comes free within 50 ms, else straight into `RAMOOPS` (a wedged or dead holder;
//! a watchdog reset is near). Every other core's console writes stop once a core owns the fault.
use super::{mmu, rk3399_boot::RAMOOPS, timer};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::{
    abi::Pstore,
    arm64::ConsoleRing,
    lockdep::rank,
    sync::{RankedIrqGuard, RankedIrqSpinLock, UntrackedIrqGuard},
};

pub const CONSOLE_SIZE: usize = 64 << 10;
static CONSOLE: RankedIrqSpinLock<ConsoleRing<CONSOLE_SIZE>, super::Arm64, { rank::UART_HW }> = RankedIrqSpinLock::new(ConsoleRing::new());
static STORE: RankedIrqSpinLock<Option<Pstore<'static>>, super::Arm64, { rank::UART_HW }> = RankedIrqSpinLock::new(None);
static FAULT: AtomicBool = AtomicBool::new(false);

/// The crash record: the Linux dump record at the start of `RAMOOPS`.
pub const CRASH_RECORD_SIZE: usize = 128 << 10;
/// The Linux console zone, right after the dump record.
const LINUX_CONSOLE_PA: u64 = RAMOOPS.base + CRASH_RECORD_SIZE as u64;
/// Of the 512 KiB zone, the first 64 KiB are used, as a ring behind the 12-byte header.
const LINUX_CONSOLE_DATA: usize = (64 << 10) - 12;
const LINUX_PRZ_SIG: u32 = 0x4347_4244; // "DBGC"
const _: () = assert!(LINUX_CONSOLE_PA + LINUX_CONSOLE_DATA as u64 + 12 <= RAMOOPS.base + RAMOOPS.size);
/// The zone's virtual address (0 until mapped), the write offset, and whether it wrapped.
static LINUX_CONSOLE: RankedIrqSpinLock<(u64, usize, bool), super::Arm64, { rank::UART_HW }> = RankedIrqSpinLock::new((0, 0, false));

/// The core that owns the fault report, `u32::MAX` while none does.
static FATAL_OWNER: AtomicU32 = AtomicU32::new(u32::MAX);
/// Bytes of the fatal report in `CRASH_BUF`, published with `Release` after they are written.
static CRASH_LEN: AtomicU32 = AtomicU32::new(0);
/// How much of `CRASH_BUF` is already in the crash record: a second fault flushes only the rest.
static CRASH_FLUSHED_LEN: AtomicU32 = AtomicU32::new(0);
/// The fatal report, written lock-free by the fault owner only. Never borrowed whole: writes
/// go through raw pointers past `CRASH_LEN`, reads cover `[..CRASH_LEN]` only.
static CRASH_BUF: super::RacyCell<[u8; CRASH_RECORD_SIZE]> = super::RacyCell::new([0; CRASH_RECORD_SIZE]);
/// The crash record's virtual address once `init` opened it, else 0.
static PSTORE_VA: AtomicU64 = AtomicU64::new(0);
/// The core holding `STORE`, `u32::MAX` when none: a fault inside a `STORE` section does not
/// wait for itself.
static STORE_OWNER: AtomicU32 = AtomicU32::new(u32::MAX);
/// A fatal write found `LINUX_CONSOLE` held: `finish_fatal` replays the report there.
static LINUX_CONSOLE_MISSED: AtomicBool = AtomicBool::new(false);

/// `STORE` held, with `STORE_OWNER` naming this core. The lock already masks IRQs and FIQs, so
/// the core index cannot change while the guard lives.
enum StoreGuard {
    Tracked(RankedIrqGuard<'static, Option<Pstore<'static>>, super::Arm64, { rank::UART_HW }>),
    Fatal(UntrackedIrqGuard<'static, Option<Pstore<'static>>, super::Arm64, { rank::UART_HW }>),
}

impl core::ops::Deref for StoreGuard {
    type Target = Option<Pstore<'static>>;
    fn deref(&self) -> &Self::Target {
        match self { Self::Tracked(g) => g, Self::Fatal(g) => g }
    }
}

impl core::ops::DerefMut for StoreGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self { Self::Tracked(g) => g, Self::Fatal(g) => g }
    }
}

impl Drop for StoreGuard {
    fn drop(&mut self) {
        STORE_OWNER.store(u32::MAX, Ordering::Release);
    }
}

fn own_store(guard: StoreGuard) -> StoreGuard {
    STORE_OWNER.store(super::core_index() as u32, Ordering::Release);
    guard
}

fn lock_store() -> StoreGuard {
    own_store(StoreGuard::Tracked(STORE.lock()))
}

fn try_lock_store() -> Option<StoreGuard> {
    Some(own_store(StoreGuard::Fatal(STORE.try_lock_untracked()?)))
}

/// `CRASH_BUF[from..len]`.
///
/// # Safety
/// `len` was loaded from `CRASH_LEN` with `Acquire` (so those bytes are published and the
/// fault owner only writes past them), and `from <= len <= CRASH_RECORD_SIZE`.
unsafe fn crash_bytes(from: usize, len: usize) -> &'static [u8] {
    // SAFETY: the caller's contract; a shared view of published bytes, never a `&mut`.
    unsafe { core::slice::from_raw_parts((CRASH_BUF.get() as *const u8).add(from), len - from) }
}

/// `(CRASH_LEN, CRASH_FLUSHED_LEN)`, both clamped to the buffer.
fn crash_lens() -> (usize, usize) {
    let len = (CRASH_LEN.load(Ordering::Acquire) as usize).min(CRASH_RECORD_SIZE);
    let flushed = (CRASH_FLUSHED_LEN.load(Ordering::Acquire) as usize).min(len);
    (len, flushed)
}

pub fn init() -> (u64, u64) {
    let va = mmu::phys_to_virt(RAMOOPS.base);
    // SAFETY: boot reserved this entire region and mapped it as normal memory. STORE has
    // exclusive access to the crash record until the next kernel epoch.
    let bytes = unsafe { core::slice::from_raw_parts_mut(va as *mut u8, CRASH_RECORD_SIZE) };
    let mut store = lock_store();
    *store = Pstore::open(bytes);
    if store.is_some() {
        PSTORE_VA.store(va, Ordering::Release);
    }
    store.as_ref().map_or((0, 0), Pstore::baton)
}

/// Maps the Linux console zone as device memory, so every write reaches DRAM at once (a reset
/// drops dirty cache lines), and empties it. Needs only the early page-table pool: called first
/// thing at boot, so even a hang before the UART is known leaves the lines printed so far.
pub fn linux_console_init() {
    let Ok(va) = mmu::map_mmio(LINUX_CONSOLE_PA, LINUX_CONSOLE_DATA as u64 + 12) else { return };
    // SAFETY: just mapped; inside RAMOOPS, which no allocator hands out. Nothing writes this
    // range through the direct map's cacheable alias.
    unsafe {
        (va as *mut u32).write_volatile(LINUX_PRZ_SIG);
        ((va + 4) as *mut u32).write_volatile(0);
        ((va + 8) as *mut u32).write_volatile(0);
    }
    *LINUX_CONSOLE.lock() = (va, 0, false);
}

fn linux_console_append(zone: &mut (u64, usize, bool), bytes: &[u8]) {
    let (va, ref mut pos, ref mut wrapped) = *zone;
    if va == 0 {
        return;
    }
    for &b in bytes {
        // SAFETY: inside the mapped zone.
        unsafe { ((va + 12 + *pos as u64) as *mut u8).write_volatile(b) };
        *pos += 1;
        if *pos == LINUX_CONSOLE_DATA {
            *pos = 0;
            *wrapped = true;
        }
    }
    // `start` is where the next byte goes; `size` how many are valid.
    let size = if *wrapped { LINUX_CONSOLE_DATA } else { *pos };
    // SAFETY: as above.
    unsafe {
        ((va + 4) as *mut u32).write_volatile(*pos as u32);
        ((va + 8) as *mut u32).write_volatile(size as u32);
        // Out to DRAM before whatever comes next can stall this core.
        core::arch::asm!("dsb st", options(nostack, preserves_flags));
    }
}

/// Claims the fault report for `cpu_id`. True when this core owns it (first to fault, or a
/// second fault on the owner).
pub fn begin_fatal(cpu_id: u32) -> bool {
    FAULT.store(true, Ordering::Release);
    match FATAL_OWNER.compare_exchange(u32::MAX, cpu_id, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => true,
        Err(owner) => owner == cpu_id,
    }
}

/// Appends to the fault report without taking a lock: into `CRASH_BUF`, and best-effort into
/// the Linux console zone and the live console when their locks are free.
pub fn append_fatal_bytes(bytes: &[u8]) {
    if FATAL_OWNER.load(Ordering::Acquire) != super::core_index() as u32 {
        return;
    }
    let cur = (CRASH_LEN.load(Ordering::Acquire) as usize).min(CRASH_RECORD_SIZE);
    let n = bytes.len().min(CRASH_RECORD_SIZE - cur);
    if n > 0 {
        // SAFETY: `[cur, cur + n)` is inside `CRASH_BUF` and past every published byte; only the
        // fault owner (this core, IRQs masked) writes there. No reference to the buffer is made.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), (CRASH_BUF.get() as *mut u8).add(cur), n) };
        CRASH_LEN.store((cur + n) as u32, Ordering::Release);
    }
    match LINUX_CONSOLE.try_lock_untracked() {
        Some(mut zone) => linux_console_append(&mut zone, bytes),
        None => LINUX_CONSOLE_MISSED.store(true, Ordering::Release),
    }
    if let Some(mut ring) = CONSOLE.try_lock_untracked() {
        ring.append(bytes);
    }
}

/// Retries `attempt` until it answers, `max_ns` passes or `max_spins` tries were made (the timer
/// may not tick yet).
fn retry_bounded<T>(max_ns: u64, max_spins: u32, mut attempt: impl FnMut() -> Option<T>) -> Option<T> {
    let start = timer::monotonic_ns();
    let mut spins = 0u32;
    loop {
        if let Some(v) = attempt() {
            return Some(v);
        }
        spins += 1;
        if spins >= max_spins || timer::monotonic_ns().wrapping_sub(start) >= max_ns {
            return None;
        }
        core::hint::spin_loop();
    }
}

/// Ends the fault report: the Linux console zone gets the whole report if a write missed it,
/// and the crash record gets what it does not hold yet, cleaned out to DRAM.
pub fn finish_fatal() {
    FAULT.store(true, Ordering::Release);
    let me = super::core_index() as u32;
    if FATAL_OWNER.load(Ordering::Acquire) != me {
        return;
    }
    let (len, flushed) = crash_lens();
    if LINUX_CONSOLE_MISSED.swap(false, Ordering::AcqRel) && len > 0 {
        // So stock Linux's `console-ramoops-0` keeps the whole report across a watchdog reset.
        if let Some(mut zone) = retry_bounded(5_000_000, 50_000, || LINUX_CONSOLE.try_lock_untracked()) {
            // SAFETY: `len` came from `crash_lens`.
            linux_console_append(&mut zone, unsafe { crash_bytes(0, len) });
        }
    }
    // SAFETY: `len` and `flushed` came from `crash_lens`.
    let tail = unsafe { crash_bytes(flushed, len) };
    // A healthy `STORE` holder is done in well under a millisecond. This core holding it (a fault
    // inside a `STORE` section) or 50 ms without it means a wedged or dead holder.
    let guard = if STORE_OWNER.load(Ordering::Acquire) != me {
        retry_bounded(50_000_000, 5_000_000, try_lock_store)
    } else {
        None
    };
    match guard {
        Some(mut guard) => {
            if let Some(p) = guard.as_mut() {
                if !tail.is_empty() {
                    p.append(tail);
                }
                p.end_record();
                CRASH_FLUSHED_LEN.store(len as u32, Ordering::Release);
                mmu::dcache_clean_range(mmu::phys_to_virt(RAMOOPS.base), CRASH_RECORD_SIZE);
            }
        }
        None => {
            // Lock-free fallback: a watchdog reset is imminent and the holder will not finish.
            let va = PSTORE_VA.load(Ordering::Acquire);
            if va == 0 {
                return;
            }
            // SAFETY: `init` opened the crash record at `va`; its holder is wedged or is this
            // core, so nothing else writes it before the reset.
            let bytes = unsafe { core::slice::from_raw_parts_mut(va as *mut u8, CRASH_RECORD_SIZE) };
            if let Some(mut p) = Pstore::open(bytes) {
                if !tail.is_empty() {
                    p.append(tail);
                }
                p.end_record();
                CRASH_FLUSHED_LEN.store(len as u32, Ordering::Release);
                mmu::dcache_clean_range(va, CRASH_RECORD_SIZE);
            }
        }
    }
}

pub fn append(bytes: &[u8], fatal: bool) {
    if fatal {
        if begin_fatal(super::core_index() as u32) {
            append_fatal_bytes(bytes);
        }
        return;
    }
    // A core owns the fault report: every other writer yields to it at once.
    if FATAL_OWNER.load(Ordering::Acquire) != u32::MAX {
        return;
    }
    linux_console_append(&mut LINUX_CONSOLE.lock(), bytes);
    CONSOLE.lock().append(bytes);
}

pub fn console_read_snapshot(out: &mut [u8]) -> usize {
    CONSOLE.lock().snapshot(out)
}

/// Copies the newest bytes of `parts` (oldest first) into `out`: when they do not all fit, the
/// oldest go, so stale text of an earlier boot never pushes a new report out.
fn copy_newest(out: &mut [u8], parts: [&[u8]; 3]) -> usize {
    let total: usize = parts.iter().map(|p| p.len()).sum();
    let mut skip = total.saturating_sub(out.len());
    let mut n = 0;
    for part in parts {
        if skip >= part.len() {
            skip -= part.len();
            continue;
        }
        let part = &part[skip..];
        skip = 0;
        out[n..n + part.len()].copy_from_slice(part);
        n += part.len();
    }
    n
}

/// The crash record's text followed by any of the fault report it does not hold yet.
pub fn crash_read_snapshot(out: &mut [u8]) -> usize {
    // While a core owns a fault, its `STORE` holder may be dead: never wait for it unbounded.
    let guard = if FATAL_OWNER.load(Ordering::Acquire) != u32::MAX {
        (0..1_000).find_map(|_| {
            let g = try_lock_store();
            if g.is_none() {
                core::hint::spin_loop();
            }
            g
        })
    } else {
        Some(lock_store())
    };
    match guard {
        Some(guard) => {
            // Read under `STORE`: `finish_fatal` flushes and advances `CRASH_FLUSHED_LEN` under it.
            let (len, flushed) = crash_lens();
            // SAFETY: from `crash_lens`.
            let crash = unsafe { crash_bytes(flushed, len) };
            let (a, b) = match guard.as_ref() {
                Some(p) => p.text(),
                None => (&[][..], &[][..]),
            };
            copy_newest(out, [a, b, crash])
        }
        None => {
            let (len, _) = crash_lens();
            // SAFETY: from `crash_lens`.
            copy_newest(out, [&[], &[], unsafe { crash_bytes(0, len) }])
        }
    }
}

pub fn faulted() -> bool {
    FAULT.load(Ordering::Acquire)
}

/// Hands the crash record to the next kernel: flushes the fault report's unflushed rest, bumps
/// the baton and cleans the record out to DRAM. Takes no lock.
///
/// # Safety
/// Only for `kexec::exec_arm64_image`, after `daifset #0xf`, `psci::park_secondaries()` and
/// `dwc3_usb::quiesce()`: this core is the only one running and nothing else writes the record.
pub unsafe fn handoff_after_quiesce() {
    let va = PSTORE_VA.load(Ordering::Acquire);
    if va == 0 {
        return;
    }
    // SAFETY: `init` opened the crash record at `va`; the caller guarantees this core is the
    // sole writer, so no `STORE` holder can be mid-update.
    let bytes = unsafe { core::slice::from_raw_parts_mut(va as *mut u8, CRASH_RECORD_SIZE) };
    let Some(mut p) = Pstore::open(bytes) else { return };
    let (len, flushed) = crash_lens();
    if flushed < len {
        // SAFETY: from `crash_lens`.
        p.append(unsafe { crash_bytes(flushed, len) });
        p.end_record();
        CRASH_FLUSHED_LEN.store(len as u32, Ordering::Release);
    }
    let (epoch, elapsed) = p.baton();
    p.set_baton(epoch.wrapping_add(1), elapsed.saturating_add(timer::monotonic_ns() / 1_000_000));
    mmu::dcache_clean_range(va, CRASH_RECORD_SIZE);
}
