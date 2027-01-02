//! One trace per boot, shared by the CDC owner and the kernel probes. While a capture runs, each
//! probe also goes to its CPU's flight ring, in the schema and on the clock of every other kernel
//! ring. The trace itself keeps the capture's totals and the GPU's detail rows.
use super::super::{core_index, timer, MAX_CPUS};
use makepad_os_apple_core::apple_trace::{GpuRow, Trace};
use makepad_os_core::flight_format::{split_event_tag, KernelEvent};
use makepad_os_core::flight_ring::{FlightEvent, FlightRing};
pub(super) use makepad_os_apple_core::apple_trace::Event;

// 640 KiB of zeroed kernel memory. Exports include the oldest retained sequence.
pub(in crate::arch::arm64) static TRACE: Trace<MAX_CPUS, 4096> = Trace::new();

/// One ring per CPU: no supported SoC has more. A later CPU would share one, which the ring allows.
const RINGS: usize = 16;
static FLIGHT: [FlightRing<128>; RINGS] = [const { FlightRing::new() }; RINGS];

fn note(kind: KernelEvent, now_ns: u64, detail: u32, arg0: u64, arg1: u64) {
    let cpu = core_index();
    // A collision with a nested writer is counted by the ring.
    let _ = FLIGHT[cpu % RINGS].push(kind.on(cpu, now_ns, detail, arg0, arg1));
}

fn record(event: Event, now_ns: u64, count: u64, duration_us: u64) {
    TRACE.event(event, || now_ns, count, duration_us);
    note(KernelEvent::Stage, now_ns, event as u32, count, duration_us);
}

/// The newest events of every CPU's ring, for a stall report. Empty unless a capture ran.
pub(in crate::arch::arm64) fn write_recent(out: &mut dyn core::fmt::Write) {
    for (cpu, ring) in FLIGHT.iter().enumerate() {
        let mut events = [FlightEvent::default(); 4];
        let n = ring.snapshot(&mut events);
        for e in &events[..n] {
            let (_, kind, detail) = split_event_tag(e.tag);
            let _ = write!(out, " [flight cpu{cpu} t={} {:?}:{detail} {} {}]", e.tsc_ns, KernelEvent::from_code(kind), e.arg0, e.arg1);
        }
    }
}

pub(super) extern "C" fn gpu_row(capture: u64, row: &GpuRow) -> u64 {
    let current = TRACE.gpu_row(capture, row);
    // Row kind 1 is a pass: session, frame, and when its submission ended and it retired.
    if capture != 0 && capture == current && row[0] == 1 {
        note(KernelEvent::GpuPass, timer::monotonic_ns(), row[2] as u32, row[3], row[18].saturating_sub(row[13]));
    }
    current
}

#[inline]
pub(super) fn sample(event: Event, count: usize) {
    if TRACE.active() { record(event, timer::monotonic_ns(), count as u64, 0); }
}

#[inline]
pub(super) fn stage(event: Event, start: &mut Option<u64>) {
    if let Some(at) = start {
        let now = timer::monotonic_ns();
        if TRACE.active() { record(event, now, 1, now.saturating_sub(*at) / 1000); }
        *at = now;
    }
}

#[inline]
pub(super) fn video(event: Event, start_ns: u64) -> u64 {
    let done_ns = timer::monotonic_ns();
    let duration_us = done_ns.saturating_sub(start_ns) / 1000;
    if TRACE.active() { record(event, done_ns, 1, duration_us); }
    duration_us
}
