//! Spin locks for kernel and loader code.
//!
//! `TicketSpinLock` is fair (FIFO). `IrqSpinLock` also disables local interrupts through the
//! `Arch` it is given, so it is safe to take from interrupt handlers. Neither may be taken by a
//! core in RT mode on a path an OsJit core can hold: the kernel traps that through `RtModeHook`.

use crate::hal::Arch;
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
    use std::vec::Vec;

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
