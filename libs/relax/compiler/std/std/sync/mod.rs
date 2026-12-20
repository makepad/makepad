//! std::sync: locks, once-cells, channels, plus re-exports of Arc and the atomics.

mod barrier;
#[cfg(not(any(relax_standalone, relax_web)))]
pub(crate) mod held_lock;
// Lock guards need no acquisition token outside the loader's TLS registry (std::relax reads
// it; the web layer has neither).
#[cfg(any(relax_standalone, relax_web))]
mod held_lock {
    pub(crate) struct HeldLock;
    impl HeldLock {
        pub(crate) fn new() -> Self { Self }
    }
}
pub mod mpsc;
mod mpmc;
mod mutex;
mod once;
mod poison;
#[cfg(not(all(target_family = "wasm", not(target_feature = "atomics"))))]
pub(crate) mod raw;
#[cfg(all(target_family = "wasm", not(target_feature = "atomics")))]
#[path = "no_threads.rs"]
pub(crate) mod raw;
mod reentrant_lock;
mod rwlock;

pub use alloc::sync::{Arc, Weak};
pub use core::sync::atomic;

pub use self::barrier::{Barrier, BarrierWaitResult};
pub use self::mutex::{Condvar, Mutex, MutexGuard, WaitTimeoutResult};
pub use self::once::{LazyLock, Once, OnceLock, OnceState, ONCE_INIT};
pub use self::poison::{LockResult, PoisonError, TryLockError, TryLockResult};
pub use self::reentrant_lock::{ReentrantLock, ReentrantLockGuard};
pub use self::rwlock::{RwLock, RwLockReadGuard, RwLockWriteGuard};
