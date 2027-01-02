//! Sleeping kernel mutexes use the scheduler's futex queues once a thread is running.
//!
//! A thread that blocks on a contended mutex publishes the wait on the wait board: the rank it
//! wants, the thread that held it and when the wait began. A watchdog or a fatal path on any
//! CPU reads the board without a lock and without touching a thread that may be gone.
use super::futex::{futex_wait, futex_wake};
use crate::arch::x86_64::percpu::{self, cpu};
use crate::arch::x86_64::time::{monotonic_ns, ticks_to_ns};
use crate::arch::x86_64::X64;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use makepad_os_core::lockdep::{rank, LockWait, MutexWait};
use makepad_os_core::{hal::Arch, sync::KMutexBackend};

pub struct X64MutexBackend;

/// The running thread's id, 0 before this core has a scheduler. Thread ids start at 1. Read
/// with interrupts off: the caller cannot move to another core between the two loads.
fn current_tid() -> u64 {
    let saved = X64::disable_irqs();
    // SAFETY: CURRENT names the calling thread, alive for the whole call.
    let tid = unsafe { super::current_ptr().as_ref() }.map_or(0, |t| t.tid);
    X64::restore_irqs(saved);
    tid
}

/// Threads blocked on a contended mutex at the same moment, as many as the board shows.
const WAIT_BOARD: usize = 64;

struct BoardSlot {
    /// The waiting thread, 0 when the slot is free.
    tid: AtomicU64,
    wait: LockWait,
}

static BOARD: [BoardSlot; WAIT_BOARD] = [const { BoardSlot { tid: AtomicU64::new(0), wait: LockWait::new() } }; WAIT_BOARD];
/// Waits that found the board full: they block as usual, and the report counts them.
static UNBOARDED: AtomicU32 = AtomicU32::new(0);

impl KMutexBackend for X64MutexBackend {
    type Arch = X64;

    fn wait(word: &AtomicU32, expected: u32) {
        if super::current_ptr().is_null() {
            X64::pause();
            return;
        }
        futex_wait(word, expected, None);
    }

    fn wake_one(word: &AtomicU32) { futex_wake(word, 1); }

    fn current_thread() -> u64 { current_tid() }

    fn note_wait_begin(rank: u8, owner: u64) {
        let tid = current_tid();
        if tid == 0 {
            return;
        }
        match BOARD.iter().find(|s| s.tid.compare_exchange(0, tid, Ordering::Acquire, Ordering::Relaxed).is_ok()) {
            Some(slot) => slot.wait.begin(rank, owner, X64::read_timestamp_ticks()),
            None => { UNBOARDED.fetch_add(1, Ordering::Relaxed); }
        }
    }

    fn note_wait_end(_rank: u8) {
        let tid = current_tid();
        if tid == 0 {
            return;
        }
        match BOARD.iter().find(|s| s.tid.load(Ordering::Relaxed) == tid) {
            Some(slot) => {
                slot.wait.end();
                slot.tid.store(0, Ordering::Release);
            }
            None => { UNBOARDED.fetch_sub(1, Ordering::Relaxed); }
        }
    }
}

pub type KMutex<T, const RANK: u8> = makepad_os_core::sync::KMutex<T, X64MutexBackend, RANK>;
pub type KMutexGuard<'a, T, const RANK: u8> = makepad_os_core::sync::KMutexGuard<'a, T, X64MutexBackend, RANK>;

/// The mutex wait `tid` has published, if it is blocked on one.
pub fn wait_of(tid: u64) -> Option<MutexWait> {
    BOARD.iter().filter(|s| s.tid.load(Ordering::Acquire) == tid).find_map(|s| s.wait.observe())
}

/// When the longest wait for a mutex of `rank` still outstanding began, for a watchdog.
pub fn oldest_wait_ns(rank: u8) -> Option<u64> {
    let since = BOARD.iter().filter(|s| s.tid.load(Ordering::Acquire) != 0).filter_map(|s| s.wait.observe())
        .filter(|w| w.rank == rank).map(|w| w.since_ticks).min()?;
    Some(monotonic_ns().saturating_sub(ticks_to_ns(X64::read_timestamp_ticks().saturating_sub(since))))
}

/// Ranks as a list (`105,120`), from bit `b` = rank `base + b`.
struct Ranks(u64, u8);

impl fmt::Display for Ranks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 == 0 {
            return f.write_str("-");
        }
        let mut sep = "";
        for bit in (0..64).filter(|b| self.0 >> b & 1 != 0) {
            write!(f, "{sep}{}", u32::from(self.1) + bit)?;
            sep = ",";
        }
        Ok(())
    }
}

/// Every CPU's held and awaited lock ranks and every published mutex wait with the thread that
/// held the mutex, for a hang or crash report. Lock-free and bounded, from any context; fields
/// may come from either side of a concurrent change.
pub fn write_lock_report(w: &mut dyn Write) {
    let now = X64::read_timestamp_ticks();
    let age_ms = |since: u64| ticks_to_ns(now.saturating_sub(since)) / 1_000_000;
    for core in 0..percpu::cpu_count() {
        let c = cpu(core);
        if !c.online.load(Ordering::Acquire) {
            continue;
        }
        let o = c.lock_state.observe();
        let _ = write!(w, "[locks] cpu{} tid={} spin={} mutex={}", core, c.current_tid.load(Ordering::Relaxed),
            Ranks(o.held_spin_mask, 0), Ranks(o.held_mutex_mask, rank::KMUTEX_MIN));
        if let Some((rank, since)) = o.waiting_spin {
            let _ = write!(w, " spinning_for={} {}ms", rank, age_ms(since));
        }
        if o.legacy_spin_depth != 0 || o.irq_depth != 0 {
            let _ = write!(w, " legacy={} irq={}", o.legacy_spin_depth, o.irq_depth);
        }
        let _ = writeln!(w);
    }
    for slot in &BOARD {
        let tid = slot.tid.load(Ordering::Acquire);
        let Some(wait) = slot.wait.observe().filter(|_| tid != 0) else { continue };
        let _ = match wait.owner {
            Some(owner) => writeln!(w, "[locks] tid={} waits for rank {} held by tid={} for {}ms", tid, wait.rank, owner, age_ms(wait.since_ticks)),
            None => writeln!(w, "[locks] tid={} waits for rank {} (holder unknown) for {}ms", tid, wait.rank, age_ms(wait.since_ticks)),
        };
    }
    let unboarded = UNBOARDED.load(Ordering::Relaxed);
    if unboarded != 0 {
        let _ = writeln!(w, "[locks] {} more mutex waits than the board shows", unboarded);
    }
}
