//! Live console snapshot and the warm-boot crash record. Fatal writers never wait for a
//! lock that might have been held by the faulting instruction.
//!
//! `RAMOOPS` is the area the stock Linux kernels on this board give ramoops (`mem_address`
//! 0x110000: one 128 KiB dump record, then a 512 KiB console zone, then pmsg). The crash record
//! uses the dump record's 128 KiB. The console zone holds a copy of this console in Linux's
//! `persistent_ram` format: it survives a watchdog reset or a warm power cycle, so after a hang
//! the next stock boot shows the last MakepadOS console in `/sys/fs/pstore/console-ramoops-0`.
use super::{mmu, rk3399_boot::RAMOOPS, timer};
use core::sync::atomic::{AtomicBool, Ordering};
use makepad_os_core::{abi::Pstore, arm64::ConsoleRing, sync::TicketSpinLock};

pub const CONSOLE_SIZE: usize = 64 << 10;
static CONSOLE: TicketSpinLock<ConsoleRing<CONSOLE_SIZE>> = TicketSpinLock::new(ConsoleRing::new());
static STORE: TicketSpinLock<Option<Pstore<'static>>> = TicketSpinLock::new(None);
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
static LINUX_CONSOLE: TicketSpinLock<(u64, usize, bool)> = TicketSpinLock::new((0, 0, false));

pub fn init() -> (u64, u64) {
    let va = mmu::phys_to_virt(RAMOOPS.base);
    // SAFETY: boot reserved this entire region and mapped it as normal memory. STORE has
    // exclusive access to the crash record until the next kernel epoch.
    let bytes = unsafe { core::slice::from_raw_parts_mut(va as *mut u8, CRASH_RECORD_SIZE) };
    let mut store = STORE.lock();
    *store = Pstore::open(bytes);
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

pub fn append(bytes: &[u8], fatal: bool) {
    if fatal {
        if let Some(mut zone) = LINUX_CONSOLE.try_lock() {
            linux_console_append(&mut zone, bytes);
        }
    } else {
        linux_console_append(&mut LINUX_CONSOLE.lock(), bytes);
    }
    if fatal {
        FAULT.store(true, Ordering::Release);
        if let Some(mut ring) = CONSOLE.try_lock() {
            ring.append(bytes);
        }
        if let Some(mut store) = STORE.try_lock() {
            if let Some(p) = store.as_mut() {
                p.append(bytes);
            }
        }
    } else {
        CONSOLE.lock().append(bytes);
    }
}

pub fn console_read_snapshot(out: &mut [u8]) -> usize {
    CONSOLE.lock().snapshot(out)
}

pub fn crash_read_snapshot(out: &mut [u8]) -> usize {
    let guard = STORE.lock();
    let Some(p) = guard.as_ref() else { return 0 };
    let (a, b) = p.text();
    let n = a.len().min(out.len());
    out[..n].copy_from_slice(&a[..n]);
    let m = b.len().min(out.len() - n);
    out[n..n + m].copy_from_slice(&b[..m]);
    n + m
}

pub fn finish_fault() {
    FAULT.store(true, Ordering::Release);
    if let Some(mut guard) = STORE.try_lock() {
        if let Some(p) = guard.as_mut() {
            p.end_record();
            mmu::dcache_clean_range(mmu::phys_to_virt(RAMOOPS.base), CRASH_RECORD_SIZE);
        }
    }
}

pub fn faulted() -> bool {
    FAULT.load(Ordering::Acquire)
}

pub fn handoff() {
    let mut guard = STORE.lock();
    if let Some(p) = guard.as_mut() {
        let (epoch, elapsed) = p.baton();
        p.set_baton(epoch.wrapping_add(1), elapsed.saturating_add(timer::monotonic_ns() / 1_000_000));
        mmu::dcache_clean_range(mmu::phys_to_virt(RAMOOPS.base), CRASH_RECORD_SIZE);
    }
}
