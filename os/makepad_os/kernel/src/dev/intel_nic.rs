//! Intel PCIe Ethernet NICs (`igc` 2.5GbE I225/I226 and `e1000e` 1GbE 82574L + PCH I217/I218/I219):
//! raw Ethernet frames in and out, mirroring `r8125.rs` and `virtio_net.rs`.
//!
//! All register/descriptor logic lives in the `#![deny(unsafe_code)]` crate `intel_nic`; this
//! thin kernel shim finds the PCIe function, maps BAR0 uncached, binds DMA and the single
//! MSI-X/MSI interrupt, and exposes a lock-free `quiesce()` for kexec.

use super::mmio::{BarMmio, KClock, KDma, KDmaBuf};
use super::pci;
use crate::arch::x86_64::time::monotonic_ns;
use crate::arch::x86_64::KLock;
use crate::sched::futex::futex_wait;
use ::intel_nic::{IntelDeviceSpec, IntelFamily, IntelNic, LinkStatus, VENDOR_INTEL};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use makepad_os_core::drv::Clock;
use makepad_os_core::hal::HalError;

const CLASS_NETWORK: u8 = 0x02;
const SUBCLASS_ETHERNET: u8 = 0x00;
/// BAR0 carries the 128 KiB register block on both `igc` and `e1000e`.
const BAR: u8 = 0;

const FAMILY_NONE: u8 = 0;
const FAMILY_IGC: u8 = 1;
const FAMILY_E1000E_DISCRETE: u8 = 2;
const FAMILY_E1000E_PCH: u8 = 3;

static NIC: KLock<Option<IntelNic<BarMmio, KDmaBuf>>> = KLock::new(None);
static UP: AtomicBool = AtomicBool::new(false);
/// Encoded `IntelFamily` written with `Release` BEFORE `BASE` so lock-free `quiesce()` never
/// observes `BASE != 0` with an uninitialized family.
static FAMILY: AtomicU8 = AtomicU8::new(FAMILY_NONE);
/// BAR0 kernel virtual address while the controller may run, 0 otherwise: `quiesce()` stops
/// the chip through it without taking `NIC`'s lock.
static BASE: AtomicU64 = AtomicU64::new(0);
static LINK_EVENTS: AtomicU32 = AtomicU32::new(0);
/// Interrupt handle whose counter wakes `wait_rx`; `u32::MAX` without a NIC.
static IRQ: AtomicU32 = AtomicU32::new(u32::MAX);
static MAC: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
/// Frames `send` could not take: the transmit ring was full or the frame was too long.
pub static TX_DROPPED: AtomicU64 = AtomicU64::new(0);

/// Busy-wait clock for the two moments sleeping is forbidden: before IRQ attachment and kexec.
struct SpinClock;

impl Clock for SpinClock {
    fn now_ns(&self) -> u64 {
        monotonic_ns()
    }
    fn wait(&self, ns: u64) {
        let until = monotonic_ns().saturating_add(ns);
        while monotonic_ns() < until {
            core::hint::spin_loop();
        }
    }
}

const fn encode_family(family: IntelFamily) -> u8 {
    match family {
        IntelFamily::Igc => FAMILY_IGC,
        IntelFamily::E1000eDiscrete => FAMILY_E1000E_DISCRETE,
        IntelFamily::E1000ePch => FAMILY_E1000E_PCH,
    }
}

const fn decode_family(raw: u8) -> Option<IntelFamily> {
    match raw {
        FAMILY_IGC => Some(IntelFamily::Igc),
        FAMILY_E1000E_DISCRETE => Some(IntelFamily::E1000eDiscrete),
        FAMILY_E1000E_PCH => Some(IntelFamily::E1000ePch),
        _ => None,
    }
}

fn find() -> Option<(u32, &'static IntelDeviceSpec)> {
    (0..pci::count())
        .map_while(|nth| pci::find_class(CLASS_NETWORK, SUBCLASS_ETHERNET, None, nth))
        .find_map(|index| {
            let d = pci::info(index).ok()?;
            ::intel_nic::lookup_device(d.vendor_id, d.device_id).map(|spec| (index, spec))
        })
}

fn print_link(link: LinkStatus) {
    if link.up {
        kprintln!(
            "[intel-nic] link up, {} Mb/s {} duplex",
            link.speed_mbps,
            if link.full_duplex { "full" } else { "half" }
        );
    } else {
        kprintln!("[intel-nic] link down");
    }
}

/// Finds and starts the first supported Intel `igc` or `e1000e` PCIe NIC.
/// Returns its MAC address, or `HalError::NotFound` if none is present.
pub fn init() -> Result<[u8; 6], HalError> {
    let (index, spec) = find().ok_or(HalError::NotFound)?;
    pci::enable_device(index, true, false)?;
    let (base, size) = pci::map_bar(index, BAR, false)?;
    if size < spec.min_bar0_len {
        return Err(HalError::Unsupported);
    }
    // SAFETY: BAR0 as `pci::map_bar` mapped it, uncached and permanent, at least `min_bar0_len`.
    let mmio = unsafe { BarMmio::new(base) };
    // Silence firmware rings/IRQs before allowing bus mastering.
    IntelNic::<BarMmio, KDmaBuf>::halt(spec.family, &mmio, &SpinClock);
    pci::enable_device(index, true, true)?;
    // Publish `FAMILY` before `BASE` so lock-free `quiesce()` always sees a valid family.
    FAMILY.store(encode_family(spec.family), Ordering::Release);
    BASE.store(base, Ordering::Release);

    let started = pci::enable_irq(index, 0).and_then(|handle| {
        let word = pci::irq_seq_word(handle).ok_or(HalError::Io)?;
        let nic = IntelNic::start(spec, mmio, &mut KDma, &KClock::new(word))?;
        Ok((handle, nic))
    });
    let (handle, nic) = match started {
        Ok(started) => started,
        Err(e) => {
            BASE.store(0, Ordering::Release);
            FAMILY.store(FAMILY_NONE, Ordering::Release);
            IntelNic::<BarMmio, KDmaBuf>::halt(spec.family, &mmio, &SpinClock);
            let _ = pci::stop_device(index);
            return Err(e);
        }
    };

    let (mac, link) = (nic.mac(), nic.link());
    MAC[0].store(u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]), Ordering::Relaxed);
    MAC[1].store(u32::from_le_bytes([mac[4], mac[5], 0, 0]), Ordering::Relaxed);
    IRQ.store(handle, Ordering::Release);
    *NIC.lock() = Some(nic);
    UP.store(true, Ordering::Release);
    kprintln!(
        "[intel-nic] function {} {} ({:04x}:{:04x}) started",
        index,
        spec.name,
        VENDOR_INTEL,
        spec.device_id
    );
    print_link(link);
    Ok(mac)
}

pub fn is_up() -> bool {
    UP.load(Ordering::Acquire)
}

pub fn mac() -> [u8; 6] {
    let (a, b) = (
        MAC[0].load(Ordering::Relaxed).to_le_bytes(),
        MAC[1].load(Ordering::Relaxed).to_le_bytes(),
    );
    [a[0], a[1], a[2], a[3], b[0], b[1]]
}

/// Sends one Ethernet frame. Returns `false` if the NIC is down, the TX ring is full, or the
/// frame is empty/oversized.
pub fn send(frame: &[u8]) -> bool {
    {
        let mut guard = NIC.lock();
        let Some(nic) = guard.as_mut().filter(|_| is_up()) else { return false };
        if nic.send(frame) {
            return true;
        }
    }
    let dropped = TX_DROPPED.fetch_add(1, Ordering::Relaxed) + 1;
    if dropped.is_power_of_two() {
        kprintln!(
            "[intel-nic] tx_dropped={}: transmit ring full or frame out of range",
            dropped
        );
    }
    false
}

/// Copies the next received frame into `out` (truncating if longer). Never waits.
pub fn recv(out: &mut [u8]) -> Option<usize> {
    let (events, link) = {
        let mut guard = NIC.lock();
        let nic = guard.as_mut().filter(|_| is_up())?;
        if let Some(len) = nic.recv(out) {
            return Some(len);
        }
        (nic.take_events(), nic.link())
    };
    if events.link_change {
        LINK_EVENTS.fetch_add(1, Ordering::Relaxed);
        print_link(link);
    }
    None
}

/// Spins until every queued TX descriptor completes or `timeout_ns` elapses.
pub fn drain_tx(timeout_ns: u64) -> bool {
    let deadline = monotonic_ns().saturating_add(timeout_ns);
    loop {
        match NIC.lock().as_mut().filter(|_| is_up()).map(|nic| nic.tx_idle()) {
            Some(true) => return true,
            Some(false) => {}
            None => return false,
        }
        if monotonic_ns() > deadline {
            return false;
        }
        core::hint::spin_loop();
    }
}

fn irq_word() -> Option<&'static AtomicU32> {
    pci::irq_seq_word(IRQ.load(Ordering::Acquire))
}

/// Receive interrupt sequence counter: read before `recv()`, then pass to `wait_rx()`.
pub fn rx_seq() -> u32 {
    irq_word().map_or(0, |word| word.load(Ordering::Acquire))
}

/// Sleeps until an interrupt increments the sequence counter past `seq`, or `timeout_ns` elapses.
pub fn wait_rx(seq: u32, timeout_ns: u64) {
    if let Some(word) = irq_word() {
        futex_wait(word, seq, Some(timeout_ns));
    }
}

/// Lock-free kexec quiesce: stops RX/TX/IRQs through BAR0 MMIO alone so kexec never deadlocks
/// even if another parked core held `NIC`'s spinlock.
pub fn quiesce() {
    UP.store(false, Ordering::Release);
    let base = BASE.swap(0, Ordering::AcqRel);
    if base != 0 {
        if let Some(family) = decode_family(FAMILY.load(Ordering::Acquire)) {
            // SAFETY: `base` came from `pci::map_bar(index, 0, false)` and was verified against
            // `spec.min_bar0_len`; `FAMILY` was published with `Release` before `BASE`.
            IntelNic::<BarMmio, KDmaBuf>::halt(family, &unsafe { BarMmio::new(base) }, &SpinClock);
        }
    }
}
