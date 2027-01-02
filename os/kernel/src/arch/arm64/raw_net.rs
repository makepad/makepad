#[cfg(test)]
extern crate alloc;

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::net_proto::ETH_MAX_FRAME;
use makepad_os_core::sync::SpscByteRing;

#[cfg(any(test, feature = "board-apple", feature = "board-rk3399"))]
use makepad_os_core::sync::ServiceWake;

/// The word `wake`'s worker parks on, for a device interrupt that adds one to it and wakes its
/// waiter. On an armed word that is a whole notification: the armed bit carries into the count.
/// On any other it only sets the armed bit, so the worker unmasks the line in
/// [`ServiceWake::wait_device`] and has `ready` look whether the line fired already.
///
/// Only the worker calls this, and makes a pass afterwards: it takes the notifications so far.
#[cfg(any(test, feature = "board-apple"))]
fn word_of(wake: &ServiceWake) -> &AtomicU32 {
    let mut word: *const u32 = core::ptr::null();
    // A notification in between skips the closure, and the next round starts after it.
    while word.is_null() { wake.wait(|at, _| word = at); }
    // SAFETY: the word is a field of `wake`, valid as long as the borrow.
    unsafe { AtomicU32::from_ptr(word.cast_mut()) }
}

// RX has a queue the reader can check. A send that arms a timer has
// no RX record, so keep its wake pending until an empty pass consumes it.
struct NetWake {
    seq: AtomicU32,
    tx_pending: AtomicBool,
    rx_armed: AtomicBool,
}

impl NetWake {
    const fn new() -> Self {
        Self { seq: AtomicU32::new(0), tx_pending: AtomicBool::new(false), rx_armed: AtomicBool::new(false) }
    }

    fn signal(&self, wake: impl FnOnce(*const u32)) {
        self.seq.fetch_add(1, Ordering::Release);
        wake(self.seq.as_ptr());
    }

    // Both sides exchange the same word. Either the reader acquires the
    // published frame before its final peek, or the producer sees it armed
    // and changes the futex sequence. A timeout can leave one spare wake.
    fn arm_rx(&self) {
        self.rx_armed.swap(true, Ordering::AcqRel);
    }

    fn signal_rx(&self, wake: impl FnOnce(*const u32)) {
        if self.rx_armed.swap(false, Ordering::AcqRel) {
            self.signal(wake);
        }
    }

    fn kick_tx(&self, wake: impl FnOnce(*const u32)) {
        if !self.tx_pending.swap(true, Ordering::Release) {
            self.signal(wake);
        }
    }

    fn take_tx(&self) -> bool {
        self.tx_pending.swap(false, Ordering::Acquire)
    }
}

struct RawRx {
    ring: SpscByteRing,
    dropped: AtomicU64,
}

impl RawRx {
    const fn new() -> Self {
        Self { ring: SpscByteRing::new(), dropped: AtomicU64::new(0) }
    }

    fn push(&self, frame: &[u8]) -> bool {
        if frame.len() > ETH_MAX_FRAME || !self.ring.push(&[frame]) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// One reader holds READER across the whole operation. A valid frame that
    /// exceeds the caller's capacity stays queued for a larger read.
    fn pop(&self, out: &mut [u8]) -> Result<Option<usize>, i64> {
        use makepad_os_core::sync::PopError;

        let cap = out.len().min(ETH_MAX_FRAME);
        let out = &mut out[..cap];
        loop {
            let n = match self.ring.try_pop(out) {
                Ok(n) => return Ok(Some(n)),
                Err(PopError::Empty) => return Ok(None),
                Err(PopError::TooSmall(n)) => n,
            };
            if n <= ETH_MAX_FRAME { return Ok(Some(n)); }
            // Only a record bypassing push can get here. SpscByteRing
            // requires a full-size destination even to discard a record.
            let mut discard = Vec::new();
            discard.try_reserve_exact(n).map_err(|_| -12i64)?; // ENOMEM
            discard.resize(n, 0);
            let _ = self.ring.pop(&mut discard);
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(not(test))]
pub(super) use pal::*;

#[cfg(not(test))]
mod pal {
use super::{NetWake, RawRx, Vec, AtomicBool, AtomicU32, AtomicU64, Ordering, ETH_MAX_FRAME, SpscByteRing};
use super::super::sched_arm64::{self, KMutex};
use super::super::timer;
use super::super::vectors::uaccess::{guest_range_ok, try_copy_from_guest, try_copy_to_guest, EFAULT};
use makepad_os_core::{lockdep::rank, net_proto as net};
use makepad_os_usb_class::telemetry::NET_IO;

static RAW_RX: RawRx = RawRx::new();
static RAW_TX: SpscByteRing = SpscByteRing::new();
static READER: KMutex<(), { rank::KMUTEX_HW_BUS }> = KMutex::new(());
static WRITER: KMutex<(), { rank::KMUTEX_HW_BUS }> = KMutex::new(());
static WAKE: NetWake = NetWake::new();
#[cfg(any(feature = "board-apple", feature = "board-rk3399"))]
static SERVICE: super::ServiceWake = super::ServiceWake::new();
static MAC: AtomicU64 = AtomicU64::new(0);
static RX_ATTACHED: AtomicBool = AtomicBool::new(false);
/// The bridged NIC's link speed in Mbit/s, as its owner last saw it; 0 without a link.
static LINK_MBPS: AtomicU32 = AtomicU32::new(0);

fn init_raw(mac: [u8; 6]) {
    // Same 1 MiB RX policy as the x86 network PAL. Failed allocation leaves the
    // raw PAL offline; the independent maintenance link keeps serving.
    for ring in [&RAW_RX.ring, &RAW_TX] {
        let mut buf = Vec::new();
        if buf.try_reserve_exact(1 << 20).is_err() { return; }
        buf.resize(1 << 20, 0);
        let len = buf.len();
        // SAFETY: initialization is exclusive and each ring owns its leaked buffer.
        unsafe { ring.attach(buf.leak().as_mut_ptr(), len); }
    }
    let mut bytes = [0; 8];
    bytes[..6].copy_from_slice(&mac);
    bytes[7] = 1;
    MAC.store(u64::from_le_bytes(bytes), Ordering::Release);
}

/// Initializes the shared raw Ethernet PAL rings once for non-GMAC NIC drivers (e.g. Apple PCIe BCM57762).
pub fn init_raw_bridge(mac: [u8; 6]) {
    if MAC.load(Ordering::Acquire) == 0 {
        init_raw(mac);
    }
}

/// Pops one queued outbound Ethernet frame submitted by `makepad-net` via `net_tx_frame`.
pub fn pop_raw_tx(out: &mut [u8]) -> Option<usize> {
    if MAC.load(Ordering::Acquire) == 0 {
        return None;
    }
    RAW_TX.pop(out)
}

#[cfg(any(feature = "board-apple", feature = "board-rk3399"))]
pub fn wake_service() {
    SERVICE.notify(|word| { sched_arm64::futex_wake(word, 1); });
}

#[cfg(any(feature = "board-apple", feature = "board-rk3399"))]
pub static SERVICE_WAITS: AtomicU64 = AtomicU64::new(0);

#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
pub fn wait_service(timeout_ns: i64) {
    wait_device(timeout_ns, || {}, || false);
}

/// Sleeps until a kick, `timeout_ns`, or the interrupt that `unmask` lets through and completes
/// the write of. `ready` then looks at the device once more. True if the worker slept.
#[cfg(any(feature = "board-apple", feature = "board-rk3399"))]
pub fn wait_device(timeout_ns: i64, unmask: impl FnOnce(), ready: impl FnOnce() -> bool) -> bool {
    let mut slept = false;
    SERVICE.wait_device(unmask, ready, |word, expected| {
        // Only the NIC owner writes. A pending kick skips this attempt.
        SERVICE_WAITS.store(SERVICE_WAITS.load(Ordering::Relaxed).wrapping_add(1), Ordering::Relaxed);
        slept = true;
        sched_arm64::futex_wait(word, expected, timeout_ns);
    });
    slept
}

/// The word [`wait_device`] sleeps on, for the interrupt controller. See [`super::word_of`].
#[cfg(feature = "board-apple")]
pub fn service_word() -> &'static AtomicU32 { super::word_of(&SERVICE) }

/// Delivers one received Ethernet frame to `makepad-net` (`net_rx_frame`) if attached.
pub fn push_raw_rx(frame: &[u8]) -> bool {
    if !RX_ATTACHED.load(Ordering::Acquire) {
        return true;
    }
    if RAW_RX.push(frame) {
        // All blocked callers share one arm. The usual single reader
        // drains a burst without taking the scheduler lock per frame.
        WAKE.signal_rx(|word| { sched_arm64::futex_wake(word, u32::MAX); });
        true
    } else {
        false
    }
}

/// The owner of the NIC that supplied the bridge's MAC saw its link come up at `mbps`, change
/// speed, or go down (0).
pub fn set_link_mbps(mbps: u32) {
    LINK_MBPS.store(mbps, Ordering::Relaxed);
}

pub extern "C" fn net_link_mbps() -> u32 {
    LINK_MBPS.load(Ordering::Relaxed)
}

pub extern "C" fn net_mac(out: *mut u8) -> i32 {
    let mac = MAC.load(Ordering::Acquire);
    if mac == 0 { return -19; }
    if out.is_null() { return -22; }
    unsafe { try_copy_to_guest(out as usize, &mac.to_le_bytes()[..6]) }.err().unwrap_or(0)
}

pub extern "C" fn net_tx_frame(frame: *const u8, len: usize) -> i32 {
    if sched_arm64::thread_is_rt() != 0 { return -1; }
    if MAC.load(Ordering::Acquire) == 0 { return -19; }
    // A null, zero-length submission is a timer kick only. Coalesce
    // concurrent writers without enqueueing an invalid Ethernet frame.
    if frame.is_null() && len == 0 {
        WAKE.kick_tx(|word| { sched_arm64::futex_wake(word, 1); });
        return 0;
    }
    if frame.is_null() || !(net::ETH_HDR_LEN..=ETH_MAX_FRAME).contains(&len) { return -22; }
    let mut buf = [0; ETH_MAX_FRAME];
    let data = &mut buf[..len];
    if let Err(e) = unsafe { try_copy_from_guest(data, frame as usize) } { return e; }
    let queued = {
        let _writer = WRITER.lock();
        RAW_TX.push(&[data])
    };
    if queued {
        NET_IO.note_write(len);
        #[cfg(feature = "board-apple")]
        super::super::apple_boot::apple_jit::wake_eth();
        #[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
        wake_service();
        0
    } else {
        -11
    }
}

pub extern "C" fn net_rx_frame(out: *mut u8, cap: usize, timeout_ns: i64) -> i64 {
    if sched_arm64::thread_is_rt() != 0 { return -1; }
    if MAC.load(Ordering::Acquire) == 0 { return -19; }
    if out.is_null() { return -22; }
    let copy_cap = cap.min(ETH_MAX_FRAME);
    if copy_cap != 0 && !guest_range_ok(out as usize, copy_cap) { return i64::from(EFAULT); }
    RX_ATTACHED.store(true, Ordering::Release);
    let mut staging = [0; ETH_MAX_FRAME];
    let end = u64::try_from(timeout_ns).ok().map(|ns| timer::monotonic_ns().saturating_add(ns));
    loop {
        let seq = WAKE.seq.load(Ordering::Acquire);
        let frame = {
            let _reader = READER.lock();
            match RAW_RX.pop(&mut staging[..copy_cap]) {
                Ok(None) if timeout_ns != 0 => {
                    WAKE.arm_rx();
                    if RAW_RX.ring.peek_len().is_some() { continue; }
                    None
                }
                Ok(frame) => frame,
                Err(e) => return e,
            }
        };
        if let Some(n) = frame {
            if n <= copy_cap {
                if let Err(e) = unsafe { try_copy_to_guest(out as usize, &staging[..n]) } { return i64::from(e); }
                NET_IO.note_read(n);
            }
            return n as i64;
        }
        if WAKE.take_tx() { return 0; }
        let left = end.map_or(-1, |end| end.saturating_sub(timer::monotonic_ns()) as i64);
        if left == 0 { return 0; }
        match sched_arm64::futex_wait(WAKE.seq.as_ptr(), seq, left) {
            0 | -11 => {}
            -110 => return 0,
            e => return i64::from(e),
        }
    }
}
}

#[test]
fn rx_arms_after_empty_and_wakes_once_per_burst() {
    let mut storage = [0; 8192];
    let rx = RawRx::new();
    // SAFETY: the ring has exclusive use of this power-of-two storage for the test.
    unsafe { rx.ring.attach(storage.as_mut_ptr(), storage.len()); }
    let wake = NetWake::new();
    let mut out = [0; 64];
    assert_eq!(rx.pop(&mut out), Ok(None));
    assert!(rx.push(&[1; 64]));
    wake.signal_rx(|_| panic!("reader has not armed yet"));
    wake.arm_rx();
    assert_eq!(rx.ring.peek_len(), Some(64));
    assert_eq!(rx.pop(&mut out), Ok(Some(64)));

    let seen = wake.seq.load(Ordering::Acquire);
    wake.arm_rx();
    assert_eq!(rx.ring.peek_len(), None);
    let mut wakes = 0;
    for i in 0..64 {
        assert!(rx.push(&[i; 64]));
        wake.signal_rx(|addr| {
            assert_eq!(addr, wake.seq.as_ptr().cast_const());
            wakes += 1;
        });
    }
    assert_eq!(wakes, 1);
    assert_ne!(wake.seq.load(Ordering::Acquire), seen);
    for i in 0..64 {
        assert_eq!(rx.pop(&mut out), Ok(Some(64)));
        assert_eq!(out, [i; 64]);
    }
    wake.arm_rx();
    wake.signal_rx(|_| wakes += 1);
    assert_eq!(wakes, 2);
}

#[test]
fn paced_tx_kick_survives_both_sides_of_the_rx_sleep_check() {
    let wake = NetWake::new();
    let word = wake.seq.as_ptr().cast_const();
    wake.kick_tx(|addr| assert_eq!(addr, word));
    wake.kick_tx(|_| panic!("outstanding kick already woke the reader"));
    let seen = wake.seq.load(Ordering::Acquire);
    assert_eq!(seen, 1);
    assert!(wake.take_tx(), "an earlier kick skips the wait even after reading the new sequence");
    assert!(!wake.take_tx());
    // A kick after the empty check invalidates the futex comparison.
    wake.kick_tx(|addr| assert_eq!(addr, word));
    assert_ne!(wake.seq.load(Ordering::Acquire), seen);
    assert!(wake.take_tx());
    wake.signal(|addr| assert_eq!(addr, word));
    assert!(!wake.take_tx(), "ordinary RX does not leave a timer kick");
}

#[test]
fn an_interrupt_that_adds_one_never_loses_a_wake() {
    // Where the interrupt and a kick can come between the steps of a wait: before it, at the
    // unmask, after the recheck.
    for (irq_at, kick_at) in (0..4).flat_map(|i| (0..4).map(move |k| (i, k))) {
        let wake = ServiceWake::new();
        let word = word_of(&wake);
        let fired = core::cell::Cell::new(false);
        let step = |at: i32| {
            if kick_at == at { wake.notify(|_| {}); }
            if irq_at == at { word.fetch_add(1, Ordering::Release); fired.set(true); }
        };
        step(0);
        let mut slept_through = false;
        wake.wait_device(|| step(1), || fired.get(), |at, armed| {
            assert_eq!(at, word.as_ptr().cast_const());
            step(2);
            // The futex compares under the scheduler's lock.
            slept_through = word.load(Ordering::Acquire) == armed;
        });
        assert_eq!(slept_through, irq_at == 3 && kick_at == 3, "irq {irq_at} kick {kick_at}");
        // An interrupt while awake may leave the armed bit behind. The next sleep still ends.
        let mut woken = false;
        wake.wait_device(|| {}, || false, |_, armed| {
            word.fetch_add(1, Ordering::Release);
            woken = word.load(Ordering::Acquire) != armed;
        });
        assert!(woken, "irq {irq_at} kick {kick_at}");
    }
}

#[test]
fn oversize_drops_do_not_block_raw_rx() {
    let mut storage = [0; 8192];
    let rx = RawRx::new();
    // SAFETY: this test exclusively owns the power-of-two storage, which outlives rx.
    unsafe { rx.ring.attach(storage.as_mut_ptr(), storage.len()); }
    let mut out = [0; ETH_MAX_FRAME];
    let valid = [0x5a; ETH_MAX_FRAME];
    assert!(!rx.push(&[0; 1536]));
    assert_eq!(rx.dropped.load(Ordering::Relaxed), 1);
    assert!(rx.push(&valid));
    assert_eq!(rx.pop(&mut []), Ok(Some(valid.len())));
    assert_eq!(rx.pop(&mut out[..64]), Ok(Some(valid.len())));
    assert_eq!(out, [0; ETH_MAX_FRAME]);
    assert_eq!(rx.pop(&mut out), Ok(Some(valid.len())));
    assert_eq!(out, valid);

    // Simulate records that bypassed ingress validation.
    assert!(rx.ring.push(&[&[0; 1536]]));
    assert!(rx.ring.push(&[&[0; 4096]]));
    assert!(rx.push(&[0xa5; 64]));
    let mut large = [0x33; 4096];
    assert_eq!(rx.pop(&mut large), Ok(Some(64)));
    assert_eq!(&large[..64], &[0xa5; 64]);
    assert!(large[64..].iter().all(|&b| b == 0x33));
    assert_eq!(rx.dropped.load(Ordering::Relaxed), 3);
    assert_eq!(rx.pop(&mut out), Ok(None));
}
