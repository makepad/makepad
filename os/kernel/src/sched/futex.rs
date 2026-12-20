//! Futex: sleep until a 32-bit word changes. 64 hash buckets, waiter nodes on the waiters' own
//! stacks, no allocation anywhere.
//!
//! No wake-up is lost: the word is re-checked under the bucket lock, and the waiter is marked
//! as going to sleep before that lock is released, with interrupts off until it has switched
//! away. Blocking on a core in RT mode is an `RtFaultReason::BlockingLockInRtMode` trap.

use super::thread::Thread;
use super::{park_current, prepare_to_block, rt, wake};
use crate::arch::x86_64::time::monotonic_ns;
use crate::arch::x86_64::{apic, uaccess};
use crate::arch::x86_64::RankedKLock;
use crate::arch::CurrentArch;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use makepad_os_core::hal::{Arch, RtFaultReason};
use makepad_os_core::sync::{rank, RankedIrqGuard};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FutexWaitResult {
    Woken,
    Mismatch,
    TimedOut,
}

const BUCKETS: usize = 64;
const PENDING: u8 = 0;
const WOKEN: u8 = 1;
const TIMED_OUT: u8 = 2;

/// Lives on the waiting thread's stack from `futex_wait`'s entry to its return.
struct Waiter {
    addr: usize,
    thread: *const Thread,
    deadline_ns: u64, // 0 = none
    result: AtomicU8,
    prev: *mut Waiter,
    next: *mut Waiter,
}

struct Bucket {
    head: *mut Waiter,
    tail: *mut Waiter,
}

// SAFETY: the raw links are owned by the bucket's lock.
unsafe impl Send for Bucket {}

/// Removed in FIFO order while the bucket is locked. No other waker
/// can reach these waiters, including a timer or a thread kick.
struct WakeList {
    head: *mut Waiter,
    len: u32,
}

impl WakeList {
    fn deliver(self) -> u32 {
        let mut cur = self.head;
        for _ in 0..self.len {
            // SAFETY: the waiter stays on the blocked thread's stack until
            // this wake. Read both fields before it can return or wait again.
            let (next, thread) = unsafe { ((*cur).next, (*cur).thread) };
            cur = next;
            wake(thread);
        }
        self.len
    }
}

impl Bucket {
    fn push(&mut self, w: *mut Waiter) {
        unsafe {
            (*w).prev = self.tail;
            (*w).next = core::ptr::null_mut();
            if self.tail.is_null() {
                self.head = w;
            } else {
                (*self.tail).next = w;
            }
        }
        self.tail = w;
    }

    /// Detach the eligible waiters in one pass. A woken thread may preempt
    /// its waker and immediately go back to sleep on the same address.
    #[cfg_attr(relax, makepad::allow_effect(unbounded_loop, reason = "walks one bucket's waiter list: one node per blocked thread"))]
    fn take(&mut self, result: u8, limit: u32, mut ok: impl FnMut(&Waiter) -> bool) -> WakeList {
        let mut ready = WakeList { head: core::ptr::null_mut(), len: 0 };
        let mut tail = &mut ready.head;
        let mut cur = self.head;
        while ready.len < limit && !cur.is_null() {
            // SAFETY: the bucket lock owns the links until removal.
            let w = unsafe { &mut *cur };
            let next = w.next;
            if ok(w) {
                if w.prev.is_null() {
                    self.head = w.next;
                } else {
                    unsafe { (*w.prev).next = w.next };
                }
                if w.next.is_null() {
                    self.tail = w.prev;
                } else {
                    unsafe { (*w.next).prev = w.prev };
                }
                w.result.store(result, Ordering::Release);
                *tail = cur;
                tail = &mut w.next;
                ready.len += 1;
            }
            cur = next;
        }
        *tail = core::ptr::null_mut();
        ready
    }
}

#[repr(align(64))]
struct Slot {
    bucket: RankedKLock<Bucket, { rank::FUTEX }>,
    /// No waiter here expires before this; `u64::MAX` when none has a deadline. Changed under
    /// the bucket's lock, read without it. A normal wake can leave it early, which costs one
    /// walk of this bucket when it comes due.
    min_deadline_ns: AtomicU64,
}

static TABLE: [Slot; BUCKETS] = [const {
    Slot { bucket: RankedKLock::new(Bucket { head: core::ptr::null_mut(), tail: core::ptr::null_mut() }), min_deadline_ns: AtomicU64::new(u64::MAX) }
}; BUCKETS];
/// No waiter anywhere expires before this: nothing at all is read of the table until then.
static NEXT_DEADLINE_NS: AtomicU64 = AtomicU64::new(u64::MAX);
static EXPIRY_RUNNING: AtomicBool = AtomicBool::new(false);
/// Scans of the table, and the bucket locks they took.
#[cfg(feature = "selftest")]
pub static EXPIRY_SCANS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "selftest")]
pub static EXPIRY_LOCKS: AtomicU64 = AtomicU64::new(0);

pub fn next_deadline_ns() -> u64 {
    NEXT_DEADLINE_NS.load(Ordering::Acquire)
}

fn slot_of(addr: usize) -> &'static Slot {
    &TABLE[((addr >> 2).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) % BUCKETS]
}

fn blocking_in_rt_mode() -> bool {
    if CurrentArch::in_rt_mode() {
        rt::rt_fault_trap(RtFaultReason::BlockingLockInRtMode);
        return true; // reached only under a test's trap hook
    }
    false
}

fn deadline(timeout_ns: Option<u64>) -> u64 {
    timeout_ns.map_or(0, |ns| monotonic_ns().saturating_add(ns).max(1))
}

/// Trusted kernel words stay mapped while the caller owns the reference.
pub fn futex_wait(addr: &AtomicU32, expected: u32, timeout_ns: Option<u64>) -> FutexWaitResult {
    if blocking_in_rt_mode() {
        return FutexWaitResult::Mismatch;
    }
    let key = addr as *const AtomicU32 as usize;
    let deadline_ns = deadline(timeout_ns);
    let slot = slot_of(key);
    let bucket = slot.bucket.lock();
    if addr.load(Ordering::Acquire) != expected {
        return FutexWaitResult::Mismatch;
    }
    enqueue_and_wait(slot, bucket, key, deadline_ns)
}

/// Page in a user word before locking, then verify it under the bucket without entering
/// the VMM. A concurrent decommit between the reads retries against the original deadline.
pub fn futex_wait_user(addr: usize, expected: u32, timeout_ns: Option<u64>) -> Result<FutexWaitResult, i32> {
    const MAX_UACCESS_RETRIES: usize = 8;
    if blocking_in_rt_mode() {
        return Ok(FutexWaitResult::Mismatch);
    }
    let deadline_ns = deadline(timeout_ns);
    for _ in 0..MAX_UACCESS_RETRIES {
        if unsafe { uaccess::try_read_user_u32(addr, true)? } != expected {
            return Ok(FutexWaitResult::Mismatch);
        }
        let slot = slot_of(addr);
        let bucket = slot.bucket.lock();
        match unsafe { uaccess::try_read_user_u32(addr, false) } {
            Ok(v) if v == expected => return Ok(enqueue_and_wait(slot, bucket, addr, deadline_ns)),
            Ok(_) => return Ok(FutexWaitResult::Mismatch),
            Err(_) => drop(bucket),
        }
    }
    Ok(FutexWaitResult::Mismatch)
}

fn enqueue_and_wait(slot: &Slot, mut bucket: RankedIrqGuard<'_, Bucket, CurrentArch, { rank::FUTEX }>, key: usize, deadline_ns: u64) -> FutexWaitResult {
    // A kick can wake this bucket before the PAL's waiter has joined it.
    // Recheck under the bucket lock so a later kick always finds the waiter.
    // Only the PAL's interruptible wait advertises its key in wait_addr.
    if super::with_current_jit(|jit| jit.wait_addr.load(Ordering::Acquire) == key as u64
        && jit.kick_pending.load(Ordering::Acquire)).unwrap_or(false) {
        return FutexWaitResult::Woken;
    }
    let mut waiter = Waiter {
        addr: key,
        thread: core::ptr::null(),
        deadline_ns,
        result: AtomicU8::new(PENDING),
        prev: core::ptr::null_mut(),
        next: core::ptr::null_mut(),
    };
    waiter.thread = prepare_to_block();
    bucket.push(&mut waiter);
    if deadline_ns != 0 {
        // The slot first: a scan that resets the table's minimum after this reads the slot's.
        slot.min_deadline_ns.fetch_min(deadline_ns, Ordering::SeqCst);
        NEXT_DEADLINE_NS.fetch_min(deadline_ns, Ordering::SeqCst);
    }
    let saved = bucket.unlock_keep_irqs_off();
    if deadline_ns != 0 {
        apic::timer_arm_earlier_deadline(deadline_ns);
    }
    // Exactly one wake-up follows every removal from the bucket, and it is consumed here:
    // either it cancels the sleep before the switch, or it queues this thread afterwards.
    park_current();
    CurrentArch::restore_irqs(saved);
    match waiter.result.load(Ordering::Acquire) {
        TIMED_OUT => FutexWaitResult::TimedOut,
        _ => FutexWaitResult::Woken,
    }
}

/// Wakes up to `max_count` threads waiting on `addr`; returns how many.
pub fn futex_wake(addr: &AtomicU32, max_count: u32) -> u32 {
    futex_wake_addr(addr as *const AtomicU32 as usize, max_count)
}

/// Wake by address alone, including after the page holding a user word has been unmapped.
pub fn futex_wake_addr(key: usize, max_count: u32) -> u32 {
    if blocking_in_rt_mode() {
        return 0;
    }
    let bucket = &slot_of(key).bucket;
    let mut waiters = bucket.lock();
    let ready = waiters.take(WOKEN, max_count, |w| w.addr == key);
    // An interactive waiter can outrank its waker and stay runnable until
    // a peer wakes. Deliver the entire snapshot before giving up this CPU.
    // Dropping the bucket restores IRQs, so timers and other CPUs progress.
    if ready.len > 1 { super::preempt_disable(); }
    drop(waiters);
    let count = ready.deliver();
    if count > 1 {
        let core = super::current_core();
        super::preempt_enable();
        // A local reschedule IPI may already have arrived during delivery.
        let waiting = super::CORES[core as usize].waiting.load(Ordering::SeqCst);
        super::notify(core, super::policy::first_waiting(waiting));
    }
    count
}

/// Wake expired waiters and return the next deadline for this core's timer.
///
/// Cost: one load until a deadline is due; then one load per bucket, and the lock of those that
/// hold a due one.
pub fn expire_timeouts() -> u64 {
    let next = next_deadline_ns();
    if next == u64::MAX || next > monotonic_ns() || EXPIRY_RUNNING.swap(true, Ordering::AcqRel) {
        return next;
    }
    // Every earlier fetch_min of the table's minimum followed one of its
    // slot's, so the scan sees it there. Every later one survives our final fetch_min.
    NEXT_DEADLINE_NS.store(u64::MAX, Ordering::SeqCst);
    let now = monotonic_ns();
    let mut remaining = u64::MAX;
    #[cfg(feature = "selftest")]
    EXPIRY_SCANS.fetch_add(1, Ordering::Relaxed);
    for slot in &TABLE {
        // No waiter with a deadline, or none due: its lock stays free.
        if slot.min_deadline_ns.load(Ordering::SeqCst) <= now {
            #[cfg(feature = "selftest")]
            EXPIRY_LOCKS.fetch_add(1, Ordering::Relaxed);
            // Drop the lock before wake() takes a runqueue lock or sends an IPI.
            let expired = {
                let mut bucket = slot.bucket.lock();
                let mut later = u64::MAX;
                let expired = bucket.take(TIMED_OUT, u32::MAX, |w| {
                    if w.deadline_ns > now {
                        later = later.min(w.deadline_ns);
                        false
                    } else {
                        w.deadline_ns != 0
                    }
                });
                slot.min_deadline_ns.store(later, Ordering::SeqCst);
                expired
            };
            expired.deliver();
        }
        remaining = remaining.min(slot.min_deadline_ns.load(Ordering::SeqCst));
    }
    let concurrent = NEXT_DEADLINE_NS.fetch_min(remaining, Ordering::SeqCst);
    EXPIRY_RUNNING.store(false, Ordering::Release);
    concurrent.min(remaining)
}
