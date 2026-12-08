//! Futex: sleep until a 32-bit word changes. 64 hash buckets, waiter nodes on the waiters' own
//! stacks, no allocation anywhere.
//!
//! No wake-up is lost: the word is re-checked under the bucket lock, and the waiter is marked
//! as going to sleep before that lock is released, with interrupts off until it has switched
//! away. Blocking on a core in RT mode is an `RtFaultReason::BlockingLockInRtMode` trap.

use super::thread::Thread;
use super::{park_current, prepare_to_block, rt, wake};
use crate::arch::x86_64::percpu::{self, cpu_local};
use crate::arch::x86_64::time::monotonic_ns;
use crate::arch::x86_64::uaccess;
use crate::arch::x86_64::KLock;
use crate::arch::CurrentArch;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use makepad_os_core::hal::{Arch, RtFaultReason};
use makepad_os_core::sync::IrqGuard;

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

// The raw links are owned by the bucket's lock.
unsafe impl Send for Bucket {}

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

    /// Unlinks the first waiter `ok` accepts, stores `result` in it and returns its thread.
    /// After the bucket lock is released the node itself must not be touched again: its owner
    /// may already have returned.
    fn take(&mut self, result: u8, ok: impl Fn(&Waiter) -> bool) -> Option<*const Thread> {
        let mut cur = self.head;
        while !cur.is_null() {
            let w = unsafe { &mut *cur };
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
                let thread = w.thread;
                w.result.store(result, Ordering::Release);
                return Some(thread);
            }
            cur = w.next;
        }
        None
    }
}

static TABLE: [KLock<Bucket>; BUCKETS] = [const { KLock::new(Bucket { head: core::ptr::null_mut(), tail: core::ptr::null_mut() }) }; BUCKETS];
/// Waiters with a deadline; the timer tick looks at the table only while this is non-zero.
static TIMED_WAITERS: AtomicU32 = AtomicU32::new(0);
static EXPIRY_RUNNING: AtomicBool = AtomicBool::new(false);

fn bucket_of(addr: usize) -> &'static KLock<Bucket> {
    &TABLE[((addr >> 2).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) % BUCKETS]
}

fn blocking_in_rt_mode() -> bool {
    if percpu::ready() && cpu_local().in_rt_mode.load(Ordering::Acquire) {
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
    let bucket = bucket_of(key).lock();
    if addr.load(Ordering::Acquire) != expected {
        return FutexWaitResult::Mismatch;
    }
    enqueue_and_wait(bucket, key, deadline_ns)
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
        let bucket = bucket_of(addr).lock();
        match unsafe { uaccess::try_read_user_u32(addr, false) } {
            Ok(v) if v == expected => return Ok(enqueue_and_wait(bucket, addr, deadline_ns)),
            Ok(_) => return Ok(FutexWaitResult::Mismatch),
            Err(_) => drop(bucket),
        }
    }
    Ok(FutexWaitResult::Mismatch)
}

fn enqueue_and_wait(mut bucket: IrqGuard<'_, Bucket, CurrentArch>, key: usize, deadline_ns: u64) -> FutexWaitResult {
    let mut waiter = Waiter {
        addr: key,
        thread: core::ptr::null(),
        deadline_ns,
        result: AtomicU8::new(PENDING),
        prev: core::ptr::null_mut(),
        next: core::ptr::null_mut(),
    };
    if waiter.deadline_ns != 0 {
        TIMED_WAITERS.fetch_add(1, Ordering::AcqRel);
    }
    waiter.thread = prepare_to_block();
    bucket.push(&mut waiter);
    let saved = bucket.unlock_keep_irqs_off();
    // Exactly one wake-up follows every removal from the bucket, and it is consumed here:
    // either it cancels the sleep before the switch, or it queues this thread afterwards.
    park_current();
    CurrentArch::restore_irqs(saved);
    if waiter.deadline_ns != 0 {
        TIMED_WAITERS.fetch_sub(1, Ordering::AcqRel);
    }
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
    let bucket = bucket_of(key);
    let mut woken = 0;
    while woken < max_count {
        let Some(thread) = bucket.lock().take(WOKEN, |w| w.addr == key) else { break };
        wake(thread);
        woken += 1;
    }
    woken
}

/// Called from the timer tick: wakes every waiter whose deadline has passed.
pub fn expire_timeouts() {
    if TIMED_WAITERS.load(Ordering::Acquire) == 0 || EXPIRY_RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    let now = monotonic_ns();
    for bucket in &TABLE {
        loop {
            // The bucket lock is released at the end of this statement, before the wake-up:
            // `wake` takes a runqueue lock and may send an IPI, and a waiter that sees its
            // result may reuse the bucket at once. (A `while let` would hold the lock across
            // the body in the 2021 edition.)
            let Some(thread) = bucket.lock().take(TIMED_OUT, |w| w.deadline_ns != 0 && w.deadline_ns <= now) else { break };
            wake(thread);
        }
    }
    EXPIRY_RUNNING.store(false, Ordering::Release);
}
