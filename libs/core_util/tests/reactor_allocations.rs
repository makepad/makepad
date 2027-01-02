//! Heap allocations of arming a socket and of its wake, on both sides: the test takes the turns
//! that are the reactor thread's.
#![cfg(any(target_os = "linux", target_vendor = "apple"))]
#[path = "../../../platform/src/test_alloc.rs"]
mod test_alloc;
#[path = "../src/reactor.rs"]
mod reactor;

use reactor::{tests::{datagrams, flagged, Pumped}, Interest, Waker};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use test_alloc::measured;

#[test]
fn arms_and_wakes_take_no_allocation() {
    assert_eq!(measured(|| drop(std::hint::black_box(Box::new(1u8)))), 1, "the counter counts");
    let mut pumped = Pumped::new();
    let ((a, to_a), (b, to_b)) = (datagrams(), datagrams());
    let (ready, waker) = flagged();
    let notified = Arc::new(AtomicUsize::new(0));
    let count = notified.clone();
    let watch_a = pumped.reactor.watch(&a, waker);
    let watch_b = pumped.reactor.watch(&b, Waker::notify(move || { count.fetch_add(1, Ordering::Relaxed); }));
    let allocations = measured(|| for round in 1..=1000 {
        to_a.send(&[1]).unwrap();
        to_b.send(&[1]).unwrap();
        watch_a.arm(Interest::Read).unwrap();
        watch_b.arm(Interest::Read).unwrap();
        while !(ready.load(Ordering::Acquire) && notified.load(Ordering::Relaxed) == round) { pumped.turn(); }
        ready.store(false, Ordering::Release);
        a.recv(&mut [0]).unwrap();
        b.recv(&mut [0]).unwrap();
    });
    assert_eq!(allocations, 0);
}
