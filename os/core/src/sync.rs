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
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};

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
    _not_send: PhantomData<*const ()>,
}

impl<T, A: Arch> IrqSpinLock<T, A> {
    pub const fn new(value: T) -> Self {
        Self { inner: TicketSpinLock::new(value), _arch: PhantomData }
    }

    #[cfg_attr(relax, makepad::allow_effect(unbounded_loop, indirect_open, reason = "ticket spin with interrupts masked, so every holder runs to its release; the Arch hooks are CPU instructions"))]
    pub fn lock(&self) -> IrqGuard<'_, T, A> {
        let saved = A::disable_irqs();
        let ticket = self.inner.next.fetch_add(1, Ordering::Relaxed);
        while self.inner.owner.load(Ordering::Acquire) != ticket {
            A::spin_wait_hook();
            A::pause();
        }
        self.guard(saved)
    }

    fn guard(&self, saved: usize) -> IrqGuard<'_, T, A> {
        if let Some(st) = A::lock_state() {
            let depth = st.legacy_spin_depth.load(Ordering::Relaxed);
            st.legacy_spin_depth.store(depth + 1, Ordering::Relaxed);
        }
        IrqGuard { lock: self, saved, _not_send: PhantomData }
    }

    pub fn try_lock(&self) -> Option<IrqGuard<'_, T, A>> {
        let saved = A::disable_irqs();
        let owner = self.inner.owner.load(Ordering::Acquire);
        if self.inner.next.compare_exchange(owner, owner.wrapping_add(1), Ordering::Acquire, Ordering::Relaxed).is_ok() {
            Some(self.guard(saved))
        } else {
            A::restore_irqs(saved);
            None
        }
    }
}

impl<T, A: Arch> IrqGuard<'_, T, A> {
    fn release(&self) {
        self.lock.inner.unlock();
        if let Some(st) = A::lock_state() {
            let depth = st.legacy_spin_depth.load(Ordering::Relaxed);
            st.legacy_spin_depth.store(depth - 1, Ordering::Relaxed);
        }
    }

    /// Releases the lock but leaves interrupts off. Returns the saved interrupt state for a
    /// later `Arch::restore_irqs`. A thread that parks uses this so no interrupt can run between
    /// the unlock and its context switch.
    pub fn unlock_keep_irqs_off(self) -> usize {
        let saved = self.saved;
        self.release();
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
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "Arch hooks mask and restore interrupts and find the CPU lock state: CPU instructions and a per-CPU load"))]
    fn drop(&mut self) {
        self.release();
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

    #[cfg_attr(relax, makepad::allow_effect(unbounded_loop, indirect_open, reason = "ticket spin with interrupts masked, so every holder runs to its release; the Arch hooks are CPU instructions"))]
    #[inline]
    pub fn lock(&self) -> RankedIrqGuard<'_, T, A, RANK, FLAGS> {
        let (saved, state) = self.begin_acquire();
        if let Some(st) = state {
            lockdep::commit_spin_acquire(st, RANK, FLAGS, saved);
        }
        let ticket = self.next.fetch_add(1, Ordering::Relaxed);
        if self.owner.load(Ordering::Acquire) != ticket {
            // Contended only: the rank's bit is already held, so say that this CPU waits.
            let outer = state.map(|st| st.begin_spin_wait(RANK, A::read_timestamp_ticks()));
            while self.owner.load(Ordering::Acquire) != ticket {
                A::spin_wait_hook();
                A::pause();
            }
            if let (Some(st), Some(outer)) = (state, outer) {
                st.end_spin_wait(outer);
            }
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
    /// The running thread's id, or 0 where there is none (early boot).
    #[inline(always)]
    fn current_thread() -> u64 { 0 }
    /// The running thread is about to block on a mutex of `rank` held by `owner` (0 when
    /// unknown): publish it, e.g. in the thread's `lockdep::LockWait`.
    #[inline(always)]
    fn note_wait_begin(_rank: u8, _owner: u64) {}
    /// That wait ended, acquired or cancelled.
    #[inline(always)]
    fn note_wait_end(_rank: u8) {}
}

const FREE: u32 = 0;
const HELD: u32 = 1;
const CONTENDED: u32 = 2;

/// A library with static mutexes can bind the kernel's lock validation at link
/// time, without naming the architecture or depending on the kernel binary.
pub struct MutexChecks {
    check: fn(u8),
    enter: fn(u8),
    exit: fn(u8),
    thread: fn() -> u64,
    wait_begin: fn(u8, u64),
    wait_end: fn(u8),
}

impl MutexChecks {
    pub const fn new<B: KMutexBackend>() -> Self {
        Self {
            check: |rank| {
                B::assert_not_rt(rank);
                lockdep::check_mutex_acquire::<B::Arch>(rank);
            },
            enter: |rank| {
                lockdep::enter_mutex::<B::Arch>(rank);
                B::note_locked(rank);
            },
            exit: |rank| {
                B::note_unlocked(rank);
                lockdep::exit_mutex::<B::Arch>(rank);
            },
            thread: B::current_thread,
            wait_begin: B::note_wait_begin,
            wait_end: B::note_wait_end,
        }
    }

    /// Host libraries have no kernel per-CPU state.
    #[cfg(not(target_os = "none"))]
    pub const HOST: Self = Self { check: |_| {}, enter: |_| {}, exit: |_| {}, thread: || 0, wait_begin: |_, _| {}, wait_end: |_| {} };
}

/// The backend can be selected at acquisition time for statics shared by
/// several platforms. Only the guard carries the backend type.
pub trait MutexPlatform: 'static {
    fn checks() -> &'static MutexChecks;
    fn wait(word: &AtomicU32, expected: u32);
    fn wake_one(word: &AtomicU32);
}

impl<B: KMutexBackend> MutexPlatform for B {
    #[inline]
    fn checks() -> &'static MutexChecks { &const { MutexChecks::new::<B>() } }
    fn wait(word: &AtomicU32, expected: u32) { B::wait(word, expected); }
    fn wake_one(word: &AtomicU32) { B::wake_one(word); }
}

pub struct KMutex<T, B, const RANK: u8> {
    state: AtomicU32,
    /// The holding thread, 0 when free or unknown: readable without taking the mutex.
    owner: AtomicU64,
    data: UnsafeCell<T>,
    _backend: PhantomData<fn() -> B>,
}

// SAFETY: the atomic state admits one guard at a time, independently of
// which platform supplies the wait and wake callbacks.
unsafe impl<T: Send, B, const R: u8> Sync for KMutex<T, B, R> {}
unsafe impl<T: Send, B, const R: u8> Send for KMutex<T, B, R> {}

pub struct KMutexGuard<'a, T, B: MutexPlatform, const RANK: u8> {
    state: &'a AtomicU32,
    owner: &'a AtomicU64,
    data: &'a UnsafeCell<T>,
    _not_send: PhantomData<*const B>,
}

impl<T, B, const RANK: u8> KMutex<T, B, RANK> {
    const _VALID_RANK: () = assert!(RANK >= rank::KMUTEX_MIN && RANK <= rank::KMUTEX_MAX);

    pub const fn new(value: T) -> Self {
        let () = Self::_VALID_RANK;
        Self { state: AtomicU32::new(FREE), owner: AtomicU64::new(0), data: UnsafeCell::new(value), _backend: PhantomData }
    }

    /// The thread holding the mutex, when held by a thread the backend can name.
    pub fn owner(&self) -> Option<u64> {
        Some(self.owner.load(Ordering::Relaxed)).filter(|&owner| owner != 0)
    }

    fn acquire<P: MutexPlatform>(&self, wait: bool, mut cancelled: impl FnMut() -> bool) -> Option<KMutexGuard<'_, T, P, RANK>> {
        let checks = P::checks();
        (checks.check)(RANK);
        if self.state.compare_exchange(FREE, HELD, Ordering::Acquire, Ordering::Relaxed).is_err() {
            if !wait { return None; }
            (checks.wait_begin)(RANK, self.owner.load(Ordering::Relaxed));
            while self.state.swap(CONTENDED, Ordering::Acquire) != FREE {
                // Only after a swap that failed to take it: a waiter woken to a free mutex
                // takes it, so a cancellation never swallows the wakeup another waiter needs.
                if cancelled() {
                    (checks.wait_end)(RANK);
                    return None;
                }
                P::wait(&self.state, CONTENDED);
            }
            (checks.wait_end)(RANK);
        }
        (checks.enter)(RANK);
        self.owner.store((checks.thread)(), Ordering::Relaxed);
        Some(KMutexGuard { state: &self.state, owner: &self.owner, data: &self.data, _not_send: PhantomData })
    }
}

impl<T, const RANK: u8> KMutex<T, (), RANK> {
    pub fn lock_with<P: MutexPlatform>(&self) -> KMutexGuard<'_, T, P, RANK> {
        self.acquire::<P>(true, || false).unwrap()
    }
}

impl<T, B: KMutexBackend, const RANK: u8> KMutex<T, B, RANK> {
    pub fn lock(&self) -> KMutexGuard<'_, T, B, RANK> {
        self.acquire::<B>(true, || false).unwrap()
    }

    pub fn try_lock(&self) -> Option<KMutexGuard<'_, T, B, RANK>> {
        self.acquire::<B>(false, || false)
    }

    /// Waits like `lock` until acquired or `cancelled` answers true between wakeups. A
    /// cancelled waiter leaves nothing behind: at most the owner's release wakes no one.
    pub fn lock_cancellable(&self, cancelled: impl FnMut() -> bool) -> Option<KMutexGuard<'_, T, B, RANK>> {
        self.acquire::<B>(true, cancelled)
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

impl<T, B: MutexPlatform, const R: u8> Deref for KMutexGuard<'_, T, B, R> {
    type Target = T;
    fn deref(&self) -> &T { unsafe { &*self.data.get() } }
}
impl<T, B: MutexPlatform, const R: u8> DerefMut for KMutexGuard<'_, T, B, R> {
    fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.data.get() } }
}
impl<T, B: MutexPlatform, const R: u8> Drop for KMutexGuard<'_, T, B, R> {
    fn drop(&mut self) {
        (B::checks().exit)(R);
        self.owner.store(0, Ordering::Relaxed);
        if self.state.swap(FREE, Ordering::Release) == CONTENDED {
            B::wake_one(self.state);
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
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "Arch hooks mask and restore interrupts and find the CPU lock state: CPU instructions and a per-CPU load"))]
    fn drop(&mut self) {
        self.lock.unlock_ticket();
        if let SpinExit::RestoreIrqs(saved) = lockdep::exit_spin::<A>(RANK, FLAGS, self.saved) {
            A::restore_irqs(saved);
        }
    }
}

/// Transfers a thread's runqueue link to its reaper. Returns true if the exiting
/// thread must enqueue itself (detach won), false if its joiner or detacher owns it.
/// IRQs stay masked through the switch off the exiting stack, even for a kernel
/// thread with no detach state.
pub fn begin_thread_exit<A: Arch>(life: Option<&AtomicU8>, joinable: u8, ended: u8) -> bool {
    A::disable_irqs();
    life.is_some_and(|state| state.compare_exchange(joinable, ended, Ordering::AcqRel, Ordering::Acquire).is_err())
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

/// Many producers notify a service worker. Changes during a pass prevent
/// sleep. Once the worker arms its wait, only the first change needs a wake.
///
/// One word holds the whole protocol: bit 0 is the arm bit, the bits above it
/// count notifications, so a carry never reaches the arm bit.
/// - A notification adds 2 and takes the arm bit; whoever took it set wakes.
/// - Only a notification clears the arm bit. A waiter that times out or gives
///   up leaves it set: that costs one spurious wake, where clearing it could
///   lose another waiter's.
/// - One waiter per word ([`Self::wait`]), or a producer that wakes all of
///   them, each arming from its own [`Self::observe`].
/// - The word lives inside this value, in memory the notifying side owns: an
///   interrupt handler writes it. There is no constructor over a borrowed
///   word, and a guest waits through a system call, never on its own page.
/// - A device writes memory, not this word. Before parking on its interrupt,
///   unmask it, complete the write (`dsb` and a read-back), and only then look
///   at the ring once more: [`Self::wait_device`].
/// - The count wraps after 2^31 notifications. A waiter that slept through
///   exactly that many would see no change, so a wait keeps a timeout.
#[derive(Default)]
pub struct ServiceWake {
    word: AtomicU32,
    /// The count the worker's current pass started at. Only the worker writes it.
    seen: AtomicU32,
}

impl ServiceWake {
    const ARMED: u32 = 1;
    const STEP: u32 = 2;

    pub const fn new() -> Self { Self { word: AtomicU32::new(0), seen: AtomicU32::new(0) } }

    /// Call after publishing the change. `wake` wakes the word's waiter, or
    /// every one of them if there may be several.
    pub fn notify(&self, wake: impl FnOnce(*const u32)) {
        if self.word.fetch_add(Self::STEP, Ordering::AcqRel) & Self::ARMED != 0
            && self.word.fetch_and(!Self::ARMED, Ordering::AcqRel) & Self::ARMED != 0
        {
            wake(self.word.as_ptr());
        }
    }

    /// The count of notifications so far. Look for work after this, then
    /// [`Self::arm_from`] it.
    pub fn observe(&self) -> u32 {
        self.word.load(Ordering::Acquire) & !Self::ARMED
    }

    /// Arms the wait unless something was notified since `seen`. Returns the
    /// value to park on: the wait must compare the word with it on entry, or
    /// latch notifications.
    pub fn arm_from(&self, seen: u32) -> Option<u32> {
        let armed = seen | Self::ARMED;
        match self.word.compare_exchange(seen, armed, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => Some(armed),
            // Still armed from a wait that timed out.
            Err(word) => (word == armed).then_some(armed),
        }
    }

    /// The consumer observes every change up to this point in the new pass.
    pub fn begin_pass(&self) {
        self.seen.store(self.observe(), Ordering::Relaxed);
    }

    /// Whether the worker may sleep: nothing was notified since `begin_pass`.
    /// Call `begin_pass` before consuming work, even after a timeout.
    pub fn arm(&self) -> bool {
        self.arm_from(self.seen.load(Ordering::Relaxed)).is_some()
    }

    pub fn wait(&self, park: impl FnOnce(*const u32, u32)) {
        self.wait_device(|| {}, || false, park);
    }

    /// [`Self::wait`] for work a device completes in memory. `unmask` enables
    /// its interrupt and completes that write before returning; `ready` then
    /// looks at the ring, for a completion whose interrupt came before.
    pub fn wait_device(&self, unmask: impl FnOnce(), ready: impl FnOnce() -> bool, park: impl FnOnce(*const u32, u32)) {
        if let Some(armed) = self.arm_from(self.seen.load(Ordering::Relaxed)) {
            unmask();
            if !ready() { park(self.word.as_ptr(), armed); }
        }
        self.begin_pass();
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

/// A failed `SpscByteRing::try_pop` leaves the ring and destination unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PopError {
    Empty,
    /// The next record needs this many bytes.
    TooSmall(usize),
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

    // The consumer owns this record until it releases head. Without a
    // destination, only read its length, even for a zero-byte record.
    fn read_record(&self, out: Option<&mut [u8]>) -> Result<usize, PopError> {
        let buf = self.buf.load(Ordering::Acquire);
        let head = self.head.load(Ordering::Relaxed);
        if buf.is_null() || self.tail.load(Ordering::Acquire) == head {
            return Err(PopError::Empty);
        }
        let cap = self.cap.load(Ordering::Relaxed);
        let mut len = [0u8; 4];
        Self::copy_out(buf, cap, head, &mut len);
        let len = u32::from_le_bytes(len) as usize;
        let Some(out) = out else { return Ok(len); };
        if out.len() < len {
            return Err(PopError::TooSmall(len));
        }
        Self::copy_out(buf, cap, head.wrapping_add(4), &mut out[..len]);
        self.head.store(head.wrapping_add(4 + len), Ordering::Release);
        Ok(len)
    }

    /// Consumer: the length of the next record, if there is one.
    pub fn peek_len(&self) -> Option<usize> {
        self.read_record(None).ok()
    }

    /// Copies one whole record, distinguishing an empty ring from a short destination.
    pub fn try_pop(&self, out: &mut [u8]) -> Result<usize, PopError> {
        self.read_record(Some(out))
    }

    /// Consumer: moves the next record into `out` and returns its length. `None` when the ring
    /// is empty or `out` is shorter than the record (which then stays; see `peek_len`).
    pub fn pop(&self, out: &mut [u8]) -> Option<usize> {
        self.try_pop(out).ok()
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

    #[test]
    fn service_kick_never_waits_behind_a_poll_timeout() {
        let service = ServiceWake::new();
        for _ in 0..32 {
            service.notify(|_| panic!("worker is draining"));
        }
        service.wait(|_, _| panic!("pending kick must skip sleep"));
        let mut wakes = 0;
        service.wait(|word, expected| {
            assert_eq!(service.word.load(Ordering::Acquire), expected);
            for _ in 0..32 {
                service.notify(|addr| { assert_eq!(addr, word); wakes += 1; });
            }
            assert_ne!(service.word.load(Ordering::Acquire), expected);
        });
        assert_eq!(wakes, 1);
        let mut parked = false;
        service.wait(|_, _| parked = true);
        assert!(parked);
        // The wait timed out and left its arm bit: one wake too many, once.
        for _ in 0..32 { service.notify(|_| wakes += 1); }
        assert_eq!(wakes, 2);
        service.wait(|_, _| panic!("kick after timeout must skip sleep"));
    }

    #[test]
    fn a_cancelled_waiter_never_costs_another_its_wake() {
        let service = ServiceWake::new();
        // Two waiters of one word: the producer wakes all of them.
        let (a, b) = (service.observe(), service.observe());
        let armed = service.arm_from(a).unwrap();
        assert_eq!((armed, service.arm_from(b)), (1, Some(1)), "bit 0 arms");
        // The first times out and goes on; the second is still parked.
        assert_eq!(service.observe(), a);
        let mut wakes = 0;
        service.notify(|_| wakes += 1);
        assert_eq!((wakes, service.word.load(Ordering::Relaxed)), (1, 2), "the producer took the arm bit and moved the count");
        assert_eq!(service.arm_from(b), None, "a change since the look");

        // The count wraps without touching the arm bit.
        let service = ServiceWake { word: AtomicU32::new(u32::MAX - 1), seen: AtomicU32::new(u32::MAX - 1) };
        assert!(service.arm());
        service.notify(|_| wakes += 1);
        assert_eq!((wakes, service.word.load(Ordering::Relaxed), service.arm()), (2, 0, false));
        service.begin_pass();
        assert!(service.arm());
    }

    #[test]
    fn a_device_completion_before_its_unmask_is_seen_by_the_recheck() {
        use core::cell::Cell;
        let service = ServiceWake::new();
        let (unmasked, done) = (Cell::new(false), Cell::new(false));
        // The device finished while its interrupt was masked, so nothing notified.
        done.set(true);
        service.wait_device(|| unmasked.set(true), || { assert!(unmasked.get()); done.get() }, |_, _| panic!("the ring has work"));
        done.set(false);
        let mut parked = 0;
        service.wait_device(|| {}, || done.get(), |_, _| parked += 1);
        assert_eq!(parked, 1);
    }

    #[test]
    fn no_wake_is_lost_between_two_threads() {
        const ROUNDS: u32 = 2_000;
        let service = ServiceWake::new();
        let work = AtomicU32::new(0);
        let (kick, kicked) = mpsc::channel();
        thread::scope(|s| {
            s.spawn(|| {
                let kick = kick;
                for _ in 0..ROUNDS {
                    work.fetch_add(1, Ordering::Relaxed);
                    service.notify(|_| kick.send(()).unwrap());
                }
            });
            let mut taken = 0;
            while taken < ROUNDS {
                service.begin_pass();
                taken += work.swap(0, Ordering::Relaxed);
                if taken < ROUNDS && service.arm() {
                    // A stale kick only costs a pass; a missing one fails here.
                    kicked.recv_timeout(Duration::from_secs(5)).expect("lost wake");
                }
            }
        });
    }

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
        assert_eq!(ring.try_pop(&mut []), Err(PopError::Empty));
        let mut storage = [0u8; 64];
        unsafe { ring.attach(storage.as_mut_ptr(), storage.len()) };

        assert!(ring.push(&[b""]));
        assert_eq!(ring.peek_len(), Some(0));
        assert_eq!(ring.try_pop(&mut []), Ok(0));
        assert_eq!(ring.try_pop(&mut []), Err(PopError::Empty));

        // Records of several parts, a wrap of the storage, full and empty.
        assert!(ring.push(&[b"abc", b"", b"defgh"]));
        assert_eq!(ring.peek_len(), Some(8));
        assert_eq!(ring.pop(&mut [0; 4]), None, "a short buffer leaves the record in the ring");
        let mut out = [0u8; 64];
        assert_eq!(ring.pop(&mut out).map(|n| &out[..n]), Some(&b"abcdefgh"[..]));
        assert_eq!((ring.pop(&mut out), ring.peek_len()), (None, None));
        // A 27-byte stride visits all 64 offsets, wrapping both headers and payloads.
        for round in 0..40u8 {
            let rec = [round; 23];
            assert!(ring.push(&[&rec[..10], &rec[10..]]), "round {round}");
            assert!(ring.push(&[&rec]), "two records of 27 bytes fit 64");
            assert!(!ring.push(&[&rec]), "a third does not, and is refused whole");
            let mut short = [0xa5; 22];
            assert_eq!(ring.try_pop(&mut short), Err(PopError::TooSmall(23)));
            assert_eq!(short, [0xa5; 22]);
            assert_eq!(ring.try_pop(&mut out), Ok(23));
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
        ($($before_mask:expr)?) => {
            const PAGE_SIZE: usize = 4096;
            const PAGE_SHIFT: usize = 12;
            fn read_timestamp_ticks() -> u64 { 0 }
            fn pause() { thread::yield_now(); }
            fn halt() {}
            fn disable_irqs() -> usize {
                $($before_mask;)?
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
            assert!(cpu.state.observe().waiting_spin.is_some(), "a contended wait is told from ownership");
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

    static EXIT_LIFE: AtomicU8 = AtomicU8::new(0);
    const LIFE_ENDED: u8 = 2;
    struct ExitArch;
    impl Arch for ExitArch {
        // Model a timer interrupt at the last instant before masking.
        cpu_primitives!(assert_ne!(EXIT_LIFE.load(Ordering::Acquire), LIFE_ENDED));
    }

    #[test]
    fn exit_current_vs_detach_stress_test() {
        let [cpu] = test_cpus!(1);
        const JOINABLE: u8 = 0;
        const DETACHED: u8 = 1;
        const ZOMBIE: u8 = 3;
        for i in 0..10_000 {
            let life = &EXIT_LIFE;
            life.store(JOINABLE, Ordering::Release);
            let detach = || match life.compare_exchange(JOINABLE, DETACHED, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => false,
                Err(LIFE_ENDED) => {
                    life.store(ZOMBIE, Ordering::Release);
                    true
                }
                Err(_) => panic!("duplicate detach"),
            };
            // Interleave detach before publication, between publication and
            // marking dead, while still on the CPU, and after the stack switch.
            let at = i % 4;
            let mut pushes = usize::from(at == 0 && detach());
            if begin_thread_exit::<ExitArch>(Some(life), JOINABLE, LIFE_ENDED) {
                life.store(ZOMBIE, Ordering::Release);
                pushes += 1;
            }
            pushes += usize::from(at == 1 && detach());
            // An IRQ here would still see a runnable thread and reuse its link.
            assert!(!cpu.irqs_enabled.load(Ordering::Acquire));
            pushes += usize::from(at == 2 && detach());
            let can_reap = |queued: usize, on_cpu: bool| queued != 0 && !on_cpu;
            assert!(!can_reap(pushes, true));
            ExitArch::enable_irqs();
            pushes += usize::from(at == 3 && detach());
            assert!(can_reap(pushes, false));
            assert_eq!(life.load(Ordering::Acquire), ZOMBIE);
            assert_eq!(pushes, 1);
        }
    }

    #[test]
    fn lockdep_arm64_rank_and_irq_drain_guard_test() {
        let [cpu, other] = test_cpus!(2);
        let can_drain = lockdep::can_drain_console_now::<MockArch>;
        let queue = Lock::<{ rank::RUNQ }>::new(());
        let futex = Lock::<{ rank::FUTEX }>::new(());
        let running = queue.lock();
        assert!(!can_drain());
        assert_panics("lock-rank violation", || drop(futex.lock()));
        other.select();
        assert!(can_drain());
        cpu.select();
        drop(running);
        assert!(can_drain());

        let saved = MockArch::disable_irqs();
        let irq = IrqDepthGuard::<MockArch>::enter();
        let fiq = IrqDepthGuard::<MockArch>::enter();
        assert!(!can_drain());
        drop(fiq);
        assert!(!can_drain());
        drop(irq);
        cpu.assert_spin_state(0, 0, false);
        MockArch::restore_irqs(saved);
        assert!(can_drain());
        cpu.assert_spin_state(0, 0, true);
    }

    #[test]
    fn storage_can_call_usb_with_platform_mutex_checks() {
        let [cpu] = test_cpus!(1);
        let storage = Mutex::<{ rank::KMUTEX_STORAGE }>::new(0);
        let usb = KMutex::<_, (), { rank::KMUTEX_USB }>::new(());
        let outer = storage.lock();
        let inner = usb.lock_with::<MockBackend>();
        assert_panics("lock-rank violation", || drop(usb.lock_with::<MockBackend>()));
        drop(inner);
        drop(outer);
        assert_eq!(cpu.state.held_mutex_mask.load(Ordering::Relaxed), 0);
        let saved = MockArch::disable_irqs();
        let irq = IrqDepthGuard::<MockArch>::enter();
        assert_panics("inside IRQ/trap", || drop(usb.lock_with::<MockBackend>()));
        drop(irq);
        MockArch::restore_irqs(saved);
    }

    #[test]
    fn irq_try_lock_preserves_interrupt_state() {
        let [owner, contender] = test_cpus!(2);
        let lock = IrqSpinLock::<_, MockArch>::new(42);
        let guard = lock.lock();
        let nested = IrqSpinLock::<_, MockArch>::new(());
        let saved = nested.try_lock().unwrap().unlock_keep_irqs_off();
        MockArch::restore_irqs(saved);
        assert!(!lockdep::can_drain_console_now::<MockArch>());
        assert!(lock.try_lock().is_none());
        owner.assert_spin_state(0, 0, false);
        contender.select();
        assert!(lock.try_lock().is_none());
        contender.assert_spin_state(0, 0, true);
        owner.select();
        drop(guard);
        let guard = lock.try_lock().unwrap();
        assert_eq!(*guard, 42);
        assert!(!lockdep::can_drain_console_now::<MockArch>());
        owner.assert_spin_state(0, 0, false);
        drop(guard);
        assert!(lockdep::can_drain_console_now::<MockArch>());
        owner.assert_spin_state(0, 0, true);
    }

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
        let legacy = IrqSpinLock::<_, MockArch>::new(());
        let held = legacy.lock();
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

    #[test]
    fn one_rule_for_asking_and_acquiring_a_mutex() {
        let [cpu] = test_cpus!(1);
        let storage = Mutex::<{ rank::KMUTEX_STORAGE }>::new(0);
        let refusal = || lockdep::mutex_refusal::<MockArch>(rank::KMUTEX_STORAGE);
        // A legacy IRQ spinlock refuses a blocking mutex for the real acquisition too.
        let legacy = IrqSpinLock::<(), MockArch>::new(());
        let held = legacy.lock();
        assert_eq!(refusal(), Some(lockdep::MutexRefusal::UnderLegacySpinlock { depth: 1 }));
        assert!(!lockdep::can_acquire_mutex_now::<MockArch>(rank::KMUTEX_STORAGE));
        assert_panics("legacy IRQ spinlock", || drop(storage.lock()));
        assert_panics("legacy IRQ spinlock", || drop(storage.try_lock()));
        assert_panics("legacy IRQ spinlock", || check_mutex_acquire::<MockArch>(rank::KMUTEX_STORAGE));
        drop(held);
        // The parked-thread release path leaves no legacy depth behind either.
        let saved = legacy.lock().unlock_keep_irqs_off();
        MockArch::restore_irqs(saved);
        assert_eq!(refusal(), None);

        // Strictly descending: a lower rank inside, never a higher or the same one.
        let outer = storage.lock();
        assert_eq!(storage.owner(), None, "a backend that names no thread leaves the owner unknown");
        let dma = Mutex::<{ rank::KMUTEX_DMA }>::new(0);
        drop(dma.lock());
        let bit = 1 << (rank::KMUTEX_STORAGE - rank::KMUTEX_MIN);
        assert_eq!(lockdep::mutex_refusal::<MockArch>(rank::KMUTEX_HW_BUS), Some(lockdep::MutexRefusal::RankOrder { held: bit }));
        assert_eq!(refusal(), Some(lockdep::MutexRefusal::RankOrder { held: bit }));
        let bus = Mutex::<{ rank::KMUTEX_HW_BUS }>::new(0);
        assert_panics("lock-rank violation", || drop(bus.lock()));
        assert_panics("lock-rank violation", || drop(storage.try_lock()));
        drop(outer);
        assert_eq!(lockdep::mutex_refusal::<MockArch>(99), Some(lockdep::MutexRefusal::InvalidRank));
        cpu.assert_spin_state(0, 0, true);
    }

    #[test]
    fn kmutex_tracks_its_owner_and_cancels_waiters_cleanly() {
        let [cpu, other] = test_cpus!(2);
        static WAITS: [lockdep::LockWait; 3] = [const { lockdep::LockWait::new() }; 3];
        std::thread_local! {
            static THREAD: Cell<u64> = const { Cell::new(1) };
        }
        struct OwnerBackend;
        impl KMutexBackend for OwnerBackend {
            type Arch = MockArch;
            fn wait(_: &AtomicU32, _: u32) { thread::yield_now(); }
            fn wake_one(_: &AtomicU32) {}
            fn current_thread() -> u64 { THREAD.get() }
            fn note_wait_begin(rank: u8, owner: u64) { WAITS[THREAD.get() as usize].begin(rank, owner, 77) }
            fn note_wait_end(_: u8) { WAITS[THREAD.get() as usize].end() }
        }
        let lock = KMutex::<u32, OwnerBackend, { rank::KMUTEX_STORAGE }>::new(0);
        let held = lock.lock();
        assert_eq!(lock.owner(), Some(1));
        let cancel = AtomicBool::new(false);
        thread::scope(|s| {
            let waiter = s.spawn(|| {
                other.select();
                THREAD.set(2);
                let got = lock.lock_cancellable(|| cancel.load(Ordering::Acquire)).is_some();
                (got, other.state.held_mutex_mask.load(Ordering::Relaxed))
            });
            super::tests::wait_for(|| WAITS[2].observe().is_some());
            // The watchdog sees who waits on what, and who holds it, without taking the mutex.
            assert_eq!(WAITS[2].observe(), Some(lockdep::MutexWait { rank: rank::KMUTEX_STORAGE, owner: Some(1), since_ticks: 77 }));
            cancel.store(true, Ordering::Release);
            assert_eq!(waiter.join().unwrap(), (false, 0), "cancelled: no guard, no rank recorded");
        });
        assert_eq!((WAITS[2].observe(), lock.owner()), (None, Some(1)), "the cancelled wait is withdrawn");
        drop(held);
        assert_eq!(lock.owner(), None);
        // Nothing of the cancelled waiter remains: the next acquisitions proceed normally.
        drop(lock.try_lock().unwrap());
        let held = lock.lock();
        thread::scope(|s| {
            let waiter = s.spawn(|| {
                other.select();
                THREAD.set(2);
                let guard = lock.lock();
                (lock.owner(), *guard)
            });
            super::tests::wait_for(|| WAITS[2].observe().is_some());
            drop(held);
            assert_eq!(waiter.join().unwrap(), (Some(2), 0));
        });
        assert_eq!((WAITS[2].observe(), lock.owner()), (None, None));
        cpu.assert_spin_state(0, 0, true);
        other.assert_spin_state(0, 0, true);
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
                assert_eq!(waiter.state.observe().waiting_spin, None, "owning now, not waiting");
                assert_eq!(*next, 19);
                *next += 1;
                drop(next);
                waiter.assert_spin_state(0, 0, true);
            });
            super::tests::wait_for(|| waiter.spins.load(Ordering::Relaxed) != 0);
            // Another CPU sees the waiter's rank as awaited, not owned.
            let seen = waiter.state.observe();
            assert_eq!((seen.held_spin_mask, seen.waiting_spin.map(|(rank, _)| rank)), (0, Some(25)));
            assert_eq!(cpu.state.observe().held_spin_mask, 1 << 25);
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
