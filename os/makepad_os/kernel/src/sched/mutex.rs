//! Sleeping kernel mutexes use the scheduler's futex queues once a thread is running.
use super::futex::{futex_wait, futex_wake};
use crate::arch::x86_64::X64;
use core::sync::atomic::AtomicU32;
use makepad_os_core::{hal::Arch, sync::KMutexBackend};

pub struct X64MutexBackend;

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
}

pub type KMutex<T, const RANK: u8> = makepad_os_core::sync::KMutex<T, X64MutexBackend, RANK>;
pub type KMutexGuard<'a, T, const RANK: u8> = makepad_os_core::sync::KMutexGuard<'a, T, X64MutexBackend, RANK>;
