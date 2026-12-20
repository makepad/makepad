//! One trace per boot, shared by the CDC owner and the kernel probes.
use super::super::{timer, MAX_CPUS};
use makepad_os_apple_core::apple_trace::Trace;
pub(super) use makepad_os_apple_core::apple_trace::Event;

// 640 KiB of zeroed kernel memory. Exports include the oldest retained sequence.
pub(in crate::arch::arm64) static TRACE: Trace<MAX_CPUS, 4096> = Trace::new();

pub(super) extern "C" fn gpu_row(capture: u64, row: &makepad_os_apple_core::apple_trace::GpuRow) -> u64 {
    TRACE.gpu_row(capture, row)
}

#[inline]
pub(super) fn sample(event: Event, count: usize) {
    TRACE.event(event, timer::monotonic_ns, count as u64, 0);
}

#[inline]
pub(super) fn stage(event: Event, start: &mut Option<u64>) {
    if let Some(at) = start {
        let now = timer::monotonic_ns();
        TRACE.event(event, || now, 1, now.saturating_sub(*at) / 1000);
        *at = now;
    }
}

#[inline]
pub(super) fn video(event: Event, start_ns: u64) -> u64 {
    let done_ns = timer::monotonic_ns();
    let duration_us = done_ns.saturating_sub(start_ns) / 1000;
    TRACE.event(event, || done_ns, 1, duration_us);
    duration_us
}
