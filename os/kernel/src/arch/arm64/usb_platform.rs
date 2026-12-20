use super::{sched_arm64, timer};
use core::sync::atomic::{AtomicU32, Ordering};
use makepad_os_usb_class::Platform;

/// What the USB class drivers need of the arm64 kernel: the clock and the futex.
pub struct Arm64UsbPlatform;

impl Platform for Arm64UsbPlatform {
    fn assert_lock_context() {
        assert_eq!(sched_arm64::thread_is_rt(), 0, "Hard-RT violation: acquired UsbMutex on RT core");
    }
    fn now_ns() -> u64 {
        timer::monotonic_ns()
    }
    fn wait(word: &AtomicU32, seen: u32, timeout_ns: Option<u64>) {
        if sched_arm64::thread_current() == 0 {
            let deadline = timer::monotonic_ns().saturating_add(timeout_ns.unwrap_or(100_000).min(100_000));
            while word.load(Ordering::Acquire) == seen && timer::monotonic_ns() < deadline {
                core::hint::spin_loop();
            }
            return;
        }
        let timeout = timeout_ns.map_or(-1, |ns| i64::try_from(ns).unwrap_or(i64::MAX));
        sched_arm64::futex_wait(word.as_ptr(), seen, timeout);
    }
    fn wake(word: &AtomicU32) {
        sched_arm64::futex_wake(word.as_ptr(), u32::MAX);
    }
}
