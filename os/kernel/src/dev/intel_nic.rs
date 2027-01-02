//! Intel PCIe Ethernet NICs (`igc` 2.5GbE I225/I226 and `e1000e` 1GbE 82574L + PCH I217/I218/I219):
//! raw Ethernet frames in and out, mirroring `r8125.rs` and `virtio_net.rs`.
//!
//! All register/descriptor logic lives in the `#![deny(unsafe_code)]` crate `intel_nic`; this
//! thin kernel shim finds the PCIe function, maps BAR0 uncached, binds DMA and the single
//! MSI-X/MSI interrupt to a worker core, and exposes a lock-free `quiesce()` for kexec.

use super::mmio::{BarMmio, KClock, KDma, KDmaBuf};
use super::pci;
use crate::arch::x86_64::time::monotonic_ns;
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

static UP: AtomicBool = AtomicBool::new(false);
/// The link's speed as the service thread last read it, 0 without a link.
static LINK_MBPS: AtomicU32 = AtomicU32::new(0);
/// Encoded `IntelFamily` written with `Release` BEFORE `BASE` so lock-free `quiesce()` never
/// observes `BASE != 0` with an uninitialized family.
static FAMILY: AtomicU8 = AtomicU8::new(FAMILY_NONE);
/// BAR0 kernel virtual address while the controller may run, 0 otherwise: `quiesce()` stops
/// the chip through it without touching the service thread's queues.
static BASE: AtomicU64 = AtomicU64::new(0);
/// Interrupt handle whose counter wakes the NIC service, or `u32::MAX`.
static IRQ: AtomicU32 = AtomicU32::new(u32::MAX);
static MAC: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];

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

    let started = pci::enable_irq_on(index, 0, pci::Affinity::Worker).and_then(|handle| {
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
    LINK_MBPS.store(u32::from(link.speed_mbps), Ordering::Release);
    super::net::publish(super::net::Device::Intel(nic));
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

pub fn link_mbps() -> u32 {
    LINK_MBPS.load(Ordering::Acquire)
}

pub fn mac() -> [u8; 6] {
    let (a, b) = (
        MAC[0].load(Ordering::Relaxed).to_le_bytes(),
        MAC[1].load(Ordering::Relaxed).to_le_bytes(),
    );
    [a[0], a[1], a[2], a[3], b[0], b[1]]
}

/// The RX empty path already acknowledged the device and rechecked the descriptor.
pub(super) fn events(nic: &IntelNic<BarMmio, KDmaBuf>) {
    if nic.take_latched_events().link_change {
        let link = nic.link();
        LINK_MBPS.store(u32::from(link.speed_mbps), Ordering::Release);
        print_link(link);
    }
}

pub(super) fn irq_word() -> Option<&'static AtomicU32> {
    pci::irq_seq_word(IRQ.load(Ordering::Acquire))
}

/// Quiesce through BAR0 alone. The service thread may already be parked.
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
