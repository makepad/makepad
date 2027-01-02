#![forbid(unsafe_code)]
//! Allocation-free lock validation. Each CPU writes its own state with local IRQs masked.

use crate::hal::Arch;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

pub const LOCK_FLAG_NONE: u8 = 0;
pub const LOCK_FLAG_NO_ALLOC: u8 = 1 << 0;
pub const LOCK_FLAG_RT_SAFE: u8 = 1 << 1;
pub const LOCK_FLAG_ALL_MASK: u8 = LOCK_FLAG_NO_ALLOC | LOCK_FLAG_RT_SAFE;

/// Locks nest in strictly descending order. Mutex ranks occupy a separate 64-bit mask.
pub mod rank {
    pub const WAITFREE: u8 = 0;
    pub const UART_HW: u8 = 2;
    pub const BUDDY: u8 = 5;
    pub const SLAB_POOL: u8 = 8;
    pub const SHOOTDOWN: u8 = 12;
    pub const MMU: u8 = 15;
    pub const VMM: u8 = 20;
    pub const ARENAS: u8 = 22;
    pub const RUNQ: u8 = 25;
    pub const TIMERQ: u8 = 28;
    pub const FUTEX: u8 = 30;
    pub const JIT_THREAD_NAME: u8 = 33;
    pub const RT_MANAGER: u8 = 34;
    pub const THREAD_TBL: u8 = 35;
    pub const IRQ_DEV: u8 = 40;
    pub const USB_REG: u8 = 45;
    pub const USB_REG_OUTER: u8 = 46;

    pub const KMUTEX_MIN: u8 = 100;
    pub const KMUTEX_CONSOLE: u8 = 105;
    pub const KMUTEX_DMA: u8 = 110;
    pub const KMUTEX_BLK_DEV: u8 = 115;
    // RK3399 can issue USB mass-storage requests while holding STORE.
    pub const KMUTEX_USB: u8 = 118;
    pub const KMUTEX_STORAGE: u8 = 120;
    pub const KMUTEX_HW_BUS: u8 = 130;
    pub const KMUTEX_LIFECYCLE: u8 = 140;
    pub const KMUTEX_MAX: u8 = 163;
}

#[repr(align(64))]
pub struct LockCheckState {
    /// Bit r is set from the start of waiting for spinlock rank r until release.
    pub held_spin_mask: AtomicU64,
    /// Bit m belongs to the running thread's mutex of rank 100 + m. Before enabling
    /// mutex validation on SMP, P1.2's schedule() must save and restore Thread::held_mutex_mask
    /// across switch_context() via swap_mutex_mask(), with local IRQs disabled.
    pub held_mutex_mask: AtomicU64,
    /// The outermost IRQ token. Meaningful only while held_spin_mask is nonzero.
    pub saved_irqs: AtomicUsize,
    /// Number of tracked NO_ALLOC spinlocks on this CPU.
    pub no_alloc_depth: AtomicU32,
    /// Unranked IRQ locks also defer console work, including during early boot.
    pub legacy_spin_depth: AtomicU32,
    /// Nesting of IRQ, FIQ and exception handlers on this CPU.
    pub irq_depth: AtomicU32,
    /// Rank + 1 of the ranked spinlock this CPU is waiting for, 0 when none. Its bit is
    /// already in `held_spin_mask`: this tells waiting for a rank from owning it.
    pub waiting_spin_rank: AtomicU32,
    /// `Arch::read_timestamp_ticks` when that wait began.
    pub wait_start_ticks: AtomicU64,
}

impl LockCheckState {
    pub const fn new() -> Self {
        Self {
            held_spin_mask: AtomicU64::new(0),
            held_mutex_mask: AtomicU64::new(0),
            saved_irqs: AtomicUsize::new(0),
            no_alloc_depth: AtomicU32::new(0),
            legacy_spin_depth: AtomicU32::new(0),
            irq_depth: AtomicU32::new(0),
            waiting_spin_rank: AtomicU32::new(0),
            wait_start_ticks: AtomicU64::new(0),
        }
    }

    /// Reinitializes a quiescent CPU's validator.
    pub fn reset(&self) {
        self.held_spin_mask.store(0, Ordering::Relaxed);
        self.held_mutex_mask.store(0, Ordering::Relaxed);
        self.saved_irqs.store(0, Ordering::Relaxed);
        self.no_alloc_depth.store(0, Ordering::Relaxed);
        self.legacy_spin_depth.store(0, Ordering::Relaxed);
        self.irq_depth.store(0, Ordering::Relaxed);
        self.waiting_spin_rank.store(0, Ordering::Relaxed);
        self.wait_start_ticks.store(0, Ordering::Relaxed);
    }

    /// With local IRQs masked, a thread can leave this CPU only outside
    /// traps and spin guards. Sleepable mutex ownership moves with it.
    #[inline]
    pub fn outside_irq_and_spinlocks(&self) -> bool {
        self.held_spin_mask.load(Ordering::Relaxed) == 0
            && self.legacy_spin_depth.load(Ordering::Relaxed) == 0
            && self.irq_depth.load(Ordering::Relaxed) == 0
    }

    /// Exchanges the CPU-local mirror of the running thread's held mutexes at a
    /// context switch. The caller must have local IRQs disabled.
    #[inline(always)]
    pub fn swap_mutex_mask(&self, next: u64) -> u64 {
        let prev = self.held_mutex_mask.load(Ordering::Relaxed);
        self.held_mutex_mask.store(next, Ordering::Relaxed);
        prev
    }

    /// Marks a contended wait for `rank` with local IRQs disabled. Returns the wait it nests
    /// inside (a spin-wait hook can contend for a lower rank) for [`Self::end_spin_wait`].
    #[inline]
    pub fn begin_spin_wait(&self, rank: u8, now_ticks: u64) -> (u32, u64) {
        let outer = (self.waiting_spin_rank.load(Ordering::Relaxed), self.wait_start_ticks.load(Ordering::Relaxed));
        self.wait_start_ticks.store(now_ticks, Ordering::Relaxed);
        self.waiting_spin_rank.store(u32::from(rank) + 1, Ordering::Relaxed);
        outer
    }

    #[inline]
    pub fn end_spin_wait(&self, (rank, since): (u32, u64)) {
        self.waiting_spin_rank.store(rank, Ordering::Relaxed);
        self.wait_start_ticks.store(since, Ordering::Relaxed);
    }

    /// A bounded, lock-free look at this CPU's lock state, for a watchdog on any CPU. Fields
    /// may come from either side of a concurrent change.
    pub fn observe(&self) -> CpuLockObservation {
        let waiting = match self.waiting_spin_rank.load(Ordering::Relaxed) {
            0 => None,
            rank => Some(((rank - 1) as u8, self.wait_start_ticks.load(Ordering::Relaxed))),
        };
        let waiting_bit = waiting.map_or(0, |(rank, _)| 1u64.checked_shl(u32::from(rank)).unwrap_or(0));
        CpuLockObservation {
            held_spin_mask: self.held_spin_mask.load(Ordering::Relaxed) & !waiting_bit,
            held_mutex_mask: self.held_mutex_mask.load(Ordering::Relaxed),
            waiting_spin: waiting,
            legacy_spin_depth: self.legacy_spin_depth.load(Ordering::Relaxed),
            irq_depth: self.irq_depth.load(Ordering::Relaxed),
        }
    }
}

/// What a CPU holds and waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuLockObservation {
    /// Ranked spinlocks owned, not counting the one being waited for.
    pub held_spin_mask: u64,
    /// The running thread's mutex ranks, as bits above `KMUTEX_MIN`.
    pub held_mutex_mask: u64,
    /// The ranked spinlock being spun for, and the timestamp the wait began.
    pub waiting_spin: Option<(u8, u64)>,
    pub legacy_spin_depth: u32,
    pub irq_depth: u32,
}

/// One thread's blocking mutex wait, published by that thread and read by a watchdog without
/// taking the awaited mutex. A kernel keeps one per thread for its `KMutexBackend` hooks.
#[repr(C)]
pub struct LockWait {
    // Rank + 1 while waiting, 0 otherwise. Published last, cleared first.
    awaited: AtomicU32,
    owner: AtomicU64,
    since_ticks: AtomicU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MutexWait {
    pub rank: u8,
    /// The owning thread when the wait began, if known.
    pub owner: Option<u64>,
    pub since_ticks: u64,
}

impl LockWait {
    pub const fn new() -> Self {
        Self { awaited: AtomicU32::new(0), owner: AtomicU64::new(0), since_ticks: AtomicU64::new(0) }
    }

    pub fn begin(&self, rank: u8, owner: u64, now_ticks: u64) {
        self.owner.store(owner, Ordering::Relaxed);
        self.since_ticks.store(now_ticks, Ordering::Relaxed);
        self.awaited.store(u32::from(rank) + 1, Ordering::Release);
    }

    /// The wait ended: acquired or cancelled.
    pub fn end(&self) {
        self.awaited.store(0, Ordering::Release);
    }

    pub fn observe(&self) -> Option<MutexWait> {
        let awaited = self.awaited.load(Ordering::Acquire);
        let rank = u8::try_from(awaited.checked_sub(1)?).ok()?;
        let wait = MutexWait {
            rank,
            owner: Some(self.owner.load(Ordering::Relaxed)).filter(|&owner| owner != 0),
            since_ticks: self.since_ticks.load(Ordering::Relaxed),
        };
        core::sync::atomic::fence(Ordering::Acquire);
        (self.awaited.load(Ordering::Relaxed) == awaited).then_some(wait)
    }
}

impl Default for LockWait {
    fn default() -> Self {
        Self::new()
    }
}

impl Default for LockCheckState {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpinExit {
    /// Final release, or the guard's own saved token on an untracked CPU.
    RestoreIrqs(usize),
    /// Another ranked guard still owns the interrupt mask.
    KeepIrqsOff { remaining_mask: u64 },
}

#[cold]
#[inline(never)]
pub(crate) fn panic_rt_spinlock(rank: u8) -> ! {
    panic!("Hard-RT violation: acquired non-RT-safe spinlock rank {}", rank)
}

#[cold]
#[inline(never)]
fn panic_rt_mutex(rank: u8) -> ! {
    panic!("Hard-RT violation: acquired KMutex rank {}", rank)
}

#[cold]
#[inline(never)]
pub(crate) fn panic_spin_rank(rank: u8, held: u64) -> ! {
    panic!("lock-rank violation: acquiring rank {} while held_mask={:#018x}", rank, held)
}

#[cold]
#[inline(never)]
fn panic_alloc_under_no_alloc(depth: u32, held: u64) -> ! {
    panic!("alloc under NO_ALLOC spinlock: no_alloc_depth={} held_spin_mask={:#018x}", depth, held)
}

#[cold]
#[inline(never)]
fn panic_mutex_under_spinlock(rank: u8, held: u64) -> ! {
    panic!("lockdep violation: acquiring KMutex rank {} while holding spinlock mask={:#018x}", rank, held)
}

#[cold]
#[inline(never)]
fn panic_mutex_under_legacy_spinlock(rank: u8, depth: u32) -> ! {
    panic!("lockdep violation: acquiring KMutex rank {} while holding a legacy IRQ spinlock (legacy_spin_depth={})", rank, depth)
}

#[cold]
#[inline(never)]
fn panic_mutex_under_irq(rank: u8, depth: u32) -> ! {
    panic!("lockdep violation: acquiring KMutex rank {} inside IRQ/trap (irq_depth={})", rank, depth)
}

#[cold]
#[inline(never)]
fn panic_mutex_rank(rank: u8, held: u64) -> ! {
    panic!("lock-rank violation: acquiring KMutex rank {} while held_mutex_mask={:#018x}", rank, held)
}

#[cold]
#[inline(never)]
fn panic_invalid_spin_rank(rank: u8) -> ! {
    panic!("lockdep violation: invalid spinlock rank {}", rank)
}

#[cold]
#[inline(never)]
fn panic_invalid_mutex_rank(rank: u8) -> ! {
    panic!("lockdep violation: invalid KMutex rank {}", rank)
}

#[cold]
#[inline(never)]
fn panic_spin_not_held(rank: u8, held: u64) -> ! {
    panic!("lockdep violation: releasing unheld spinlock rank {} with held_mask={:#018x}", rank, held)
}

#[cold]
#[inline(never)]
fn panic_mutex_not_held(rank: u8, held: u64) -> ! {
    panic!("lockdep violation: releasing unheld KMutex rank {} with held_mutex_mask={:#018x}", rank, held)
}

#[cold]
#[inline(never)]
fn panic_no_alloc_overflow() -> ! {
    panic!("lockdep violation: no_alloc_depth overflow")
}

#[cold]
#[inline(never)]
fn panic_no_alloc_underflow() -> ! {
    panic!("lockdep violation: no_alloc_depth underflow")
}

#[cold]
#[inline(never)]
fn panic_irq_depth_overflow() -> ! {
    panic!("lockdep violation: irq_depth overflow")
}

#[cold]
#[inline(never)]
fn panic_irq_depth_underflow() -> ! {
    panic!("lockdep violation: irq_depth underflow")
}

#[cold]
#[inline(never)]
fn panic_irq_depth_cpu_mismatch() -> ! {
    panic!("lockdep violation: IRQ depth guard dropped on a different CPU")
}

#[cold]
#[inline(never)]
pub fn panic_unlock_keep_irqs_off_nested(rank: u8, remaining_mask: u64) -> ! {
    panic!(
        "lockdep violation: unlock_keep_irqs_off on rank {} while spinlocks still held (remaining_mask={:#018x})",
        rank, remaining_mask
    )
}

/// Checks acquisition order. Local IRQs must already be disabled.
#[inline(always)]
pub fn check_spin_acquire<A: Arch>(rank: u8) -> Result<Option<&'static LockCheckState>, u64> {
    if rank >= 64 {
        panic_invalid_spin_rank(rank);
    }
    let state = A::lock_state();
    if let Some(st) = state {
        let held = st.held_spin_mask.load(Ordering::Relaxed);
        if held & (u64::MAX >> (63 - rank)) != 0 {
            return Err(held);
        }
    }
    Ok(state)
}

/// Records a checked acquisition on the current CPU with local IRQs disabled.
#[inline(always)]
pub fn commit_spin_acquire(st: &LockCheckState, rank: u8, flags: u8, saved: usize) {
    if rank >= 64 {
        panic_invalid_spin_rank(rank);
    }
    let next_depth = if flags & LOCK_FLAG_NO_ALLOC != 0 {
        match st.no_alloc_depth.load(Ordering::Relaxed).checked_add(1) {
            Some(next) => Some(next),
            None => panic_no_alloc_overflow(),
        }
    } else {
        None
    };
    let held = st.held_spin_mask.load(Ordering::Relaxed);
    if held == 0 {
        st.saved_irqs.store(saved, Ordering::Relaxed);
    }
    st.held_spin_mask.store(held | (1u64 << rank), Ordering::Relaxed);
    if let Some(next) = next_depth {
        st.no_alloc_depth.store(next, Ordering::Relaxed);
    }
}

/// Releases this rank with local IRQs disabled. Only the last release owns IRQ restoration.
#[inline(always)]
pub fn exit_spin<A: Arch>(rank: u8, flags: u8, fallback_saved: usize) -> SpinExit {
    if rank >= 64 {
        panic_invalid_spin_rank(rank);
    }
    let Some(st) = A::lock_state() else {
        return SpinExit::RestoreIrqs(fallback_saved);
    };
    let held = st.held_spin_mask.load(Ordering::Relaxed);
    let bit = 1u64 << rank;
    if held & bit == 0 {
        panic_spin_not_held(rank, held);
    }
    let next_depth = if flags & LOCK_FLAG_NO_ALLOC != 0 {
        match st.no_alloc_depth.load(Ordering::Relaxed).checked_sub(1) {
            Some(next) => Some(next),
            None => panic_no_alloc_underflow(),
        }
    } else {
        None
    };
    let next_held = held & !bit;
    if let Some(next) = next_depth {
        st.no_alloc_depth.store(next, Ordering::Relaxed);
    }
    st.held_spin_mask.store(next_held, Ordering::Relaxed);
    if next_held == 0 {
        SpinExit::RestoreIrqs(st.saved_irqs.load(Ordering::Relaxed))
    } else {
        SpinExit::KeepIrqsOff { remaining_mask: next_held }
    }
}

/// Why a mutex acquisition is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutexRefusal {
    InvalidRank,
    HardRt,
    UnderSpinlock { held: u64 },
    UnderLegacySpinlock { depth: u32 },
    InIrq { depth: u32 },
    /// A mutex of this rank or lower is already held.
    RankOrder { held: u64 },
}

/// The one rule every mutex acquisition answers to, whether it asks first or acquires.
/// Local IRQs must be disabled.
#[inline(always)]
fn mutex_rule<A: Arch>(index: u8) -> Result<Option<&'static LockCheckState>, MutexRefusal> {
    if A::in_rt_mode() {
        return Err(MutexRefusal::HardRt);
    }
    let Some(st) = A::lock_state() else { return Ok(None) };
    let held = st.held_spin_mask.load(Ordering::Relaxed);
    if held != 0 {
        return Err(MutexRefusal::UnderSpinlock { held });
    }
    let depth = st.legacy_spin_depth.load(Ordering::Relaxed);
    if depth != 0 {
        return Err(MutexRefusal::UnderLegacySpinlock { depth });
    }
    let depth = st.irq_depth.load(Ordering::Relaxed);
    if depth != 0 {
        return Err(MutexRefusal::InIrq { depth });
    }
    let held = st.held_mutex_mask.load(Ordering::Relaxed);
    if held & (u64::MAX >> (63 - index)) != 0 {
        return Err(MutexRefusal::RankOrder { held });
    }
    Ok(Some(st))
}

/// What would refuse a mutex of `mutex_rank` on this CPU now, if anything.
#[inline(always)]
pub fn mutex_refusal<A: Arch>(mutex_rank: u8) -> Option<MutexRefusal> {
    let Some(index) = mutex_rank.checked_sub(rank::KMUTEX_MIN).filter(|&i| i < 64) else {
        return Some(MutexRefusal::InvalidRank);
    };
    let saved = A::disable_irqs();
    let refusal = mutex_rule::<A>(index).err();
    A::restore_irqs(saved);
    refusal
}

#[inline(always)]
pub fn can_acquire_mutex_now<A: Arch>(mutex_rank: u8) -> bool {
    mutex_refusal::<A>(mutex_rank).is_none()
}

#[inline(always)]
pub fn can_drain_console_now<A: Arch>() -> bool {
    let saved = A::disable_irqs();
    let ok = !A::in_rt_mode() && A::lock_state().is_none_or(LockCheckState::outside_irq_and_spinlocks);
    A::restore_irqs(saved);
    ok
}

#[inline(always)]
pub fn assert_alloc_allowed<A: Arch>() {
    if A::lock_state().is_none() {
        return;
    }
    let saved = A::disable_irqs();
    let violation = A::lock_state().and_then(|st| {
        let depth = st.no_alloc_depth.load(Ordering::Relaxed);
        (depth != 0).then(|| (depth, st.held_spin_mask.load(Ordering::Relaxed)))
    });
    A::restore_irqs(saved);
    if let Some((depth, held)) = violation {
        panic_alloc_under_no_alloc(depth, held);
    }
}

#[inline(always)]
fn mutex_index(rank: u8) -> u8 {
    if !(rank::KMUTEX_MIN..=rank::KMUTEX_MAX).contains(&rank) {
        panic_invalid_mutex_rank(rank);
    }
    rank - rank::KMUTEX_MIN
}

#[inline]
fn validate_mutex<A: Arch>(rank: u8, commit: bool) {
    let index = mutex_index(rank);
    let saved = A::disable_irqs();
    match mutex_rule::<A>(index) {
        Ok(Some(st)) if commit => {
            let held = st.held_mutex_mask.load(Ordering::Relaxed);
            st.held_mutex_mask.store(held | (1u64 << index), Ordering::Relaxed);
        }
        Ok(_) => {}
        Err(refusal) => {
            A::restore_irqs(saved);
            match refusal {
                MutexRefusal::HardRt => panic_rt_mutex(rank),
                MutexRefusal::UnderSpinlock { held } => panic_mutex_under_spinlock(rank, held),
                MutexRefusal::UnderLegacySpinlock { depth } => panic_mutex_under_legacy_spinlock(rank, depth),
                MutexRefusal::InIrq { depth } => panic_mutex_under_irq(rank, depth),
                MutexRefusal::RankOrder { held } => panic_mutex_rank(rank, held),
                MutexRefusal::InvalidRank => panic_invalid_mutex_rank(rank),
            }
        }
    }
    A::restore_irqs(saved);
}

/// Checks before a potentially blocking acquisition or try-lock, without recording ownership.
#[inline]
pub fn check_mutex_acquire<A: Arch>(rank: u8) {
    validate_mutex::<A>(rank, false)
}

/// Rechecks on the running CPU and records a successful mutex acquisition.
#[inline]
pub fn enter_mutex<A: Arch>(rank: u8) {
    validate_mutex::<A>(rank, true)
}

#[inline]
pub fn exit_mutex<A: Arch>(rank: u8) {
    let bit = 1u64 << mutex_index(rank);
    let saved = A::disable_irqs();
    if let Some(st) = A::lock_state() {
        let held = st.held_mutex_mask.load(Ordering::Relaxed);
        if held & bit == 0 {
            A::restore_irqs(saved);
            panic_mutex_not_held(rank, held);
        }
        st.held_mutex_mask.store(held & !bit, Ordering::Relaxed);
    }
    A::restore_irqs(saved);
}

/// Thread-owned. After migration, release uses the current CPU's restored thread mask.
pub struct KMutexLockdepGuard<A: Arch> {
    rank: u8,
    _arch: PhantomData<fn() -> A>,
    _not_send: PhantomData<*const ()>,
}

impl<A: Arch> KMutexLockdepGuard<A> {
    pub fn enter(rank: u8) -> Self {
        enter_mutex::<A>(rank);
        Self { rank, _arch: PhantomData, _not_send: PhantomData }
    }
}

impl<A: Arch> Drop for KMutexLockdepGuard<A> {
    fn drop(&mut self) {
        exit_mutex::<A>(self.rank);
    }
}

/// Tracks an IRQ, FIQ or exception handler with local IRQs disabled. Drop before
/// enabling interrupts or scheduling. This guard must never cross switch_context().
pub struct IrqDepthGuard<A: Arch> {
    state: Option<&'static LockCheckState>,
    _arch: PhantomData<fn() -> A>,
    _not_send: PhantomData<*const ()>,
}

impl<A: Arch> IrqDepthGuard<A> {
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "Arch hooks mask and restore interrupts and find the CPU lock state: CPU instructions and a per-CPU load"))]
    pub fn enter() -> Self {
        let state = A::lock_state();
        if let Some(st) = state {
            let depth = st.irq_depth.load(Ordering::Relaxed);
            match depth.checked_add(1) {
                Some(next) => st.irq_depth.store(next, Ordering::Relaxed),
                None => panic_irq_depth_overflow(),
            }
        }
        Self { state, _arch: PhantomData, _not_send: PhantomData }
    }
}

impl<A: Arch> Drop for IrqDepthGuard<A> {
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "Arch hooks mask and restore interrupts and find the CPU lock state: CPU instructions and a per-CPU load"))]
    fn drop(&mut self) {
        if let Some(st) = self.state {
            if let Some(cur) = A::lock_state() {
                if !core::ptr::eq(st, cur) {
                    panic_irq_depth_cpu_mismatch();
                }
            }
            let depth = st.irq_depth.load(Ordering::Relaxed);
            match depth.checked_sub(1) {
                Some(next) => st.irq_depth.store(next, Ordering::Relaxed),
                None => panic_irq_depth_underflow(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lock_check_state_cacheline_aligned() {
        assert_eq!(core::mem::align_of::<LockCheckState>(), 64);
        assert_eq!(core::mem::size_of::<LockCheckState>(), 64);
        let state = LockCheckState::new();
        state.held_spin_mask.store(1, Ordering::Relaxed);
        state.held_mutex_mask.store(1, Ordering::Relaxed);
        state.saved_irqs.store(1, Ordering::Relaxed);
        state.no_alloc_depth.store(1, Ordering::Relaxed);
        state.legacy_spin_depth.store(1, Ordering::Relaxed);
        state.irq_depth.store(1, Ordering::Relaxed);
        state.waiting_spin_rank.store(1, Ordering::Relaxed);
        state.wait_start_ticks.store(1, Ordering::Relaxed);
        state.reset();
        assert_eq!(state.held_spin_mask.load(Ordering::Relaxed), 0);
        assert_eq!(state.held_mutex_mask.load(Ordering::Relaxed), 0);
        assert_eq!(state.saved_irqs.load(Ordering::Relaxed), 0);
        assert_eq!(state.no_alloc_depth.load(Ordering::Relaxed), 0);
        assert_eq!(state.legacy_spin_depth.load(Ordering::Relaxed), 0);
        assert_eq!(state.irq_depth.load(Ordering::Relaxed), 0);
        assert_eq!(state.observe().waiting_spin, None);
        assert_eq!(state.wait_start_ticks.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn local_rescheduling_requires_thread_context_outside_spin_guards() {
        let state = LockCheckState::new();
        state.held_mutex_mask.store(1, Ordering::Relaxed);
        assert!(state.outside_irq_and_spinlocks());
        state.held_spin_mask.store(4, Ordering::Relaxed);
        assert!(!state.outside_irq_and_spinlocks());
        state.held_spin_mask.store(0, Ordering::Relaxed);
        for depth in [&state.legacy_spin_depth, &state.irq_depth] {
            depth.store(1, Ordering::Relaxed);
            assert!(!state.outside_irq_and_spinlocks());
            depth.store(0, Ordering::Relaxed);
        }
        assert!(state.outside_irq_and_spinlocks());
    }

    #[test]
    fn spin_wait_is_told_from_ownership_and_nests() {
        let state = LockCheckState::new();
        // Ranked acquisition commits the bit before spinning for its ticket.
        state.held_spin_mask.store(1 << 30 | 1 << 25, Ordering::Relaxed);
        let outer = state.begin_spin_wait(25, 1000);
        let seen = state.observe();
        assert_eq!((seen.held_spin_mask, seen.waiting_spin), (1 << 30, Some((25, 1000))));
        // A spin-wait hook that contends for a lower rank nests inside the outer wait.
        state.held_spin_mask.fetch_or(1 << 12, Ordering::Relaxed);
        let inner = state.begin_spin_wait(12, 1500);
        assert_eq!(state.observe().waiting_spin, Some((12, 1500)));
        state.end_spin_wait(inner);
        state.held_spin_mask.fetch_and(!(1 << 12), Ordering::Relaxed);
        assert_eq!(state.observe().waiting_spin, Some((25, 1000)));
        state.end_spin_wait(outer);
        assert_eq!(state.observe(), CpuLockObservation {
            held_spin_mask: 1 << 30 | 1 << 25, held_mutex_mask: 0, waiting_spin: None, legacy_spin_depth: 0, irq_depth: 0,
        });
    }

    #[test]
    fn lock_wait_publishes_and_clears_one_wait() {
        let wait = LockWait::new();
        assert_eq!(wait.observe(), None);
        wait.begin(rank::KMUTEX_STORAGE, 7, 99);
        assert_eq!(wait.observe(), Some(MutexWait { rank: rank::KMUTEX_STORAGE, owner: Some(7), since_ticks: 99 }));
        wait.end();
        assert_eq!(wait.observe(), None);
        wait.begin(rank::KMUTEX_DMA, 0, 5);
        assert_eq!(wait.observe().map(|w| w.owner), Some(None), "an unknown owner is not thread 0");
    }
}
