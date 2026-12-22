#[cfg(test)]
extern crate alloc;

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::net_proto::ETH_MAX_FRAME;
use makepad_os_core::sync::SpscByteRing;

// RX has a queue the reader can check. A send that arms a timer has
// no RX record, so keep its wake pending until an empty pass consumes it.
struct NetWake {
    seq: AtomicU32,
    tx_pending: AtomicBool,
}

impl NetWake {
    const fn new() -> Self {
        Self { seq: AtomicU32::new(0), tx_pending: AtomicBool::new(false) }
    }

    fn signal(&self, wake: impl FnOnce(*const u32)) {
        self.seq.fetch_add(1, Ordering::Release);
        wake(self.seq.as_ptr());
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

    /// One reader holds READER across peek and pop. A valid frame that
    /// exceeds the caller's capacity stays queued for a larger read.
    fn pop(&self, out: &mut [u8]) -> Result<Option<usize>, i64> {
        let cap = out.len().min(ETH_MAX_FRAME);
        let out = &mut out[..cap];
        loop {
            if let Some(n) = self.ring.pop(out) { return Ok(Some(n)); }
            let Some(n) = self.ring.peek_len() else { return Ok(None); };
            if n <= out.len() { continue; } // arrived between the empty pop and peek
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

/// Delivers one received Ethernet frame to `makepad-net` (`net_rx_frame`) if attached.
pub fn push_raw_rx(frame: &[u8]) -> bool {
    if !RX_ATTACHED.load(Ordering::Acquire) {
        return true;
    }
    if RAW_RX.push(frame) {
        WAKE.signal(|word| { sched_arm64::futex_wake(word, 1); });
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
    assert_eq!(rx.pop(&mut out[..64]), Ok(Some(valid.len())));
    assert_eq!(rx.pop(&mut out), Ok(Some(valid.len())));
    assert_eq!(out, valid);

    // Simulate records that bypassed ingress validation.
    assert!(rx.ring.push(&[&[0; 1536]]));
    assert!(rx.ring.push(&[&[0; 4096]]));
    assert!(rx.push(&[0xa5; 64]));
    let mut large = [0; 4096];
    assert_eq!(rx.pop(&mut large), Ok(Some(64)));
    assert_eq!(&large[..64], &[0xa5; 64]);
    assert_eq!(rx.dropped.load(Ordering::Relaxed), 3);
    assert_eq!(rx.pop(&mut out), Ok(None));
}
