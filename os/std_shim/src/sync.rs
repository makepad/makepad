//! This library's locks, on one futex engine.
//!
//! - `RawFutexMutex`: one word, 0 free, 1 held, 2 held with a thread asleep on it. The first
//!   word of a `pthread_mutex_t`, a mounted volume's I/O lock, a USB disk's block lock.
//! - `SignalMutex<T>` (the crate's `Lock<T>`): a `RawFutexMutex` that also keeps signal
//!   handlers off the holder (`pthread::hold_signals`), for the library's own tables.
//! - `RawFutexRwLock` / `FutexRwLock<T>`: a writer-fair reader-writer lock. A waiting writer
//!   closes admission to new readers; every unlock that sees a waiter wakes them all.
//! - `DrainBarrier`: calls in flight, drained by a closer that sleeps until the last leaves.
//!
//! A contended lock spins `LOCK_SPIN_LIMIT` times, then sleeps in `futex_wait`. Nothing here
//! calls `thread_yield`.

use crate::pthread::{futex_wait, futex_wake, hold_signals, release_signals};
use crate::EINVAL;
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU32, Ordering};

pub(crate) const LOCK_SPIN_LIMIT: u32 = 16;

const UNLOCKED: u32 = 0;
const LOCKED: u32 = 1;
const CONTENDED: u32 = 2;

// ---------------------------------------------------------------------------------------------
// RawFutexMutex
// ---------------------------------------------------------------------------------------------

/// A mutex in one `u32`: 0 free, 1 held, 2 held with a thread asleep on it.
#[repr(transparent)]
pub(crate) struct RawFutexMutex {
    state: AtomicU32,
}

const _: () = assert!(core::mem::size_of::<RawFutexMutex>() == 4 && core::mem::align_of::<RawFutexMutex>() == 4);

/// A held `RawFutexMutex`; dropping it unlocks.
pub(crate) struct RawFutexMutexGuard<'a> {
    lock: &'a RawFutexMutex,
}

impl RawFutexMutex {
    pub(crate) const fn new() -> Self {
        Self { state: AtomicU32::new(UNLOCKED) }
    }

    /// The mutex whose state is the `u32` at `word` (a `pthread_mutex_t`'s first word).
    ///
    /// # Safety
    /// `word` is valid, 4-byte aligned and only ever accessed atomically for `'a`.
    #[cfg_attr(test, allow(dead_code))] // the resident `pthread` calls it
    pub(crate) unsafe fn from_word<'a>(word: *const u32) -> &'a Self {
        &*(word as *const Self)
    }

    #[inline]
    fn try_lock_fast(&self) -> bool {
        self.state.compare_exchange(UNLOCKED, LOCKED, Ordering::Acquire, Ordering::Relaxed).is_ok()
    }

    /// A short spin for a holder that is about to let go. True when it took the lock.
    fn spin(&self) -> bool {
        for _ in 0..LOCK_SPIN_LIMIT {
            core::hint::spin_loop();
            if self.state.load(Ordering::Relaxed) == UNLOCKED && self.try_lock_fast() {
                return true;
            }
        }
        false
    }

    #[inline]
    pub(crate) fn lock_raw(&self) {
        if !self.try_lock_fast() {
            self.lock_contended();
        }
    }

    #[cold]
    fn lock_contended(&self) {
        if self.spin() {
            return;
        }
        while self.state.swap(CONTENDED, Ordering::Acquire) != UNLOCKED {
            if futex_wait(self.state.as_ptr(), CONTENDED, -1) == -EINVAL {
                core::hint::spin_loop();
            }
        }
    }

    #[inline]
    pub(crate) fn unlock_raw(&self) {
        if self.state.swap(UNLOCKED, Ordering::Release) == CONTENDED {
            futex_wake(self.state.as_ptr(), 1);
        }
    }

    pub(crate) fn lock(&self) -> RawFutexMutexGuard<'_> {
        self.lock_raw();
        RawFutexMutexGuard { lock: self }
    }
}

impl Drop for RawFutexMutexGuard<'_> {
    fn drop(&mut self) {
        self.lock.unlock_raw();
    }
}

// ---------------------------------------------------------------------------------------------
// SignalMutex
// ---------------------------------------------------------------------------------------------

/// A short lock for this library's own tables. Whoever holds one is never interrupted by a
/// signal handler (`pthread::hold_signals`): a handler that calls back into the library finds
/// every lock free. Nothing sleeps or calls out to the image's code while holding one.
///
/// A thread that sleeps waiting for one holds signals only for the locks it already has: a
/// kick that ends the sleep runs its handlers then and there when it holds none, and is put
/// off until the last one is released when it does.
pub(crate) struct SignalMutex<T> {
    raw: RawFutexMutex,
    value: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for SignalMutex<T> {}
unsafe impl<T: Send> Send for SignalMutex<T> {}

pub(crate) struct SignalMutexGuard<'a, T> {
    lock: &'a SignalMutex<T>,
}

impl<T> SignalMutex<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self { raw: RawFutexMutex::new(), value: UnsafeCell::new(value) }
    }

    #[inline]
    pub(crate) fn lock(&self) -> SignalMutexGuard<'_, T> {
        hold_signals();
        if !self.raw.try_lock_fast() {
            self.lock_contended();
        }
        SignalMutexGuard { lock: self }
    }

    #[cold]
    fn lock_contended(&self) {
        if self.raw.spin() {
            return;
        }
        while self.raw.state.swap(CONTENDED, Ordering::Acquire) != UNLOCKED {
            release_signals();
            let rc = futex_wait(self.raw.state.as_ptr(), CONTENDED, -1);
            hold_signals();
            if rc == -EINVAL {
                core::hint::spin_loop();
            }
        }
    }
}

impl<T> Deref for SignalMutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for SignalMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for SignalMutexGuard<'_, T> {
    fn drop(&mut self) {
        // Unlocked first: a deferred signal runs only once no lock of this library is held.
        self.lock.raw.unlock_raw();
        release_signals();
    }
}

// ---------------------------------------------------------------------------------------------
// RawFutexRwLock / FutexRwLock
// ---------------------------------------------------------------------------------------------

/// A writer holds the lock.
pub(crate) const RW_WRITER_ACTIVE: u32 = 1 << 31;
/// A writer waits: no new reader is admitted until it has had its turn.
pub(crate) const RW_WRITER_WAITING: u32 = 1 << 30;
/// A reader sleeps on the word.
pub(crate) const RW_READER_WAITING: u32 = 1 << 29;
/// How many readers hold the lock.
pub(crate) const RW_READER_MASK: u32 = 0x1FFF_FFFF;
const RW_WAITER_MASK: u32 = RW_WRITER_WAITING | RW_READER_WAITING;

/// A writer-fair reader-writer lock in one `u32` (a `pthread_rwlock_t`'s first word; its
/// all-zero static initialiser is the free lock).
///
/// A waiter's bit is only ever cleared by a writer's unlock, which then wakes every sleeper:
/// whoever still has to wait sets its bit again before it sleeps, so no wake-up is lost.
#[repr(transparent)]
pub(crate) struct RawFutexRwLock {
    state: AtomicU32,
}

const _: () = assert!(core::mem::size_of::<RawFutexRwLock>() == 4 && core::mem::align_of::<RawFutexRwLock>() == 4);

#[inline]
fn can_read(s: u32) -> bool {
    s & (RW_WRITER_ACTIVE | RW_WRITER_WAITING) == 0 && s & RW_READER_MASK < RW_READER_MASK
}

#[inline]
fn can_write(s: u32) -> bool {
    s & (RW_WRITER_ACTIVE | RW_READER_MASK) == 0
}

impl RawFutexRwLock {
    pub(crate) const fn new() -> Self {
        Self { state: AtomicU32::new(0) }
    }

    /// The lock whose state is the `u32` at `word` (a `pthread_rwlock_t`'s first word).
    ///
    /// # Safety
    /// `word` is valid, 4-byte aligned and only ever accessed atomically for `'a`.
    #[cfg_attr(test, allow(dead_code))] // the resident `pthread` calls it
    pub(crate) unsafe fn from_word<'a>(word: *const u32) -> &'a Self {
        &*(word as *const Self)
    }

    #[inline]
    fn try_read(&self, s: u32) -> bool {
        can_read(s) && self.state.compare_exchange(s, s + 1, Ordering::Acquire, Ordering::Relaxed).is_ok()
    }

    /// Takes the lock for a writer, keeping the waiters' bits so its unlock wakes them.
    #[inline]
    fn try_write(&self, s: u32) -> bool {
        can_write(s)
            && self
                .state
                .compare_exchange(s, RW_WRITER_ACTIVE | (s & RW_WAITER_MASK), Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
    }

    /// Sets `bit` and sleeps while the word still reads `s` with it. Returns at once when the
    /// word moved on before the bit could be set: the caller looks again either way.
    fn park<const MASK_SIGNALS: bool>(&self, s: u32, bit: u32) {
        let expected = s | bit;
        if expected != s && self.state.compare_exchange(s, expected, Ordering::Relaxed, Ordering::Relaxed).is_err() {
            return;
        }
        if MASK_SIGNALS {
            release_signals();
        }
        let rc = futex_wait(self.state.as_ptr(), expected, -1);
        if MASK_SIGNALS {
            hold_signals();
        }
        if rc == -EINVAL {
            core::hint::spin_loop();
        }
    }

    #[inline]
    fn read_lock_inner<const MASK_SIGNALS: bool>(&self) {
        if MASK_SIGNALS {
            hold_signals();
        }
        if !self.try_read(self.state.load(Ordering::Relaxed)) {
            self.read_lock_contended::<MASK_SIGNALS>();
        }
    }

    #[cold]
    fn read_lock_contended<const MASK_SIGNALS: bool>(&self) {
        for _ in 0..LOCK_SPIN_LIMIT {
            core::hint::spin_loop();
            if self.try_read(self.state.load(Ordering::Relaxed)) {
                return;
            }
        }
        loop {
            let s = self.state.load(Ordering::Relaxed);
            if can_read(s) {
                if self.try_read(s) {
                    return;
                }
            } else {
                self.park::<MASK_SIGNALS>(s, RW_READER_WAITING);
            }
        }
    }

    #[inline]
    fn write_lock_inner<const MASK_SIGNALS: bool>(&self) {
        if MASK_SIGNALS {
            hold_signals();
        }
        if !self.try_write(self.state.load(Ordering::Relaxed)) {
            self.write_lock_contended::<MASK_SIGNALS>();
        }
    }

    #[cold]
    fn write_lock_contended<const MASK_SIGNALS: bool>(&self) {
        for _ in 0..LOCK_SPIN_LIMIT {
            core::hint::spin_loop();
            if self.try_write(self.state.load(Ordering::Relaxed)) {
                return;
            }
        }
        loop {
            let s = self.state.load(Ordering::Relaxed);
            if can_write(s) {
                if self.try_write(s) {
                    return;
                }
            } else {
                self.park::<MASK_SIGNALS>(s, RW_WRITER_WAITING);
            }
        }
    }

    pub(crate) fn read_lock_raw(&self) {
        self.read_lock_inner::<false>();
    }

    pub(crate) fn write_lock_raw(&self) {
        self.write_lock_inner::<false>();
    }

    /// Leaves a read hold. The last reader out wakes the waiters; `RW_WRITER_WAITING` stays
    /// set, so the readers it wakes cannot barge ahead of the writer.
    #[inline]
    pub(crate) fn read_unlock_raw(&self) {
        let prev = self.state.fetch_sub(1, Ordering::Release);
        let readers = prev & RW_READER_MASK;
        if (readers == 1 && prev & RW_WAITER_MASK != 0) || (readers == RW_READER_MASK && prev & RW_READER_WAITING != 0) {
            futex_wake(self.state.as_ptr(), u32::MAX);
        }
    }

    /// Leaves the write hold in one atomic step, and wakes every sleeper when there is one.
    #[inline]
    pub(crate) fn write_unlock_raw(&self) {
        if self.state.swap(0, Ordering::Release) & RW_WAITER_MASK != 0 {
            futex_wake(self.state.as_ptr(), u32::MAX);
        }
    }

    /// `pthread_rwlock_unlock`: the caller holds the lock, for reading or for writing.
    pub(crate) fn unlock_raw(&self) {
        if self.state.load(Ordering::Relaxed) & RW_WRITER_ACTIVE != 0 {
            self.write_unlock_raw();
        } else {
            self.read_unlock_raw();
        }
    }

    #[cfg(test)]
    pub(crate) fn raw_state(&self) -> u32 {
        self.state.load(Ordering::Relaxed)
    }
}

/// A `RawFutexRwLock` over a value, holding signals off its holders like `SignalMutex`.
pub(crate) struct FutexRwLock<T> {
    raw: RawFutexRwLock,
    value: UnsafeCell<T>,
}

unsafe impl<T: Send + Sync> Sync for FutexRwLock<T> {}
unsafe impl<T: Send> Send for FutexRwLock<T> {}

pub(crate) struct FutexRwReadGuard<'a, T> {
    lock: &'a FutexRwLock<T>,
}

pub(crate) struct FutexRwWriteGuard<'a, T> {
    lock: &'a FutexRwLock<T>,
}

impl<T> FutexRwLock<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self { raw: RawFutexRwLock::new(), value: UnsafeCell::new(value) }
    }

    pub(crate) fn read(&self) -> FutexRwReadGuard<'_, T> {
        self.raw.read_lock_inner::<true>();
        FutexRwReadGuard { lock: self }
    }

    pub(crate) fn write(&self) -> FutexRwWriteGuard<'_, T> {
        self.raw.write_lock_inner::<true>();
        FutexRwWriteGuard { lock: self }
    }

    #[cfg(test)]
    pub(crate) fn raw_state(&self) -> u32 {
        self.raw.raw_state()
    }
}

impl<T> Deref for FutexRwReadGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> Drop for FutexRwReadGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.raw.read_unlock_raw();
        release_signals();
    }
}

impl<T> Deref for FutexRwWriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for FutexRwWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for FutexRwWriteGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.raw.write_unlock_raw();
        release_signals();
    }
}

// ---------------------------------------------------------------------------------------------
// DrainBarrier
// ---------------------------------------------------------------------------------------------

const CLOSING: u32 = 1 << 31;
const COUNT_MASK: u32 = !CLOSING;

/// In-flight call counter that a closer drains by sleeping on a futex, never by yielding.
/// `state`: bit 31 `CLOSING`, bits 0..30 the calls in flight.
pub(crate) struct DrainBarrier {
    state: AtomicU32,
}

/// One admitted call; dropping it leaves the barrier and wakes a closer waiting for the last.
pub(crate) struct DrainGuard<'a> {
    barrier: &'a DrainBarrier,
}

impl DrainBarrier {
    /// Open: `enter` admits calls.
    pub(crate) const fn new() -> Self {
        Self { state: AtomicU32::new(0) }
    }

    /// Closed until `reopen`.
    #[allow(dead_code)]
    pub(crate) const fn new_closed() -> Self {
        Self { state: AtomicU32::new(CLOSING) }
    }

    /// Admits a call unless the barrier is closing or closed.
    pub(crate) fn enter(&self) -> Option<DrainGuard<'_>> {
        let mut s = self.state.load(Ordering::Relaxed);
        loop {
            // The count never grows into `CLOSING`.
            if s & CLOSING != 0 || s >= COUNT_MASK {
                return None;
            }
            match self.state.compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed) {
                Ok(_) => return Some(DrainGuard { barrier: self }),
                Err(now) => s = now,
            }
        }
    }

    /// Refuses new calls, then sleeps until every admitted call has left.
    pub(crate) fn close_and_drain(&self) {
        let mut s = self.state.fetch_or(CLOSING, Ordering::AcqRel) | CLOSING;
        while (s & COUNT_MASK) != 0 {
            if futex_wait(self.state.as_ptr(), s, -1) == -EINVAL {
                core::hint::spin_loop();
            }
            s = self.state.load(Ordering::Acquire);
        }
    }

    /// Opens a drained barrier again (a re-registered table).
    #[allow(dead_code)]
    pub(crate) fn reopen(&self) {
        debug_assert_eq!(self.state.load(Ordering::Acquire), CLOSING);
        self.state.store(0, Ordering::Release);
    }
}

impl Drop for DrainGuard<'_> {
    fn drop(&mut self) {
        let prev = self.barrier.state.fetch_sub(1, Ordering::Release);
        if prev == (CLOSING | 1) {
            futex_wake(self.barrier.state.as_ptr(), u32::MAX);
        }
    }
}

#[cfg(all(test, feature = "self-tests"))]
mod tests {
    use super::*;
    use crate::fs_store::test_env::{await_parked, futex_eintrs, kick, pal_counts, signals_delivered, TEST_SERIAL};
    use crate::pthread::lock_depth;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    /// Holds the calling thread for `us` microseconds without sleeping, so the hold is not
    /// stretched by the host's timer slack.
    fn busy_hold(us: u64) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_micros(us) {
            core::hint::spin_loop();
        }
    }

    #[test]
    fn test_pthread_rwlock_writer_not_starved_under_reader_flood() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let lock = RawFutexRwLock::new();
        let stop = AtomicBool::new(false);
        let reads = AtomicUsize::new(0);
        let before = pal_counts();
        let mut waits = Vec::new();
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        lock.read_lock_raw();
                        busy_hold(50);
                        lock.unlock_raw();
                        reads.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
            for _ in 0..5 {
                // The readers flood the lock again before every attempt.
                let seen = reads.load(Ordering::Relaxed);
                while reads.load(Ordering::Relaxed) < seen + 40 {
                    std::thread::yield_now();
                }
                let start = Instant::now();
                lock.write_lock_raw();
                waits.push(start.elapsed());
                assert_eq!(lock.raw_state() & RW_READER_MASK, 0, "a writer holds the lock alongside readers");
                lock.unlock_raw();
            }
            stop.store(true, Ordering::Relaxed);
        });
        let [futex_waits, futex_wakes, yields] = pal_counts();
        let worst = waits.iter().max().copied().unwrap();
        assert!(worst < Duration::from_millis(5), "a writer waited {worst:?} behind a reader flood: {waits:?}");
        assert!(futex_waits > before[0], "the contended lock must sleep in futex_wait");
        assert!(futex_wakes > before[1], "the last reader out must futex_wake the writer");
        assert_eq!(yields, before[2], "the rwlock must not call thread_yield");
        assert_eq!(lock.raw_state(), 0, "the lock is free once everyone left");
    }

    #[test]
    fn test_pthread_rwlock_unlock_no_lost_wakeup() {
        const READERS: usize = 6;
        const WRITERS: usize = 2;
        const OPS_PER_THREAD: u64 = 50_000 / (READERS + WRITERS) as u64;
        let _serial = TEST_SERIAL.lock().unwrap();
        // `(lock, a, b)`: a writer moves both halves together, so `a != b` is a torn read.
        let shared = Arc::new((
            RawFutexRwLock::new(),
            AtomicU64::new(0),
            AtomicU64::new(0),
            std::sync::Barrier::new(READERS + WRITERS),
        ));
        let before = pal_counts();
        let (done_tx, done) = mpsc::channel();
        for t in 0..READERS + WRITERS {
            let (shared, done_tx) = (shared.clone(), done_tx.clone());
            std::thread::spawn(move || {
                let (lock, a, b, start) = &*shared;
                let writer = t < WRITERS;
                let mut torn = 0u64;
                start.wait();
                for i in 0..OPS_PER_THREAD {
                    if writer {
                        lock.write_lock_raw();
                        let now = a.load(Ordering::Relaxed);
                        torn += u64::from(now != b.load(Ordering::Relaxed));
                        a.store(now + 1, Ordering::Relaxed);
                        // Hold past LOCK_SPIN_LIMIT periodically so contenders deterministically
                        // park in futex_wait/futex_wake even under fast O3 codegen.
                        let spins = if i & 127 == 0 { LOCK_SPIN_LIMIT * 8 } else { 1 };
                        for _ in 0..spins {
                            core::hint::spin_loop();
                        }
                        b.store(now + 1, Ordering::Relaxed);
                    } else {
                        lock.read_lock_raw();
                        torn += u64::from(a.load(Ordering::Relaxed) != b.load(Ordering::Relaxed));
                    }
                    lock.unlock_raw();
                }
                done_tx.send(torn).unwrap();
            });
        }
        let mut torn = 0;
        for _ in 0..READERS + WRITERS {
            // A lost wake-up leaves a thread asleep for good: report it instead of hanging.
            torn += done.recv_timeout(Duration::from_secs(20)).expect("a thread hung in the rwlock: lost wake-up");
        }
        let (lock, a, b, _) = &*shared;
        let [waits, wakes, yields] = pal_counts();
        assert!(waits > before[0] && wakes > before[1], "the hammer must take the sleep and wake-up paths");
        assert_eq!(torn, 0, "a reader or writer saw a half-written pair");
        assert_eq!(a.load(Ordering::Relaxed), WRITERS as u64 * OPS_PER_THREAD, "a write was lost");
        assert_eq!(b.load(Ordering::Relaxed), WRITERS as u64 * OPS_PER_THREAD, "a write was lost");
        assert_eq!(lock.raw_state(), 0, "the lock word is free and carries no stale waiter bit");
        assert_eq!(yields, before[2], "the rwlock must not call thread_yield");
    }

    #[test]
    fn test_signal_mutex_nested_lock_depth_defers_signal_cleanly() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let outer = SignalMutex::new(0u32);
        let inner = SignalMutex::new(0u32);
        let before = pal_counts();
        let (eintrs_before, delivered_before) = (futex_eintrs(), signals_delivered());
        let delivered = || signals_delivered() - delivered_before;
        let (on_inner, after_inner, after_outer) = std::thread::scope(|s| {
            let held_inner = inner.lock();
            let worker = s.spawn(|| {
                let a = outer.lock();
                let b = inner.lock(); // parks: the test thread holds it
                let on_inner = (lock_depth(), delivered());
                drop(b);
                let after_inner = (lock_depth(), delivered());
                drop(a);
                (on_inner, after_inner, (lock_depth(), delivered()))
            });
            await_parked(1);
            // `pthread_kill`: a signal raised for the sleeper, which the kick wakes with EINTR.
            kick(worker.thread().id());
            // It goes back to sleep on the inner lock without running the handler.
            await_parked(1);
            assert_eq!(futex_eintrs() - eintrs_before, 1, "the kick ends the sleep once");
            assert_eq!(delivered(), 0, "a handler ran while the outer lock was held");
            drop(held_inner);
            worker.join().unwrap()
        });
        let [waits, wakes, yields] = pal_counts();
        assert_eq!(on_inner, (2, 0), "holding both locks: depth 2, the signal put off");
        assert_eq!(after_inner, (1, 0), "holding the outer lock: depth 1, the signal still put off");
        assert_eq!(after_outer, (0, 1), "the signal runs as soon as the outer lock is released");
        assert_eq!(waits - before[0], 2, "one sleep before the kick and one after it: EINTR must not spin");
        assert!(wakes > before[1], "the inner lock's release must futex_wake the sleeper");
        assert_eq!(yields, before[2], "the lock must not call thread_yield");
        assert_eq!(futex_eintrs() - eintrs_before, 1);
    }
}
