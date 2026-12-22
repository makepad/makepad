//! The network device the kernel sends and receives raw Ethernet frames on: the VirtIO device
//! when it came up, else the 2.5 GbE NIC or the Intel NIC. `dev::init` picks once; the
//! safe-mode responder and the image's network calls go through here and never name a driver.
//! A machine with none of them uses a USB Ethernet adapter (CDC-ECM / CDC-NCM): it may be
//! plugged in and out at any time, and the calls answer as a device without a link while
//! none is there.
//!
//! The service thread owns the PCIe descriptor rings after a single boot-time handoff.

use super::{intel_nic, r8125, virtio_net, xhci::UsbPlatform};
use super::mmio::{BarMmio, KDmaBuf};
use crate::arch::x86_64::{KLock, time::monotonic_ns};
use crate::sched::futex::{futex_wait, futex_wake};
use ::intel_nic::IntelNic;
use makepad_os_usb_class as usb;
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

pub(super) const NONE: u8 = 0;
pub(super) const VIRTIO: u8 = 1;
pub(super) const R8125: u8 = 2;
pub(super) const INTEL: u8 = 3;
/// A USB Ethernet adapter, whenever one is plugged in.
pub(super) const USB_ETH: u8 = 4;

static ACTIVE: AtomicU8 = AtomicU8::new(NONE);
/// Includes transient refusals, even if a subsequent retry succeeds.
pub(super) static TX_REFUSED: AtomicU64 = AtomicU64::new(0);

/// Names the device every later call goes to. `dev::init` calls it once, before anything
/// sends or receives.
pub(super) fn select(backend: u8) {
    ACTIVE.store(backend, Ordering::Release);
}

fn active() -> u8 {
    ACTIVE.load(Ordering::Acquire)
}

pub fn is_up() -> bool {
    match active() {
        VIRTIO => virtio_net::is_up(),
        R8125 => r8125::is_up(),
        INTEL => intel_nic::is_up(),
        USB_ETH => usb::net_is_up::<UsbPlatform>(),
        _ => false,
    }
}

/// USB Ethernet can appear after boot. Start its owner in time to receive
/// the registry's attach notification, even with no adapter yet present.
pub fn service_enabled() -> bool {
    if active() == USB_ETH { !cfg!(feature = "ethernet-recovery") } else { is_up() }
}

pub fn mac() -> [u8; 6] {
    match active() {
        VIRTIO => virtio_net::mac(),
        R8125 => r8125::mac(),
        INTEL => intel_nic::mac(),
        USB_ETH => usb::net_mac::<UsbPlatform>(),
        _ => [0; 6],
    }
}

/// The link's speed in Mbit/s; 0 without a link, or from a USB adapter, which does not say.
pub fn link_mbps() -> u32 {
    match active() {
        // A VirtIO link has no wire: frames move as fast as the host takes them.
        VIRTIO => 10_000,
        R8125 => r8125::link_mbps(),
        INTEL => intel_nic::link_mbps(),
        _ => 0,
    }
}

pub enum Device {
    Virtio,
    Realtek(r8125::Driver),
    Intel(IntelNic<BarMmio, KDmaBuf>),
    Usb,
}

static HANDOFF: KLock<Option<Device>> = KLock::new(None);

pub(super) fn publish(device: Device) {
    *HANDOFF.lock() = Some(device);
}

impl Device {
    pub fn take() -> Option<Self> {
        match active() {
            VIRTIO => Some(Self::Virtio),
            R8125 | INTEL => HANDOFF.lock().take(),
            USB_ETH => Some(Self::Usb),
            _ => None,
        }
    }

    /// The caller retains the frame until a descriptor is available.
    pub fn send(&mut self, frame: &[u8]) -> bool {
        let sent = match self {
            Self::Virtio => virtio_net::send(frame),
            Self::Realtek(driver) => driver.nic.send(frame),
            Self::Intel(nic) => nic.send(frame),
            Self::Usb => usb::net_send::<UsbPlatform>(frame),
        };
        if !sent { TX_REFUSED.fetch_add(1, Ordering::Relaxed); }
        sent
    }

    /// Resume masked RX interrupts before inspecting the rings. Returns the
    /// absolute deadline for re-enabling interrupts if they are still masked.
    pub fn begin_batch(&mut self) -> Option<u64> {
        match self {
            Self::Realtek(driver) => driver.begin_batch(),
            _ => None,
        }
    }

    pub fn recv(&mut self, out: &mut [u8]) -> Option<usize> {
        match self {
            Self::Virtio => virtio_net::recv(out),
            Self::Realtek(driver) => driver.recv(out),
            Self::Intel(nic) => {
                let len = nic.recv(out);
                if len.is_none() {
                    intel_nic::events(nic);
                }
                len
            }
            Self::Usb => usb::net_recv::<UsbPlatform>(out),
        }
    }

    /// Reclaim completed descriptors before sleeping, or spin up to the
    /// specified deadline for the final acknowledgement before a reset.
    pub fn drain_tx(&mut self, timeout_ns: u64) {
        let deadline = monotonic_ns().saturating_add(timeout_ns);
        loop {
            let idle = match self {
                Self::Virtio => {
                    if timeout_ns != 0 { virtio_net::drain_tx(timeout_ns); }
                    return;
                }
                Self::Realtek(driver) => driver.nic.tx_idle(),
                Self::Intel(nic) => nic.tx_idle(),
                Self::Usb => return, // the USB controller thread sends these
            };
            if idle || timeout_ns == 0 || monotonic_ns() >= deadline {
                return;
            }
            core::hint::spin_loop();
        }
    }

    pub fn report_status(&mut self) {
        match self {
            Self::Realtek(driver) => driver.report_status(),
            _ => r8125::report_missing(),
        }
    }
}

fn service_word() -> Option<&'static AtomicU32> {
    match active() {
        R8125 => r8125::irq_word(),
        INTEL => intel_nic::irq_word(),
        USB_ETH => Some(&usb::registry::NET_SEQ),
        _ => None,
    }
}

/// A PCIe service has just one sleeper on its device's interrupt handle.
/// Publish TX work on that same generation so an enqueue between the last
/// check and futex_wait cannot be missed.
pub fn wake_service() {
    if let Some(word) = service_word() {
        word.fetch_add(1, Ordering::Release);
        futex_wake(word, 1);
    }
}

pub fn service_seq() -> u32 {
    match active() {
        VIRTIO => virtio_net::rx_seq(),
        _ => service_word().map_or(0, |w| w.load(Ordering::Acquire)),
    }
}

pub fn wait_service(seq: u32, timeout_ns: u64) {
    // VirtIO exposes only a private RX wait. Limit its TX latency while
    // continuing to wake on real device interrupts.
    const RX_ONLY_WAIT_NS: u64 = 500_000;
    match active() {
        VIRTIO => virtio_net::wait_rx(seq, timeout_ns.min(RX_ONLY_WAIT_NS)),
        _ => {
            if let Some(word) = service_word() {
                futex_wait(word, seq, Some(timeout_ns));
            }
        }
    }
}
