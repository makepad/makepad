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
    pub const THREAD_TBL: u8 = 35;
    pub const IRQ_DEV: u8 = 40;
    pub const USB_REG: u8 = 45;
    pub const USB_REG_OUTER: u8 = 46;

    pub const KMUTEX_MIN: u8 = 100;
    pub const KMUTEX_CONSOLE: u8 = 105;
    pub const KMUTEX_DMA: u8 = 110;
    pub const KMUTEX_BLK_DEV: u8 = 115;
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
    /// Nesting of IRQ, FIQ and exception handlers on this CPU.
    pub irq_depth: AtomicU32,
}

impl LockCheckState {
    pub const fn new() -> Self {
        Self {
            held_spin_mask: AtomicU64::new(0),
            held_mutex_mask: AtomicU64::new(0),
            saved_irqs: AtomicUsize::new(0),
            no_alloc_depth: AtomicU32::new(0),
            irq_depth: AtomicU32::new(0),
        }
    }

    /// Reinitializes a quiescent CPU's validator.
    pub fn reset(&self) {
        self.held_spin_mask.store(0, Ordering::Relaxed);
        self.held_mutex_mask.store(0, Ordering::Relaxed);
        self.saved_irqs.store(0, Ordering::Relaxed);
        self.no_alloc_depth.store(0, Ordering::Relaxed);
        self.irq_depth.store(0, Ordering::Relaxed);
    }

    /// Exchanges the CPU-local mirror of the running thread's held mutexes at a
    /// context switch. The caller must have local IRQs disabled.
    #[inline(always)]
    pub fn swap_mutex_mask(&self, next: u64) -> u64 {
        let prev = self.held_mutex_mask.load(Ordering::Relaxed);
        self.held_mutex_mask.store(next, Ordering::Relaxed);
        prev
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

#[inline(always)]
pub fn can_acquire_mutex_now<A: Arch>(mutex_rank: u8) -> bool {
    let Some(index) = mutex_rank.checked_sub(rank::KMUTEX_MIN).filter(|&i| i < 64) else { return false };
    let saved = A::disable_irqs();
    let ok = !A::in_rt_mode() && A::lock_state().is_none_or(|st| {
        st.held_spin_mask.load(Ordering::Relaxed) == 0
            && st.irq_depth.load(Ordering::Relaxed) == 0
            && st.held_mutex_mask.load(Ordering::Relaxed) & (u64::MAX >> (63 - index)) == 0
    });
    A::restore_irqs(saved);
    ok
}

#[inline(always)]
pub fn can_drain_console_now<A: Arch>() -> bool {
    let saved = A::disable_irqs();
    let ok = !A::in_rt_mode() && A::lock_state().is_none_or(|st| {
        st.held_spin_mask.load(Ordering::Relaxed) == 0 && st.irq_depth.load(Ordering::Relaxed) == 0
    });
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
    if A::in_rt_mode() {
        A::restore_irqs(saved);
        panic_rt_mutex(rank);
    }
    if let Some(st) = A::lock_state() {
        let spin = st.held_spin_mask.load(Ordering::Relaxed);
        if spin != 0 {
            A::restore_irqs(saved);
            panic_mutex_under_spinlock(rank, spin);
        }
        let depth = st.irq_depth.load(Ordering::Relaxed);
        if depth != 0 {
            A::restore_irqs(saved);
            panic_mutex_under_irq(rank, depth);
        }
        let held = st.held_mutex_mask.load(Ordering::Relaxed);
        if held & (u64::MAX >> (63 - index)) != 0 {
            A::restore_irqs(saved);
            panic_mutex_rank(rank, held);
        }
        if commit {
            st.held_mutex_mask.store(held | (1u64 << index), Ordering::Relaxed);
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
        state.irq_depth.store(1, Ordering::Relaxed);
        state.reset();
        assert_eq!(state.held_spin_mask.load(Ordering::Relaxed), 0);
        assert_eq!(state.held_mutex_mask.load(Ordering::Relaxed), 0);
        assert_eq!(state.saved_irqs.load(Ordering::Relaxed), 0);
        assert_eq!(state.no_alloc_depth.load(Ordering::Relaxed), 0);
        assert_eq!(state.irq_depth.load(Ordering::Relaxed), 0);
    }
}
