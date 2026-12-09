//! Spin locks for kernel and loader code.
//!
//! `TicketSpinLock` is fair (FIFO). `IrqSpinLock` also disables local interrupts through the
//! `Arch` it is given. `RankedIrqSpinLock` also validates lock order on tracked CPUs and
//! checks the architecture's Hard-RT mode before taking a lock without `LOCK_FLAG_RT_SAFE`.

use crate::hal::Arch;
pub use crate::lockdep::{
    self, assert_alloc_allowed, check_mutex_acquire, enter_mutex, exit_mutex, rank, IrqDepthGuard,
    KMutexLockdepGuard, LockCheckState, SpinExit, LOCK_FLAG_ALL_MASK, LOCK_FLAG_NONE,
    LOCK_FLAG_NO_ALLOC, LOCK_FLAG_RT_SAFE,
};
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};

pub struct TicketSpinLock<T> {
    next: AtomicU32,
    owner: AtomicU32,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for TicketSpinLock<T> {}
unsafe impl<T: Send> Send for TicketSpinLock<T> {}

pub struct TicketGuard<'a, T> {
    lock: &'a TicketSpinLock<T>,
}

impl<T> TicketSpinLock<T> {
    pub const fn new(value: T) -> Self {
        Self { next: AtomicU32::new(0), owner: AtomicU32::new(0), data: UnsafeCell::new(value) }
    }

    pub fn lock(&self) -> TicketGuard<'_, T> {
        let ticket = self.next.fetch_add(1, Ordering::Relaxed);
        while self.owner.load(Ordering::Acquire) != ticket {
            core::hint::spin_loop();
        }
        TicketGuard { lock: self }
    }

    pub fn try_lock(&self) -> Option<TicketGuard<'_, T>> {
        let owner = self.owner.load(Ordering::Acquire);
        self.next
            .compare_exchange(owner, owner.wrapping_add(1), Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| TicketGuard { lock: self })
    }

    pub fn is_locked(&self) -> bool {
        self.next.load(Ordering::Relaxed) != self.owner.load(Ordering::Relaxed)
    }

    fn unlock(&self) {
        self.owner.fetch_add(1, Ordering::Release);
    }
}

impl<T> Deref for TicketGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}
impl<T> DerefMut for TicketGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}
impl<T> Drop for TicketGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.unlock();
    }
}

/// A ticket lock that holds local interrupts off while it is held.
pub struct IrqSpinLock<T, A: Arch> {
    inner: TicketSpinLock<T>,
    _arch: PhantomData<fn() -> A>,
}

pub struct IrqGuard<'a, T, A: Arch> {
    lock: &'a IrqSpinLock<T, A>,
    saved: usize,
}

impl<T, A: Arch> IrqSpinLock<T, A> {
    pub const fn new(value: T) -> Self {
        Self { inner: TicketSpinLock::new(value), _arch: PhantomData }
    }

    pub fn lock(&self) -> IrqGuard<'_, T, A> {
        let saved = A::disable_irqs();
        let ticket = self.inner.next.fetch_add(1, Ordering::Relaxed);
        while self.inner.owner.load(Ordering::Acquire) != ticket {
            A::spin_wait_hook();
            A::pause();
        }
        IrqGuard { lock: self, saved }
    }

    pub fn try_lock(&self) -> Option<IrqGuard<'_, T, A>> {
        let saved = A::disable_irqs();
        let owner = self.inner.owner.load(Ordering::Acquire);
        if self.inner.next.compare_exchange(owner, owner.wrapping_add(1), Ordering::Acquire, Ordering::Relaxed).is_ok() {
            Some(IrqGuard { lock: self, saved })
        } else {
            A::restore_irqs(saved);
            None
        }
    }
}

impl<T, A: Arch> IrqGuard<'_, T, A> {
    /// Releases the lock but leaves interrupts off. Returns the saved interrupt state for a
    /// later `Arch::restore_irqs`. A thread that parks uses this so no interrupt can run between
    /// the unlock and its context switch.
    pub fn unlock_keep_irqs_off(self) -> usize {
        let saved = self.saved;
        self.lock.inner.unlock();
        core::mem::forget(self);
        saved
    }
}

impl<T, A: Arch> Deref for IrqGuard<'_, T, A> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.inner.data.get() }
    }
}
impl<T, A: Arch> DerefMut for IrqGuard<'_, T, A> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.inner.data.get() }
    }
}
impl<T, A: Arch> Drop for IrqGuard<'_, T, A> {
    fn drop(&mut self) {
        self.lock.inner.unlock();
        A::restore_irqs(self.saved);
    }
}

/// IRQ-masked ticket lock. Acquire in descending rank order. Tracked guards can drop in
/// any order, with the last guard restoring the outermost IRQ token. Without per-CPU
/// state (including early boot) guards must drop in reverse acquisition order. Nested
/// legacy guards and manual IRQ masks must finish before the ranked guard enclosing them.
pub struct RankedIrqSpinLock<T, A: Arch, const RANK: u8, const FLAGS: u8 = LOCK_FLAG_NO_ALLOC> {
    next: AtomicU32,
    owner: AtomicU32,
    value: UnsafeCell<T>,
    _arch: PhantomData<fn() -> A>,
}

// The ticket owner has exclusive access to T. Moving the lock or handing off its
// protected value between CPUs requires T: Send.
unsafe impl<T: Send, A: Arch, const RANK: u8, const FLAGS: u8> Sync for RankedIrqSpinLock<T, A, RANK, FLAGS> {}
unsafe impl<T: Send, A: Arch, const RANK: u8, const FLAGS: u8> Send for RankedIrqSpinLock<T, A, RANK, FLAGS> {}

pub struct RankedIrqGuard<'a, T, A: Arch, const RANK: u8, const FLAGS: u8 = LOCK_FLAG_NO_ALLOC> {
    lock: &'a RankedIrqSpinLock<T, A, RANK, FLAGS>,
    saved: usize,
    _not_send: PhantomData<*const ()>,
}

impl<T, A: Arch, const RANK: u8, const FLAGS: u8> RankedIrqSpinLock<T, A, RANK, FLAGS> {
    const _VALID_RANK: () = assert!(RANK < 64);
    const _VALID_FLAGS: () = assert!(FLAGS & !LOCK_FLAG_ALL_MASK == 0);

    pub const fn new(value: T) -> Self {
        let () = Self::_VALID_RANK;
        let () = Self::_VALID_FLAGS;
        Self {
            next: AtomicU32::new(0),
            owner: AtomicU32::new(0),
            value: UnsafeCell::new(value),
            _arch: PhantomData,
        }
    }

    #[inline(always)]
    fn begin_acquire(&self) -> (usize, Option<&'static LockCheckState>) {
        let () = Self::_VALID_RANK;
        let () = Self::_VALID_FLAGS;
        let saved = A::disable_irqs();
        if FLAGS & LOCK_FLAG_RT_SAFE == 0 && A::in_rt_mode() {
            A::restore_irqs(saved);
            lockdep::panic_rt_spinlock(RANK);
        }
        match lockdep::check_spin_acquire::<A>(RANK) {
            Ok(st) => (saved, st),
            Err(held) => {
                A::restore_irqs(saved);
                lockdep::panic_spin_rank(RANK, held);
            }
        }
    }

    #[inline]
    pub fn lock(&self) -> RankedIrqGuard<'_, T, A, RANK, FLAGS> {
        let (saved, state) = self.begin_acquire();
        if let Some(st) = state {
            lockdep::commit_spin_acquire(st, RANK, FLAGS, saved);
        }
        let ticket = self.next.fetch_add(1, Ordering::Relaxed);
        while self.owner.load(Ordering::Acquire) != ticket {
            A::spin_wait_hook();
            A::pause();
        }
        RankedIrqGuard { lock: self, saved, _not_send: PhantomData }
    }

    #[inline]
    pub fn try_lock(&self) -> Option<RankedIrqGuard<'_, T, A, RANK, FLAGS>> {
        let (saved, state) = self.begin_acquire();
        let owner = self.owner.load(Ordering::Acquire);
        if self.next.compare_exchange(owner, owner.wrapping_add(1), Ordering::Acquire, Ordering::Relaxed).is_err() {
            A::restore_irqs(saved);
            return None;
        }
        if let Some(st) = state {
            lockdep::commit_spin_acquire(st, RANK, FLAGS, saved);
        }
        Some(RankedIrqGuard { lock: self, saved, _not_send: PhantomData })
    }

    pub fn is_locked(&self) -> bool {
        self.next.load(Ordering::Relaxed) != self.owner.load(Ordering::Relaxed)
    }

    fn unlock_ticket(&self) {
        self.owner.fetch_add(1, Ordering::Release);
    }

    /// One fatal-path attempt, independent of lockdep and RT state.
    pub fn try_lock_untracked(&self) -> Option<UntrackedIrqGuard<'_, T, A, RANK, FLAGS>> {
        let saved = A::disable_irqs();
        let owner = self.owner.load(Ordering::Acquire);
        if self.next.compare_exchange(owner, owner.wrapping_add(1), Ordering::Acquire, Ordering::Relaxed).is_err() {
            A::restore_irqs(saved);
            return None;
        }
        Some(UntrackedIrqGuard { lock: self, saved, _not_send: PhantomData })
    }
}

pub struct UntrackedIrqGuard<'a, T, A: Arch, const RANK: u8, const FLAGS: u8 = LOCK_FLAG_NO_ALLOC> {
    lock: &'a RankedIrqSpinLock<T, A, RANK, FLAGS>,
    saved: usize,
    _not_send: PhantomData<*const ()>,
}

impl<T, A: Arch, const R: u8, const F: u8> Deref for UntrackedIrqGuard<'_, T, A, R, F> {
    type Target = T;
    fn deref(&self) -> &T { unsafe { &*self.lock.value.get() } }
}
impl<T, A: Arch, const R: u8, const F: u8> DerefMut for UntrackedIrqGuard<'_, T, A, R, F> {
    fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.lock.value.get() } }
}
impl<T, A: Arch, const R: u8, const F: u8> Drop for UntrackedIrqGuard<'_, T, A, R, F> {
    fn drop(&mut self) {
        self.lock.unlock_ticket();
        A::restore_irqs(self.saved);
    }
}

pub trait KMutexBackend: 'static {
    type Arch: Arch;
    fn wait(word: &AtomicU32, expected: u32);
    fn wake_one(word: &AtomicU32);
    #[inline(always)]
    fn assert_not_rt(_rank: u8) {}
    #[inline(always)]
    fn note_locked(_rank: u8) {}
    #[inline(always)]
    fn note_unlocked(_rank: u8) {}
}

const FREE: u32 = 0;
const HELD: u32 = 1;
const CONTENDED: u32 = 2;

pub struct KMutex<T, B: KMutexBackend, const RANK: u8> {
    state: AtomicU32,
    data: UnsafeCell<T>,
    _backend: PhantomData<fn() -> B>,
}

unsafe impl<T: Send, B: KMutexBackend, const R: u8> Sync for KMutex<T, B, R> {}
unsafe impl<T: Send, B: KMutexBackend, const R: u8> Send for KMutex<T, B, R> {}

pub struct KMutexGuard<'a, T, B: KMutexBackend, const RANK: u8> {
    lock: &'a KMutex<T, B, RANK>,
    _not_send: PhantomData<*const ()>,
}

impl<T, B: KMutexBackend, const RANK: u8> KMutex<T, B, RANK> {
    const _VALID_RANK: () = assert!(RANK >= rank::KMUTEX_MIN && RANK <= rank::KMUTEX_MAX);

    pub const fn new(value: T) -> Self {
        let () = Self::_VALID_RANK;
        Self { state: AtomicU32::new(FREE), data: UnsafeCell::new(value), _backend: PhantomData }
    }

    pub fn lock(&self) -> KMutexGuard<'_, T, B, RANK> {
        let () = Self::_VALID_RANK;
        B::assert_not_rt(RANK);
        lockdep::check_mutex_acquire::<B::Arch>(RANK);
        if self.state.compare_exchange(FREE, HELD, Ordering::Acquire, Ordering::Relaxed).is_err() {
            while self.state.swap(CONTENDED, Ordering::Acquire) != FREE {
                B::wait(&self.state, CONTENDED);
            }
        }
        lockdep::enter_mutex::<B::Arch>(RANK);
        B::note_locked(RANK);
        KMutexGuard { lock: self, _not_send: PhantomData }
    }

    pub fn try_lock(&self) -> Option<KMutexGuard<'_, T, B, RANK>> {
        let () = Self::_VALID_RANK;
        B::assert_not_rt(RANK);
        lockdep::check_mutex_acquire::<B::Arch>(RANK);
        self.state.compare_exchange(FREE, HELD, Ordering::Acquire, Ordering::Relaxed).ok()?;
        lockdep::enter_mutex::<B::Arch>(RANK);
        B::note_locked(RANK);
        Some(KMutexGuard { lock: self, _not_send: PhantomData })
    }

    /// Terminal ownership. This lease is never released and never wakes a waiter.
    pub fn try_acquire_fatal(&self) -> bool {
        let () = Self::_VALID_RANK;
        self.state.compare_exchange(FREE, HELD, Ordering::Acquire, Ordering::Relaxed).is_ok()
    }

    /// Caller must have local IRQs disabled.
    pub fn rank_held_on_current_cpu(&self) -> bool {
        let () = Self::_VALID_RANK;
        let bit = 1u64 << (RANK - rank::KMUTEX_MIN);
        B::Arch::lock_state().is_some_and(|st| st.held_mutex_mask.load(Ordering::Relaxed) & bit != 0)
    }
}

impl<T, B: KMutexBackend, const R: u8> Deref for KMutexGuard<'_, T, B, R> {
    type Target = T;
    fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } }
}
impl<T, B: KMutexBackend, const R: u8> DerefMut for KMutexGuard<'_, T, B, R> {
    fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.lock.data.get() } }
}
impl<T, B: KMutexBackend, const R: u8> Drop for KMutexGuard<'_, T, B, R> {
    fn drop(&mut self) {
        B::note_unlocked(R);
        lockdep::exit_mutex::<B::Arch>(R);
        if self.lock.state.swap(FREE, Ordering::Release) == CONTENDED {
            B::wake_one(&self.lock.state);
        }
    }
}

impl<T, A: Arch, const RANK: u8, const FLAGS: u8> RankedIrqGuard<'_, T, A, RANK, FLAGS> {
    /// Releases the lock, keeps IRQs disabled, and returns the outermost token for later
    /// restoration. Panics if a tracked spinlock remains held. In untracked early boot,
    /// the guard returns its own saved token and the caller must observe LIFO ordering.
    pub fn unlock_keep_irqs_off(self) -> usize {
        let lock = self.lock;
        let saved = self.saved;
        core::mem::forget(self);
        lock.unlock_ticket();
        match lockdep::exit_spin::<A>(RANK, FLAGS, saved) {
            SpinExit::RestoreIrqs(outer) => outer,
            SpinExit::KeepIrqsOff { remaining_mask } => {
                lockdep::panic_unlock_keep_irqs_off_nested(RANK, remaining_mask)
            }
        }
    }
}

impl<T, A: Arch, const RANK: u8, const FLAGS: u8> Deref for RankedIrqGuard<'_, T, A, RANK, FLAGS> {
    type Target = T;
    fn deref(&self) -> &T {
        // Only the serving ticket can construct this guard.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T, A: Arch, const RANK: u8, const FLAGS: u8> DerefMut for RankedIrqGuard<'_, T, A, RANK, FLAGS> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T, A: Arch, const RANK: u8, const FLAGS: u8> Drop for RankedIrqGuard<'_, T, A, RANK, FLAGS> {
    fn drop(&mut self) {
        self.lock.unlock_ticket();
        if let SpinExit::RestoreIrqs(saved) = lockdep::exit_spin::<A>(RANK, FLAGS, self.saved) {
            A::restore_irqs(saved);
        }
    }
}

/// The question "is this core in RT mode right now?", installed once by the kernel so shared
/// code can refuse to block or allocate there.
pub struct RtModeHook(AtomicUsize);

impl RtModeHook {
    pub const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }
    pub fn install(&self, check: fn() -> bool) {
        self.0.store(check as usize, Ordering::Release);
    }
    pub fn clear(&self) {
        self.0.store(0, Ordering::Release);
    }
    pub fn in_rt_mode(&self) -> bool {
        let raw = self.0.load(Ordering::Acquire);
        if raw == 0 {
            return false;
        }
        let check: fn() -> bool = unsafe { core::mem::transmute(raw) };
        check()
    }
}

impl Default for RtModeHook {
    fn default() -> Self {
        Self::new()
    }
}

pub static RT_MODE_HOOK: RtModeHook = RtModeHook::new();

pub fn install_rt_mode_hook(check: fn() -> bool) {
    RT_MODE_HOOK.install(check);
}

#[inline(always)]
pub fn in_rt_mode() -> bool {
    RT_MODE_HOOK.in_rt_mode()
}

/// Marks a core's RT-mode flag for the guard's lifetime and puts the old value back after.
pub struct RtModeGuard<'a> {
    flag: &'a AtomicBool,
    previous: bool,
}

impl<'a> RtModeGuard<'a> {
    pub fn enter(flag: &'a AtomicBool) -> Self {
        let previous = flag.swap(true, Ordering::AcqRel);
        Self { flag, previous }
    }
}

impl Drop for RtModeGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(self.previous, Ordering::Release);
    }
}

/// A lock-free queue of variable-length byte records for one producer and one consumer, over
/// storage attached at run time. Neither side ever waits for the other: `push` reports a full
/// ring, `pop` an empty one.
///
/// Cost: one copy in, one copy out; a record takes its length plus 4 bytes.
pub struct SpscByteRing {
    buf: AtomicPtr<u8>,
    cap: AtomicUsize,
    head: AtomicUsize, // next byte the consumer reads (free-running)
    tail: AtomicUsize, // next byte the producer writes (free-running)
}

impl SpscByteRing {
    pub const fn new() -> Self {
        Self { buf: AtomicPtr::new(core::ptr::null_mut()), cap: AtomicUsize::new(0), head: AtomicUsize::new(0), tail: AtomicUsize::new(0) }
    }

    /// Gives the ring its storage. Until then every `push` fails and every `pop` is empty.
    ///
    /// # Safety
    /// `storage` is `cap` writable bytes that outlive every use of the ring, `cap` is a power of
    /// two, and nobody pushes or pops while this runs.
    pub unsafe fn attach(&self, storage: *mut u8, cap: usize) {
        debug_assert!(cap.is_power_of_two());
        self.head.store(0, Ordering::Relaxed);
        self.tail.store(0, Ordering::Relaxed);
        self.cap.store(cap, Ordering::Relaxed);
        self.buf.store(storage, Ordering::Release);
    }

    pub fn is_attached(&self) -> bool {
        !self.buf.load(Ordering::Acquire).is_null()
    }

    fn copy_in(buf: *mut u8, cap: usize, at: usize, src: &[u8]) {
        let at = at & (cap - 1);
        let first = src.len().min(cap - at);
        unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr(), buf.add(at), first);
            core::ptr::copy_nonoverlapping(src.as_ptr().add(first), buf, src.len() - first);
        }
    }

    fn copy_out(buf: *const u8, cap: usize, at: usize, dst: &mut [u8]) {
        let at = at & (cap - 1);
        let first = dst.len().min(cap - at);
        unsafe {
            core::ptr::copy_nonoverlapping(buf.add(at), dst.as_mut_ptr(), first);
            core::ptr::copy_nonoverlapping(buf, dst.as_mut_ptr().add(first), dst.len() - first);
        }
    }

    /// Producer: appends one record made of `parts` back to back. `false`, with nothing
    /// written, when the ring has no storage or not enough room.
    pub fn push(&self, parts: &[&[u8]]) -> bool {
        let buf = self.buf.load(Ordering::Acquire);
        let cap = self.cap.load(Ordering::Relaxed);
        let len: usize = parts.iter().map(|p| p.len()).sum();
        let tail = self.tail.load(Ordering::Relaxed);
        let used = tail.wrapping_sub(self.head.load(Ordering::Acquire));
        if buf.is_null() || len > u32::MAX as usize || len + 4 > cap - used {
            return false;
        }
        Self::copy_in(buf, cap, tail, &(len as u32).to_le_bytes());
        let mut at = tail.wrapping_add(4);
        for part in parts {
            Self::copy_in(buf, cap, at, part);
            at = at.wrapping_add(part.len());
        }
        self.tail.store(at, Ordering::Release);
        true
    }

    /// Consumer: the length of the next record, if there is one.
    pub fn peek_len(&self) -> Option<usize> {
        let buf = self.buf.load(Ordering::Acquire);
        let head = self.head.load(Ordering::Relaxed);
        if buf.is_null() || self.tail.load(Ordering::Acquire) == head {
            return None;
        }
        let mut len = [0u8; 4];
        Self::copy_out(buf, self.cap.load(Ordering::Relaxed), head, &mut len);
        Some(u32::from_le_bytes(len) as usize)
    }

    /// Consumer: moves the next record into `out` and returns its length. `None` when the ring
    /// is empty or `out` is shorter than the record (which then stays; see `peek_len`).
    pub fn pop(&self, out: &mut [u8]) -> Option<usize> {
        let len = self.peek_len()?;
        if out.len() < len {
            return None;
        }
        let head = self.head.load(Ordering::Relaxed);
        Self::copy_out(self.buf.load(Ordering::Acquire), self.cap.load(Ordering::Relaxed), head.wrapping_add(4), &mut out[..len]);
        self.head.store(head.wrapping_add(4 + len), Ordering::Release);
        Some(len)
    }
}

impl Default for SpscByteRing {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hal::VirtAddr;
    use std::{sync::mpsc, thread, time::{Duration, Instant}};
    use std::vec::Vec;

    macro_rules! mock_arch {
        ($name:ident, $hook:block) => {
            struct $name;
            impl Arch for $name {
                const PAGE_SIZE: usize = 4096;
                const PAGE_SHIFT: usize = 12;
                fn read_timestamp_ticks() -> u64 { 0 }
                fn spin_wait_hook() $hook
                fn in_rt_mode() -> bool { false }
                fn pause() { thread::yield_now(); }
                fn halt() {}
                fn disable_irqs() -> usize { 0 }
                fn restore_irqs(_: usize) {}
                fn enable_irqs() {}
                fn local_core_id() -> u32 { 0 }
                unsafe fn tlb_invalidate_page(_: VirtAddr) {}
                unsafe fn icache_sync_range(_: VirtAddr, _: usize) {}
            }
        };
    }

    pub(super) fn wait_for(condition: impl Fn() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(start.elapsed() < Duration::from_secs(5), "contending thread made no progress");
            thread::yield_now();
        }
    }

    #[test]
    fn irq_spin_lock_calls_spin_wait_hook_on_contention_only() {
        static CALLS: AtomicU32 = AtomicU32::new(0);
        mock_arch!(CountingArch, { CALLS.fetch_add(1, Ordering::Relaxed); });
        let lock = IrqSpinLock::<(), CountingArch>::new(());
        thread::scope(|s| {
            let guard = lock.lock();
            assert_eq!(CALLS.load(Ordering::Relaxed), 0);
            s.spawn(|| drop(lock.lock()));
            wait_for(|| CALLS.load(Ordering::Relaxed) != 0);
            drop(guard);
        });
    }

    #[test]
    fn irq_spin_lock_spin_wait_hook_breaks_shootdown_deadlock() {
        static PENDING: AtomicBool = AtomicBool::new(false);
        static REMAINING: AtomicU32 = AtomicU32::new(0);
        fn service() {
            if PENDING.swap(false, Ordering::AcqRel) {
                assert_eq!(REMAINING.fetch_sub(1, Ordering::AcqRel), 1);
            }
        }
        mock_arch!(ShootdownArch, { service(); });
        let lock = IrqSpinLock::<(), ShootdownArch>::new(());
        thread::scope(|s| {
            let (start, rounds) = mpsc::channel();
            let (ack, completed) = mpsc::channel();
            let target_lock = &lock;
            s.spawn(move || {
                for () in rounds {
                    drop(target_lock.lock());
                    service(); // delayed IPI after restoring interrupts
                    if ack.send(()).is_err() { break; }
                }
            });
            for _ in 0..1000 {
                let guard = lock.lock();
                REMAINING.store(1, Ordering::Release);
                PENDING.store(true, Ordering::Release);
                start.send(()).unwrap();
                wait_for(|| REMAINING.load(Ordering::Acquire) == 0);
                drop(guard);
                completed.recv().unwrap();
                assert_eq!(REMAINING.load(Ordering::Acquire), 0, "delayed IPI acknowledged twice");
            }
        });
    }

    #[test]
    fn spsc_byte_ring_keeps_records_whole_across_wraps_and_threads() {
        let ring = SpscByteRing::new();
        assert!(!ring.push(&[b"early"]), "no storage yet: a push is refused, not lost in the dark");
        assert_eq!(ring.pop(&mut [0; 8]), None);
        let mut storage = [0u8; 64];
        unsafe { ring.attach(storage.as_mut_ptr(), storage.len()) };

        // Records of several parts, a wrap of the storage, full and empty.
        assert!(ring.push(&[b"abc", b"", b"defgh"]));
        assert_eq!(ring.peek_len(), Some(8));
        assert_eq!(ring.pop(&mut [0; 4]), None, "a short buffer leaves the record in the ring");
        let mut out = [0u8; 64];
        assert_eq!(ring.pop(&mut out).map(|n| &out[..n]), Some(&b"abcdefgh"[..]));
        assert_eq!((ring.pop(&mut out), ring.peek_len()), (None, None));
        for round in 0..40u8 {
            let rec = [round; 23];
            assert!(ring.push(&[&rec[..10], &rec[10..]]), "round {round}");
            assert!(ring.push(&[&rec]), "two records of 27 bytes fit 64");
            assert!(!ring.push(&[&rec]), "a third does not, and is refused whole");
            assert_eq!(ring.pop(&mut out), Some(23));
            assert_eq!(out[..23], rec, "round {round}: bytes intact across the wrap");
            assert_eq!(ring.pop(&mut out), Some(23));
            assert_eq!(ring.pop(&mut out), None);
        }
        assert!(ring.push(&[&[7u8; 60]]) && !ring.push(&[&[]]), "exactly full");
        assert_eq!(ring.pop(&mut out), Some(60));
        assert!(!ring.push(&[&[7u8; 61]]), "a record larger than the ring never fits");

        // One producer thread, one consumer thread: every record arrives once, in order, whole.
        let received: Vec<u32> = std::thread::scope(|scope| {
            let producer = scope.spawn(|| {
                for i in 0..5000u32 {
                    let len = (i % 13) as usize;
                    let body = [i as u8; 12];
                    while !ring.push(&[&i.to_le_bytes(), &body[..len]]) {
                        std::thread::yield_now();
                    }
                }
            });
            let mut got = Vec::new();
            let mut out = [0u8; 32];
            while got.len() < 5000 {
                match ring.pop(&mut out) {
                    Some(n) => {
                        let i = u32::from_le_bytes([out[0], out[1], out[2], out[3]]);
                        assert_eq!(n, 4 + (i % 13) as usize, "record {i} has its length");
                        assert!(out[4..n].iter().all(|&b| b == i as u8), "record {i} has its bytes");
                        got.push(i);
                    }
                    None => std::thread::yield_now(),
                }
            }
            producer.join().unwrap();
            got
        });
        assert!(received.iter().copied().eq(0..5000), "in order, none lost, none twice");
    }
}

#[cfg(test)]
mod ranked_tests {
    use super::*;
    use crate::hal::VirtAddr;
    use core::cell::Cell;
    use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
    use std::thread;

    struct TestCpu {
        state: LockCheckState,
        irqs_enabled: AtomicBool,
        rt: AtomicBool,
        disables: AtomicU32,
        restores: AtomicU32,
        spins: AtomicU32,
    }

    std::thread_local! {
        static CURRENT: Cell<Option<&'static TestCpu>> = const { Cell::new(None) };
    }

    impl TestCpu {
        const fn new() -> Self {
            Self {
                state: LockCheckState::new(),
                irqs_enabled: AtomicBool::new(true),
                rt: AtomicBool::new(false),
                disables: AtomicU32::new(0),
                restores: AtomicU32::new(0),
                spins: AtomicU32::new(0),
            }
        }

        fn select(&'static self) {
            CURRENT.set(Some(self));
        }

        fn current() -> &'static Self {
            CURRENT.get().expect("select a simulated CPU for this thread")
        }

        fn assert_spin_state(&self, mask: u64, depth: u32, enabled: bool) {
            assert_eq!(self.state.held_spin_mask.load(Ordering::Relaxed), mask, "held ranks");
            assert_eq!(self.state.no_alloc_depth.load(Ordering::Relaxed), depth, "NO_ALLOC depth");
            assert_eq!(self.irqs_enabled.load(Ordering::Acquire), enabled, "local IRQ state");
        }
    }

    // Each test owns its table. A worker explicitly selects a different simulated CPU.
    macro_rules! test_cpus {
        ($count:expr) => {{
            static CPUS: [TestCpu; $count] = [const { TestCpu::new() }; $count];
            CPUS[0].select();
            &CPUS
        }};
    }

    macro_rules! cpu_primitives {
        () => {
            const PAGE_SIZE: usize = 4096;
            const PAGE_SHIFT: usize = 12;
            fn read_timestamp_ticks() -> u64 { 0 }
            fn pause() { thread::yield_now(); }
            fn halt() {}
            fn disable_irqs() -> usize {
                let cpu = TestCpu::current();
                cpu.disables.fetch_add(1, Ordering::Relaxed);
                cpu.irqs_enabled.swap(false, Ordering::AcqRel) as usize
            }
            fn restore_irqs(saved: usize) {
                let cpu = TestCpu::current();
                cpu.restores.fetch_add(1, Ordering::Relaxed);
                if saved != 0 {
                    cpu.irqs_enabled.store(true, Ordering::Release);
                }
            }
            fn enable_irqs() { Self::restore_irqs(1); }
            fn local_core_id() -> u32 { 0 }
            unsafe fn tlb_invalidate_page(_: VirtAddr) {}
            unsafe fn icache_sync_range(_: VirtAddr, _: usize) {}
        };
    }

    struct MockArch;
    impl Arch for MockArch {
        cpu_primitives!();
        fn lock_state() -> Option<&'static LockCheckState> {
            Some(&TestCpu::current().state)
        }
        fn in_rt_mode() -> bool {
            assert!(!TestCpu::current().irqs_enabled.load(Ordering::Acquire), "RT check before masking");
            TestCpu::current().rt.load(Ordering::Acquire)
        }
        fn spin_wait_hook() {
            let cpu = TestCpu::current();
            assert!(!cpu.irqs_enabled.load(Ordering::Acquire));
            assert_ne!(cpu.state.held_spin_mask.load(Ordering::Relaxed), 0, "track the waiting rank");
            cpu.spins.fetch_add(1, Ordering::Relaxed);
        }
    }

    type Lock<const R: u8, const F: u8 = LOCK_FLAG_NO_ALLOC> = RankedIrqSpinLock<(), MockArch, R, F>;
    type MutexGuard = KMutexLockdepGuard<MockArch>;

    struct MockBackend;
    static WAITERS: std::sync::Mutex<(u32, u32)> = std::sync::Mutex::new((0, 0));
    static WAKE: std::sync::Condvar = std::sync::Condvar::new();

    impl KMutexBackend for MockBackend {
        type Arch = MockArch;
        fn wait(word: &AtomicU32, expected: u32) {
            let mut counts = WAITERS.lock().unwrap();
            counts.0 += 1;
            WAKE.notify_all();
            drop(WAKE.wait_while(counts, |_| word.load(Ordering::Acquire) == expected).unwrap());
        }
        fn wake_one(_: &AtomicU32) {
            assert_eq!(TestCpu::current().state.held_mutex_mask.load(Ordering::Relaxed), 0);
            WAITERS.lock().unwrap().1 += 1;
            WAKE.notify_all();
        }
    }

    type Mutex<const R: u8> = KMutex<u32, MockBackend, R>;

    #[test]
    fn kmutex_backend_note_locked_unlocked() {
        struct Backend;
        static EVENTS: std::sync::Mutex<std::vec::Vec<(u8, bool)>> = std::sync::Mutex::new(std::vec::Vec::new());
        fn record(rank: u8, locked: bool) {
            let mask = TestCpu::current().state.held_mutex_mask.load(Ordering::Relaxed);
            assert_ne!(mask & (1 << (rank - rank::KMUTEX_MIN)), 0, "hook runs while lockdep holds the rank");
            EVENTS.lock().unwrap().push((rank, locked));
        }
        impl KMutexBackend for Backend {
            type Arch = MockArch;
            fn wait(_: &AtomicU32, _: u32) { unreachable!() }
            fn wake_one(_: &AtomicU32) { unreachable!() }
            fn note_locked(rank: u8) { record(rank, true); }
            fn note_unlocked(rank: u8) { record(rank, false); }
        }
        let [owner, contender] = test_cpus!(2);
        let high = KMutex::<_, Backend, 130>::new(());
        let low = KMutex::<_, Backend, 120>::new(());
        let guard = high.lock();
        contender.select();
        assert!(high.try_lock().is_none());
        owner.select();
        drop(low.try_lock().unwrap());
        drop(guard);
        assert_eq!(*EVENTS.lock().unwrap(), [(130, true), (120, true), (120, false), (130, false)]);
    }

    #[test]
    fn test_kmutex_contention_sleeps_and_wakes() {
        let cpus = test_cpus!(2);
        let lock = Mutex::<120>::new(0);
        let mut guard = lock.lock();
        thread::scope(|s| {
            s.spawn(|| {
                cpus[1].select();
                assert!(lock.try_lock().is_none());
                assert_eq!(*lock.lock(), 17);
            });
            drop(WAKE.wait_while(WAITERS.lock().unwrap(), |counts| counts.0 == 0).unwrap());
            *guard = 17;
            drop(guard);
        });
        assert!(WAITERS.lock().unwrap().1 > 0);
    }

    #[test]
    fn test_kmutex_rank_order_and_migration_swap_mutex_mask() {
        let [a, b] = test_cpus!(2);
        let locks = (Mutex::<140>::new(0), Mutex::<130>::new(0), Mutex::<120>::new(0),
            Mutex::<115>::new(0), Mutex::<110>::new(0), Mutex::<105>::new(0));
        let guards = (locks.0.lock(), locks.1.lock(), locks.2.lock(), locks.3.lock(), locks.4.lock(), locks.5.lock());
        let saved = MockArch::disable_irqs();
        let mask = a.state.swap_mutex_mask(0);
        MockArch::restore_irqs(saved);
        b.select();
        let saved = MockArch::disable_irqs();
        assert_eq!(b.state.swap_mutex_mask(mask), 0);
        MockArch::restore_irqs(saved);
        drop(guards);
        assert_eq!(a.state.held_mutex_mask.load(Ordering::Relaxed), 0);
        assert_eq!(b.state.held_mutex_mask.load(Ordering::Relaxed), 0);
        let _held = locks.2.lock();
        assert_panics("lock-rank violation", || drop(locks.1.lock()));
        assert_panics("lock-rank violation", || drop(locks.2.try_lock()));
    }

    #[test]
    fn test_kmutex_under_spinlock_irq_rt_panics() {
        let [cpu] = test_cpus!(1);
        let lock = Mutex::<120>::new(0);
        let check = |msg| {
            assert_panics(msg, || drop(lock.lock()));
            assert_panics(msg, || drop(lock.try_lock()));
        };
        let spin = Lock::<5>::new(());
        let held = spin.lock();
        check("while holding spinlock");
        drop(held);
        let irq = IrqDepthGuard::<MockArch>::enter();
        check("inside IRQ/trap");
        drop(irq);
        cpu.rt.store(true, Ordering::Relaxed);
        check("Hard-RT violation");
    }

    #[test]
    fn test_try_lock_untracked_bypasses_lockdep_and_rt() {
        let [cpu] = test_cpus!(1);
        let low = Lock::<2>::new(());
        let high = Lock::<5>::new(());
        let _held = low.lock();
        cpu.rt.store(true, Ordering::Relaxed);
        let guard = high.try_lock_untracked().unwrap();
        assert!(high.try_lock_untracked().is_none());
        drop(guard);
        cpu.assert_spin_state(1 << 2, 1, false);
    }

    #[test]
    fn test_can_acquire_mutex_and_can_drain_console_now_mask_irqs_first() {
        let [cpu] = test_cpus!(1);
        let can_lock = lockdep::can_acquire_mutex_now::<MockArch>;
        let can_drain = lockdep::can_drain_console_now::<MockArch>;
        assert!(can_lock(105) && can_drain());
        assert!(!can_lock(99) && !can_lock(164));
        let lock = Mutex::<105>::new(0);
        let held = lock.lock();
        assert!(!can_lock(105) && can_drain());
        drop(held);
        let spin = Lock::<5>::new(());
        let held = spin.lock();
        assert!(!can_lock(105) && !can_drain());
        drop(held);
        let irq = IrqDepthGuard::<MockArch>::enter();
        assert!(!can_lock(105) && !can_drain());
        drop(irq);
        cpu.rt.store(true, Ordering::Relaxed);
        assert!(!can_lock(105) && !can_drain());
        cpu.assert_spin_state(0, 0, true);
    }

    #[test]
    fn test_kmutex_try_acquire_fatal_lockdep_free_and_permanent() {
        let [cpu] = test_cpus!(1);
        let lock = Mutex::<105>::new(0);
        let _irq = IrqDepthGuard::<MockArch>::enter();
        cpu.rt.store(true, Ordering::Relaxed);
        assert!(lock.try_acquire_fatal());
        assert!(!lock.try_acquire_fatal());
        assert_eq!(cpu.state.held_mutex_mask.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_kmutex_rank_held_on_current_cpu_drop_order() {
        let [cpu] = test_cpus!(1);
        let lock = Mutex::<105>::new(0);
        let saved = MockArch::disable_irqs();
        let guard = lock.lock();
        assert!(lock.rank_held_on_current_cpu());
        assert!(!lock.try_acquire_fatal());
        drop(guard);
        assert!(lock.try_acquire_fatal());
        assert!(!lock.rank_held_on_current_cpu());
        MockArch::restore_irqs(saved);
        cpu.assert_spin_state(0, 0, true);
    }

    fn assert_panics(message: &str, action: impl FnOnce()) {
        let panic = catch_unwind(AssertUnwindSafe(action)).expect_err("expected a lockdep panic");
        let text = panic.downcast_ref::<std::string::String>().map(|s| s.as_str())
            .or_else(|| panic.downcast_ref::<&str>().copied());
        assert!(text.is_some_and(|s| s.contains(message)), "unexpected panic: {text:?}");
    }

    #[test]
    #[should_panic(expected = "lock-rank violation")]
    fn test_rank_inversion_panics() {
        let _ = test_cpus!(1);
        let low = Lock::<5>::new(());
        let _outer = low.lock();
        drop(Lock::<20>::new(()).lock());
    }

    #[test]
    #[should_panic(expected = "lock-rank violation")]
    fn test_same_rank_reentry_panics() {
        let _ = test_cpus!(1);
        let lock = Lock::<25>::new(());
        let _first = lock.lock();
        drop(lock.lock());
    }

    #[test]
    fn test_valid_descending_rank_order_succeeds() {
        let [cpu] = test_cpus!(1);
        let table = Lock::<35>::new(());
        let futex = Lock::<30>::new(());
        let runq = Lock::<25>::new(());
        let buddy = Lock::<5>::new(());
        for lifo in [true, false] {
            cpu.assert_spin_state(0, 0, true);
            let table = table.lock();
            let futex = futex.lock();
            let runq = runq.lock();
            let buddy = buddy.lock();
            cpu.assert_spin_state(1 << 35 | 1 << 30 | 1 << 25 | 1 << 5, 4, false);
            if lifo {
                drop(buddy);
                cpu.assert_spin_state(1 << 35 | 1 << 30 | 1 << 25, 3, false);
                drop(runq);
                cpu.assert_spin_state(1 << 35 | 1 << 30, 2, false);
                drop(futex);
                cpu.assert_spin_state(1 << 35, 1, false);
                drop(table);
            } else {
                drop(futex);
                cpu.assert_spin_state(1 << 35 | 1 << 25 | 1 << 5, 3, false);
                drop(buddy);
                cpu.assert_spin_state(1 << 35 | 1 << 25, 2, false);
                drop(table);
                cpu.assert_spin_state(1 << 25, 1, false);
                drop(runq);
            }
            cpu.assert_spin_state(0, 0, true);
        }
        assert_eq!(cpu.restores.load(Ordering::Relaxed), 2, "one restore per outermost acquisition");
    }

    #[test]
    #[should_panic(expected = "alloc under NO_ALLOC")]
    fn test_alloc_under_no_alloc_spinlock_panics() {
        let _ = test_cpus!(1);
        let lock = Lock::<25>::new(());
        let _guard = lock.lock();
        assert_alloc_allowed::<MockArch>();
    }

    #[test]
    fn test_alloc_allowed_under_non_no_alloc_and_after_drop() {
        let [cpu] = test_cpus!(1);
        let outer = Lock::<25, LOCK_FLAG_NONE>::new(());
        let guard = outer.lock();
        cpu.assert_spin_state(1 << 25, 0, false);
        assert_alloc_allowed::<MockArch>();
        let inner = Lock::<5>::new(());
        let inner = inner.lock();
        cpu.assert_spin_state(1 << 25 | 1 << 5, 1, false);
        drop(inner);
        assert_alloc_allowed::<MockArch>();
        drop(guard);
        assert_alloc_allowed::<MockArch>();
        cpu.assert_spin_state(0, 0, true);
    }

    #[test]
    fn test_kmutex_under_spinlock_or_irq_panics() {
        let [cpu] = test_cpus!(1);
        let lock = Lock::<25>::new(());
        let spin = lock.lock();
        assert_panics("while holding spinlock", || check_mutex_acquire::<MockArch>(120));
        cpu.assert_spin_state(1 << 25, 1, false);
        drop(spin);

        let saved = MockArch::disable_irqs();
        let irq = IrqDepthGuard::<MockArch>::enter();
        assert_eq!(cpu.state.irq_depth.load(Ordering::Relaxed), 1);
        assert_panics("inside IRQ/trap", || check_mutex_acquire::<MockArch>(120));
        assert!(!cpu.irqs_enabled.load(Ordering::Acquire));
        drop(irq);
        MockArch::restore_irqs(saved);

        cpu.rt.store(true, Ordering::Release);
        assert_panics("Hard-RT violation", || check_mutex_acquire::<MockArch>(120));
        assert!(cpu.irqs_enabled.load(Ordering::Acquire));
        assert_eq!(cpu.state.held_mutex_mask.load(Ordering::Relaxed), 0);
    }

    #[test]
    #[should_panic(expected = "while holding spinlock")]
    fn test_kmutex_under_spinlock_panics() {
        let _ = test_cpus!(1);
        let lock = Lock::<25>::new(());
        let _spin = lock.lock();
        drop(MutexGuard::enter(120));
    }

    #[test]
    #[should_panic(expected = "inside IRQ/trap")]
    fn test_kmutex_under_irq_panics() {
        let _ = test_cpus!(1);
        MockArch::disable_irqs();
        let _irq = IrqDepthGuard::<MockArch>::enter();
        drop(MutexGuard::enter(120));
    }

    #[test]
    #[should_panic(expected = "Hard-RT violation")]
    fn test_kmutex_in_rt_mode_panics() {
        let [cpu] = test_cpus!(1);
        cpu.rt.store(true, Ordering::Release);
        drop(MutexGuard::enter(120));
    }

    #[test]
    #[should_panic(expected = "lock-rank violation")]
    fn test_kmutex_rank_inversion_panics() {
        let _ = test_cpus!(1);
        let _dma = MutexGuard::enter(110);
        drop(MutexGuard::enter(130));
    }

    #[test]
    fn test_kmutex_descending_order_and_migration() {
        let [first, second] = test_cpus!(2);
        let life = MutexGuard::enter(140);
        let bus = MutexGuard::enter(130);
        let storage = MutexGuard::enter(120);
        let expected = 1 << 40 | 1 << 30 | 1 << 20;
        check_mutex_acquire::<MockArch>(110);
        assert_eq!(first.state.held_mutex_mask.load(Ordering::Relaxed), expected, "check only");
        let dma = MutexGuard::enter(110);
        let token = MockArch::disable_irqs();
        let mask = first.state.swap_mutex_mask(0);
        assert_eq!(mask, expected | 1 << 10);
        MockArch::restore_irqs(token);

        second.select();
        let token = MockArch::disable_irqs();
        assert_eq!(second.state.swap_mutex_mask(mask), 0);
        MockArch::restore_irqs(token);
        drop(dma);
        assert_eq!(second.state.held_mutex_mask.load(Ordering::Relaxed), expected);
        drop(storage);
        drop(bus);
        drop(life);
        assert_eq!(second.state.held_mutex_mask.load(Ordering::Relaxed), 0);
        assert_eq!(first.state.held_mutex_mask.load(Ordering::Relaxed), 0);
    }

    #[test]
    #[should_panic(expected = "Hard-RT violation")]
    fn test_spinlock_in_rt_mode_traps() {
        let [cpu] = test_cpus!(1);
        cpu.rt.store(true, Ordering::Release);
        let safe = Lock::<8, { LOCK_FLAG_NO_ALLOC | LOCK_FLAG_RT_SAFE }>::new(());
        drop(safe.lock());
        cpu.assert_spin_state(0, 0, true);
        let forbidden = Lock::<25>::new(());
        assert_panics("Hard-RT violation", || drop(forbidden.try_lock()));
        cpu.assert_spin_state(0, 0, true);
        let panic = catch_unwind(AssertUnwindSafe(|| drop(forbidden.lock()))).unwrap_err();
        cpu.assert_spin_state(0, 0, true);
        assert!(!forbidden.is_locked());
        resume_unwind(panic);
    }

    #[test]
    fn test_ranked_lock_try_lock_and_unlock_keep_irqs_off_maintain_lockdep_state() {
        let [owner, contender] = test_cpus!(2);
        let busy = Lock::<20>::new(());
        let outer = Lock::<35>::new(());
        let inner = Lock::<30>::new(());
        let busy_guard = busy.lock();
        thread::scope(|s| {
            s.spawn(|| {
                contender.select();
                assert!(busy.try_lock().is_none());
                contender.assert_spin_state(0, 0, true);
                assert_eq!(contender.state.saved_irqs.load(Ordering::Relaxed), 0, "failed CAS saved a token");
                let high = outer.try_lock().unwrap();
                assert!(busy.try_lock().is_none());
                contender.assert_spin_state(1 << 35, 1, false);
                let low = inner.try_lock().unwrap();
                drop(high);
                contender.assert_spin_state(1 << 30, 1, false);
                drop(low);
                contender.assert_spin_state(0, 0, true);
            });
        });
        drop(busy_guard);
        owner.assert_spin_state(0, 0, true);

        let high = outer.lock();
        let low = inner.lock();
        assert_panics("lock-rank violation", || drop(outer.try_lock()));
        owner.assert_spin_state(1 << 35 | 1 << 30, 2, false);
        drop(high);
        owner.assert_spin_state(1 << 30, 1, false);
        let restores = owner.restores.load(Ordering::Relaxed);
        let token = low.unlock_keep_irqs_off();
        assert_eq!(token, 1, "parking inherits the outermost IRQ token");
        assert_eq!(owner.restores.load(Ordering::Relaxed), restores);
        owner.assert_spin_state(0, 0, false);
        MockArch::restore_irqs(token);
        owner.assert_spin_state(0, 0, true);
    }

    #[test]
    fn test_nested_unlock_keep_irqs_off_releases_only_its_lock() {
        let [cpu] = test_cpus!(1);
        let table = Lock::<35>::new(());
        let futex = Lock::<30>::new(());
        let outer = table.lock();
        let inner = futex.lock();
        assert_panics("unlock_keep_irqs_off", || { inner.unlock_keep_irqs_off(); });
        assert!(!futex.is_locked());
        cpu.assert_spin_state(1 << 35, 1, false);
        drop(outer);
        cpu.assert_spin_state(0, 0, true);
    }

    #[test]
    fn test_ranked_locks_inside_manual_and_legacy_irq_masks() {
        let [cpu] = test_cpus!(1);
        let table = Lock::<35>::new(());
        let futex = Lock::<30>::new(());
        let exercise = || {
            let high = table.lock();
            let low = futex.try_lock().unwrap();
            drop(high);
            cpu.assert_spin_state(1 << 30, 1, false);
            drop(low);
            cpu.assert_spin_state(0, 0, false);
        };
        let token = MockArch::disable_irqs();
        exercise();
        MockArch::restore_irqs(token);
        cpu.assert_spin_state(0, 0, true);
        let legacy = IrqSpinLock::<(), MockArch>::new(());
        let guard = legacy.lock();
        exercise();
        drop(guard);
        cpu.assert_spin_state(0, 0, true);
    }

    #[test]
    fn test_ranked_lock_restores_irqs_on_rank_violation_panic() {
        let [cpu] = test_cpus!(1);
        let low = Lock::<5>::new(());
        let high = Lock::<20>::new(());
        let guard = low.lock();
        assert_panics("lock-rank violation", || drop(high.lock()));
        cpu.assert_spin_state(1 << 5, 1, false);
        assert_panics("lock-rank violation", || drop(high.try_lock()));
        cpu.assert_spin_state(1 << 5, 1, false);
        assert!(!high.is_locked());
        drop(guard);
        cpu.assert_spin_state(0, 0, true);
        assert_eq!(cpu.restores.load(Ordering::Relaxed), cpu.disables.load(Ordering::Relaxed));
    }

    #[test]
    fn test_ranked_lock_calls_spin_wait_hook_on_contention() {
        let [cpu, waiter] = test_cpus!(2);
        let lock = RankedIrqSpinLock::<u32, MockArch, 25>::new(0);
        thread::scope(|s| {
            let mut first = lock.lock();
            *first = 19;
            s.spawn(|| {
                waiter.select();
                let mut next = lock.lock();
                assert_eq!(*next, 19);
                *next += 1;
                drop(next);
                waiter.assert_spin_state(0, 0, true);
            });
            super::tests::wait_for(|| waiter.spins.load(Ordering::Relaxed) != 0);
            drop(first);
        });
        assert_eq!(*lock.try_lock().unwrap(), 20);
        assert_eq!(cpu.spins.load(Ordering::Relaxed), 0);
        cpu.assert_spin_state(0, 0, true);
    }

    #[test]
    fn test_rt_mode_hook_default_arch_wiring() {
        struct DefaultHookArch;
        impl Arch for DefaultHookArch { cpu_primitives!(); }
        struct ClearHook;
        impl Drop for ClearHook {
            fn drop(&mut self) { RT_MODE_HOOK.clear(); }
        }
        let [cpu] = test_cpus!(1);
        let reset = ClearHook;
        install_rt_mode_hook(|| true);
        assert!(DefaultHookArch::in_rt_mode());
        let legacy = IrqSpinLock::<(), DefaultHookArch>::new(());
        drop(legacy.lock());
        let restricted = RankedIrqSpinLock::<(), DefaultHookArch, 25>::new(());
        assert_panics("Hard-RT violation", || drop(restricted.lock()));
        assert!(cpu.irqs_enabled.load(Ordering::Acquire));
        let safe = RankedIrqSpinLock::<(), DefaultHookArch, 8, LOCK_FLAG_RT_SAFE>::new(());
        drop(safe.try_lock().unwrap());
        drop(reset);
        assert!(!DefaultHookArch::in_rt_mode());
        // Untracked boot path uses the guard's own token and LIFO release.
        let outer = restricted.lock();
        drop(safe.lock());
        assert!(!cpu.irqs_enabled.load(Ordering::Acquire));
        let token = outer.unlock_keep_irqs_off();
        assert_eq!(token, 1);
        assert!(!cpu.irqs_enabled.load(Ordering::Acquire));
        DefaultHookArch::restore_irqs(token);
        cpu.assert_spin_state(0, 0, true);
    }

    #[test]
    fn test_irq_depth_guard_nesting_and_cpu_mismatch() {
        let [cpu, other] = test_cpus!(2);
        MockArch::disable_irqs();
        let depth = || cpu.state.irq_depth.load(Ordering::Relaxed);
        assert_eq!(depth(), 0);
        let outer = IrqDepthGuard::<MockArch>::enter();
        assert_eq!(depth(), 1);
        let inner = IrqDepthGuard::<MockArch>::enter();
        assert_eq!(depth(), 2);
        drop(inner);
        assert_eq!(depth(), 1);
        drop(outer);
        assert_eq!(depth(), 0);

        let misplaced = IrqDepthGuard::<MockArch>::enter();
        other.select();
        MockArch::disable_irqs();
        assert_panics("different CPU", || drop(misplaced));
        assert_eq!(depth(), 1);
        assert_eq!(other.state.irq_depth.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_lockdep_rank_boundaries_and_unheld_release() {
        let [cpu] = test_cpus!(1);
        let outer = Lock::<63>::new(());
        let leaf = Lock::<0>::new(());
        let outer = outer.lock();
        let leaf = leaf.lock();
        assert_panics("invalid spinlock rank", || { let _ = lockdep::check_spin_acquire::<MockArch>(64); });
        assert_panics("unheld spinlock", || { lockdep::exit_spin::<MockArch>(1, LOCK_FLAG_NONE, 0); });
        cpu.assert_spin_state(1 << 63 | 1, 2, false);
        drop(outer);
        drop(leaf);
        cpu.assert_spin_state(0, 0, true);

        let outer = MutexGuard::enter(rank::KMUTEX_MAX);
        let leaf = MutexGuard::enter(rank::KMUTEX_MIN);
        assert_panics("lock-rank violation", || check_mutex_acquire::<MockArch>(rank::KMUTEX_MIN));
        assert_panics("invalid KMutex rank", || enter_mutex::<MockArch>(99));
        assert_panics("invalid KMutex rank", || exit_mutex::<MockArch>(164));
        assert_panics("unheld KMutex", || exit_mutex::<MockArch>(110));
        assert!(cpu.irqs_enabled.load(Ordering::Acquire), "mutex violation stranded IRQs off");
        assert_eq!(cpu.state.held_mutex_mask.load(Ordering::Relaxed), 1 << 63 | 1);
        drop(leaf);
        drop(outer);
        assert_eq!(cpu.state.held_mutex_mask.load(Ordering::Relaxed), 0);
    }
}
