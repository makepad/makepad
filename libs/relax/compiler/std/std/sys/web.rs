//! The web layer: rustc's std for wasm32-unknown-unknown / wasm64-unknown-unknown with
//! (sys/pal/wasm + pal/unsupported + the unsupported halves of fs, process, env, net,
//! pipe, stdio, time, thread; selected by `cfg(target_family = "wasm")`). A thread cannot be
//! started by std. With atomics, blocking uses `memory.atomic.wait32` / `notify`;
//! without atomics, sync and TLS select rustc's no_threads implementations. There is no
//! clock, no file system, no processes, no sockets; standard output is a sink. The sys API is
//! posix.rs's / windows.rs's (the `portable` module, re-exported as `sys::*`); thread-locals
//! are `#[thread_local]` statics (thread/local.rs), no runtime keys.

use alloc::string::String;
use core::ffi::c_char;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use core::time::Duration;

#[cfg(target_arch = "wasm32")]
use core::arch::wasm32 as wasm;
#[cfg(target_arch = "wasm64")]
use core::arch::wasm64 as wasm;

// ---- items generic std code reaches as sys::os::*

pub type clockid_t = u32;
pub const CLOCK_REALTIME: clockid_t = 0;
pub const CLOCK_INSTANT: clockid_t = 1;

/// rustc's sys/time/unsupported.rs: `Instant::now()` and `SystemTime::now()` panic.
pub fn now(_clock: clockid_t) -> super::time::Timespec {
    panic!("time not implemented on this platform")
}

/// rustc's sys/thread/wasm.rs sleep: an atomic wait on a private word that nothing notifies, so
/// only its timeout ends it.
#[cfg(not(target_feature = "atomics"))]
pub fn sleep(_dur: Duration) { panic!("can't sleep"); }

#[cfg(target_feature = "atomics")]
pub fn sleep(dur: Duration) {
    let mut nanos = dur.as_nanos();
    while nanos > 0 {
        let amt = core::cmp::min(i64::MAX as u128, nanos);
        let mut x = 0;
        let val = unsafe { wasm::memory_atomic_wait32(&mut x, 0, amt as i64) };
        debug_assert_eq!(val, 2);
        nanos -= amt;
    }
}

/// Waits while `*futex == expected` (rustc pal/wasm/atomics/futex.rs); false = timed out.
pub fn futex_wait(futex: &AtomicU32, expected: u32, timeout: Option<Duration>) -> bool {
    let timeout = timeout.and_then(|t| t.as_nanos().try_into().ok()).unwrap_or(-1);
    unsafe { wasm::memory_atomic_wait32(futex.as_ptr() as *mut i32, expected as i32, timeout) < 2 }
}

/// Wakes one thread blocked in `futex_wait`; true if there was one.
pub fn futex_wake(futex: &AtomicU32) -> bool {
    unsafe { wasm::memory_atomic_notify(futex.as_ptr() as *mut i32, 1) > 0 }
}

pub fn futex_wake_all(futex: &AtomicU32) {
    unsafe {
        wasm::memory_atomic_notify(futex.as_ptr() as *mut i32, i32::MAX as u32);
    }
}

/// rustc's `thread::current_os_id()` on wasm has no OS id: it falls back to the Rust thread id
/// (the first thread to ask is 1).
pub fn thread_os_id() -> u64 {
    portable::current_thread() as u64
}

/// The first thread to ask is the main thread (the runtime does not say which thread started).
static MAIN_THREAD: AtomicUsize = AtomicUsize::new(0);

pub fn is_main_thread() -> bool {
    let me = portable::current_thread();
    match MAIN_THREAD.compare_exchange(0, me, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => true,
        Err(t) => t == me,
    }
}

/// rustc's sys/thread/unsupported.rs `set_name`: "nope".
pub fn set_thread_name(_name: *const c_char) {}

/// (no OS names on wasm)
pub fn thread_os_name(_buf: &mut [u8; 64]) -> usize {
    0
}

pub mod portable {
    use super::*;

    /// rustc's sys/io/error/generic.rs.
    pub fn errno() -> i32 {
        0
    }

    pub fn error_string(_code: i32) -> String {
        String::from("operation successful")
    }

    /// rustc's thread::yield_now is a no-op here.
    pub fn thread_yield() {}

    /// 0 = unknown (rustc: `io::Error::UNKNOWN_THREAD_COUNT`).
    pub fn available_parallelism() -> usize {
        0
    }

    /// The calling thread's id (nonzero, unique among the threads): a counter value kept in a
    /// thread-local (zero on each new thread until it first asks).
    #[cfg(not(target_feature = "atomics"))]
    pub fn current_thread() -> usize { 1 }

    #[cfg(target_feature = "atomics")]
    static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

    #[cfg(target_feature = "atomics")]
    #[thread_local]
    static THREAD_ID: core::cell::Cell<usize> = core::cell::Cell::new(0);

    #[cfg(target_feature = "atomics")]
    pub fn current_thread() -> usize {
        let id = THREAD_ID.get();
        if id != 0 {
            return id;
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        THREAD_ID.set(id);
        id
    }

    /// std cannot start a thread here (rustc's sys/thread/unsupported.rs: `Thread(!)`).
    pub struct NativeThread(!);

    pub fn spawn_thread(_stack_size: usize, _f: fn(*mut u8), _arg: *mut u8) -> Result<NativeThread, i32> {
        Err(0)
    }

    pub fn join_thread(t: NativeThread) {
        t.0
    }

    /// rustc's sys/stdio/unsupported.rs: standard output and error are a sink that takes every byte.
    pub fn stdio_write(_fd: i32, buf: &[u8]) -> Result<usize, i32> {
        Ok(buf.len())
    }

    /// Standard input is at end of file.
    pub fn stdio_read(_fd: i32, _buf: &mut [u8]) -> Result<usize, i32> {
        Ok(0)
    }

    pub fn stdio_is_terminal(_fd: i32) -> bool {
        false
    }
}
