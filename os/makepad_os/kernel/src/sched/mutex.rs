//! A sleeping mutex on the futex: for kernel state that is held across device I/O (the block
//! device, the store). A waiter sleeps instead of spinning, so the holder may itself sleep.
//!
//! Never taken from an interrupt handler, and never on a core in RT mode (the futex traps
//! that).

use super::futex::{futex_wait, futex_wake};
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU32, Ordering};

const FREE: u32 = 0;
const HELD: u32 = 1;
const CONTENDED: u32 = 2; // held, and somebody may be asleep on it

pub struct KMutex<T> {
    state: AtomicU32,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for KMutex<T> {}
unsafe impl<T: Send> Send for KMutex<T> {}

pub struct KMutexGuard<'a, T> {
    lock: &'a KMutex<T>,
}

impl<T> KMutex<T> {
    pub const fn new(value: T) -> Self {
        Self { state: AtomicU32::new(FREE), data: UnsafeCell::new(value) }
    }

    /// Cost: one compare-and-swap when free; a contended lock costs a sleep and a wake-up.
    pub fn lock(&self) -> KMutexGuard<'_, T> {
        if self.state.compare_exchange(FREE, HELD, Ordering::Acquire, Ordering::Relaxed).is_err() {
            // Mark it contended on the way in, so the holder knows to wake someone.
            while self.state.swap(CONTENDED, Ordering::Acquire) != FREE {
                futex_wait(&self.state, CONTENDED, None);
            }
        }
        KMutexGuard { lock: self }
    }
}

impl<T> Deref for KMutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for KMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for KMutexGuard<'_, T> {
    fn drop(&mut self) {
        if self.lock.state.swap(FREE, Ordering::Release) == CONTENDED {
            futex_wake(&self.lock.state, 1);
        }
    }
}
