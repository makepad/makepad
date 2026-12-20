//! Input events from every device that has them: the VirtIO input device and the USB keyboards
//! and mice behind xHCI. Both are drained by one `poll_events`, and both wake one word, so a
//! waiter sleeps in one place whatever the machine has.

use super::{virtio_input, xhci};
use crate::sched::futex::futex_wake;
use core::sync::atomic::{AtomicU32, Ordering};
use makepad_os_core::abi::VirtioInputEvent;

/// Counts `notify` calls; a thread waiting for events sleeps on it.
static INPUT_SEQ: AtomicU32 = AtomicU32::new(0);

/// A driver has new events (or room for the reader to take more): wakes every waiter. Safe
/// from an interrupt handler.
#[cfg_attr(relax, makepad::irq_context)]
pub fn notify() {
    INPUT_SEQ.fetch_add(1, Ordering::AcqRel);
    futex_wake(&INPUT_SEQ, u32::MAX);
}

pub fn is_up() -> bool {
    virtio_input::is_up() || xhci::input_is_up()
}

/// Copies the oldest waiting events to `out` and returns how many: the VirtIO device's first,
/// then the USB devices' into what is left. Never waits.
pub fn poll_events(out: &mut [VirtioInputEvent]) -> usize {
    let n = virtio_input::poll_events(out);
    n + xhci::input_poll(&mut out[n..])
}

/// The counter a waiter sleeps on: read it, look for events with `poll_events`, then wait on
/// the value read.
pub fn seq_word() -> &'static AtomicU32 {
    &INPUT_SEQ
}
