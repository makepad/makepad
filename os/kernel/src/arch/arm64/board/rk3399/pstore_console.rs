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
//! Then, before the watchdog resets the SoC, the crash slot (`crash_harvest`) goes to the SD
//! card: the console as the fault found it, then the report.
use super::{mmu, rk3399_boot::{RAMOOPS, soc_mmio}, rk3399_sd, timer};
use crate::crash_harvest;
use makepad_os_rk3399_soc::{mmio::MmioSpace, tsadc_pwm_wdt::Watchdog};
use makepad_os_core::{hal::HalError, safe_hw::poll_bounded};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::{
    abi::Pstore,
    arm64::ConsoleRing,
    crash_slot::{CrashArch, CrashDetail, CrashReason, SliceWriter},
    lockdep::rank,
    sync::{RankedIrqGuard, RankedIrqSpinLock, UntrackedIrqGuard},
};

pub const CONSOLE_SIZE: usize = 64 << 10;
static CONSOLE: RankedIrqSpinLock<ConsoleRing<CONSOLE_SIZE>, super::Arm64, { rank::UART_HW }> = RankedIrqSpinLock::new(ConsoleRing::new());
static STORE: RankedIrqSpinLock<Option<Pstore<'static>>, super::Arm64, { rank::UART_HW }> = RankedIrqSpinLock::new(None);
static WATCHDOG_HZ: AtomicU64 = AtomicU64::new(0);
static UART_PA: AtomicU64 = AtomicU64::new(0);
static FATAL_START: AtomicU64 = AtomicU64::new(0);
const UART_BUDGET_NS: u64 = 200_000_000;

pub(super) fn set_watchdog_clock(hz: u64) { WATCHDOG_HZ.store(hz, Ordering::Release); }
pub(super) fn set_uart(pa: u64) { UART_PA.store(pa, Ordering::Release); }

pub(super) fn may_reload_watchdog() -> bool {
    let owner = FATAL_OWNER.load(Ordering::Acquire);
    owner == u32::MAX || owner == super::core_index() as u32
}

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
/// The live console as the fault found it, for the crash slot: saved before the report's first
/// byte joins `CONSOLE`, so the slot holds each byte once. Written once by the fault owner.
static HISTORY: super::RacyCell<[u8; CONSOLE_SIZE]> = super::RacyCell::new([0; CONSOLE_SIZE]);
/// Bytes of `HISTORY`, published with `Release` after they are written.
static HISTORY_LEN: AtomicU32 = AtomicU32::new(0);
/// The fault owner faulted again inside its own report, which then ends from the nested one.
static NESTED_FATAL: AtomicBool = AtomicBool::new(false);
/// The watchdog period the crash slot write gets: a card re-init and two 64 KiB writes take
/// well under it on a healthy card.
const CRASH_SLOT_BUDGET_MS: u64 = 2_000;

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

/// The console has page-sized HHDM leaves at boot. Retire the WB mapping
/// before introducing Device attributes, including on a warm handoff.
pub fn linux_console_init() -> Result<(), HalError> {
    let len = LINUX_CONSOLE_DATA + 12;
    let wb = mmu::phys_to_virt(LINUX_CONSOLE_PA);
    mmu::dcache_clean_invalidate_range(wb, len);
    for off in (0..len).step_by(mmu::PAGE_SIZE as usize) {
        mmu::unmap_page(wb + off as u64)?;
    }
    let va = mmu::map_mmio(LINUX_CONSOLE_PA, len as u64)?;
    // SAFETY: this reserved zone now has only its Device mapping.
    unsafe {
        (va as *mut u32).write_volatile(LINUX_PRZ_SIG);
        ((va + 4) as *mut u32).write_volatile(0);
        ((va + 8) as *mut u32).write_volatile(0);
    }
    *LINUX_CONSOLE.lock() = (va, 0, false);
    Ok(())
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

/// Claim the report before the shared UART formatter runs. A stalled THR
/// or nested fault must not postpone reset by starting another deadline,
/// except once: the owner's first nested fault finishes the report its
/// outer fault never will, crash slot included.
pub fn begin_fatal(cpu_id: u32) -> bool {
    if let Err(owner) = FATAL_OWNER.compare_exchange(u32::MAX, cpu_id, Ordering::AcqRel, Ordering::Acquire) {
        if owner == cpu_id && !NESTED_FATAL.swap(true, Ordering::AcqRel) {
            finish_fatal();
        }
        return false;
    }
    save_console_history();
    let hz = WATCHDOG_HZ.load(Ordering::Acquire);
    if hz != 0 {
        // Persist the faulting CPU even if the first UART write stalls.
        let mut marker = *b"\n[fatal] CPU 00\n";
        marker[13] += (cpu_id / 10) as u8;
        marker[14] += (cpu_id % 10) as u8;
        append_fatal_bytes(&marker);
        flush_fatal();
        FATAL_START.store(timer::monotonic_ns(), Ordering::Release);
        // DW TOP periods double. The first period >= half the flush budget
        // is at most the full budget, even if the formatter never returns.
        let _ = Watchdog::new(soc_mmio()).start(hz, UART_BUDGET_NS / 2_000_000);
    }
    true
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
    poll_bounded(timer::monotonic_ns, max_ns, max_spins, || Ok(attempt()), core::hint::spin_loop).ok()
}

/// Ends the fault report: the Linux console zone gets the whole report if a write missed it,
/// and the crash record gets what it does not hold yet, cleaned out to DRAM. Then the crash
/// slot goes to the SD card, and the watchdog resets the SoC.
pub fn finish_fatal() {
    flush_fatal();
    let hz = WATCHDOG_HZ.load(Ordering::Acquire);
    write_crash_slot(hz);
    if hz == 0 { return; } // no physical WDT on virt or before calibration
    let io = soc_mmio();
    let uart = UART_PA.load(Ordering::Acquire);
    let elapsed = timer::monotonic_ns().wrapping_sub(FATAL_START.load(Ordering::Acquire));
    if uart != 0 {
        // 8250 LSR.TEMT includes both the FIFO and shift register.
        let _ = poll_bounded(timer::monotonic_ns, UART_BUDGET_NS.saturating_sub(elapsed), 20_000_000,
            || Ok((io.read32(uart + 0x14) & (1 << 6) != 0).then_some(())), core::hint::spin_loop);
    }
    let _ = Watchdog::new(io).start(hz, 0);
    // SAFETY: complete the final watchdog reload before the shared fatal path parks.
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) }
}

fn save_console_history() {
    // Another core's console line lands within microseconds. A holder that is this core (a fault
    // inside the console) or a dead one costs the history, never the report.
    if let Some(ring) = retry_bounded(1_000_000, 100_000, || CONSOLE.try_lock_untracked()) {
        // SAFETY: the fault owner alone writes `HISTORY`, once, before it publishes the length.
        let n = ring.snapshot(unsafe { &mut *HISTORY.get() });
        HISTORY_LEN.store(n as u32, Ordering::Release);
    }
}

fn console_history() -> &'static [u8] {
    let n = (HISTORY_LEN.load(Ordering::Acquire) as usize).min(CONSOLE_SIZE);
    // SAFETY: the first `n` bytes were written before `HISTORY_LEN` was published and never change.
    unsafe { core::slice::from_raw_parts(HISTORY.get() as *const u8, n) }
}

/// Writes this boot's crash slot: the fault a vector staged on this core, else a panic; the
/// console as the fault found it, then the report. The watchdog gets `CRASH_SLOT_BUDGET_MS`
/// for the write, once an image is ready for it. The outcome joins the report and the crash
/// record.
fn write_crash_slot(hz: u64) {
    let core = super::core_index() as u32;
    if FATAL_OWNER.load(Ordering::Acquire) != core {
        return;
    }
    let detail = CrashDetail::new(CrashArch::Aarch64, CrashReason::Panic, core, timer::monotonic_ns());
    let capture = crash_harvest::capture(&detail, None, |slot| {
        let (len, _) = crash_lens();
        // SAFETY: `len` came from `crash_lens`.
        slot.push_console(console_history(), unsafe { crash_bytes(0, len) });
    }, |block_offset, bytes| {
        if hz != 0 {
            let _ = Watchdog::new(soc_mmio()).start(hz, CRASH_SLOT_BUDGET_MS);
        }
        rk3399_sd::fatal_write_crash_slot(block_offset, bytes)
    });
    let mut line = [0; 128];
    let len = {
        let mut w = SliceWriter { buf: &mut line, len: 0 };
        crash_harvest::describe(capture, &mut w);
        w.len
    };
    append_fatal_bytes(&line[..len]);
    flush_fatal();
}

fn flush_fatal() {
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
                if flushed == 0 { p.end_record(); }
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
                if flushed == 0 { p.end_record(); }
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
    FATAL_OWNER.load(Ordering::Acquire) != u32::MAX
}

/// Names what a handoff could not stop, in the crash record: a reset follows, and nothing else
/// tells the next boot why. Takes no lock.
///
/// # Safety
/// As for [`handoff_after_quiesce`]: this core is the only one running and nothing else writes
/// the record.
pub unsafe fn note_unquiet(name: &str) {
    let va = PSTORE_VA.load(Ordering::Acquire);
    if va == 0 { return; }
    // SAFETY: `init` opened the crash record at `va`; the caller is its sole writer.
    let bytes = unsafe { core::slice::from_raw_parts_mut(va as *mut u8, CRASH_RECORD_SIZE) };
    let Some(mut p) = Pstore::open(bytes) else { return };
    for part in ["[kexec] resetting instead: not stopped: ", name, "\n"] { p.append(part.as_bytes()); }
    p.end_record();
    mmu::dcache_clean_range(va, CRASH_RECORD_SIZE);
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
