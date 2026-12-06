//! Live console snapshot and the warm-boot crash record. Fatal writers never wait for a
//! lock that might have been held by the faulting instruction.
use super::{mmu, rk3399_boot::RAMOOPS, timer};
use core::sync::atomic::{AtomicBool, Ordering};
use makepad_os_core::{abi::Pstore, arm64::ConsoleRing, sync::TicketSpinLock};

pub const CONSOLE_SIZE: usize = 64 << 10;
static CONSOLE: TicketSpinLock<ConsoleRing<CONSOLE_SIZE>> = TicketSpinLock::new(ConsoleRing::new());
static STORE: TicketSpinLock<Option<Pstore<'static>>> = TicketSpinLock::new(None);
static FAULT: AtomicBool = AtomicBool::new(false);

pub fn init() -> (u64, u64) {
    let va = mmu::phys_to_virt(RAMOOPS.base);
    // SAFETY: boot reserved this entire region and mapped it as normal memory. STORE has
    // exclusive access until the next kernel epoch.
    let bytes = unsafe { core::slice::from_raw_parts_mut(va as *mut u8, RAMOOPS.size as usize) };
    let mut store = STORE.lock();
    *store = Pstore::open(bytes);
    store.as_ref().map_or((0, 0), Pstore::baton)
}

pub fn append(bytes: &[u8], fatal: bool) {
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
            mmu::dcache_clean_range(mmu::phys_to_virt(RAMOOPS.base), RAMOOPS.size as usize);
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
        mmu::dcache_clean_range(mmu::phys_to_virt(RAMOOPS.base), RAMOOPS.size as usize);
    }
}
