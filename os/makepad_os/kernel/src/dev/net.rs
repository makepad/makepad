//! The network device the kernel sends and receives raw Ethernet frames on: the VirtIO device
//! when it came up, else the 2.5 GbE NIC or the Intel NIC. `dev::init` picks once; the
//! safe-mode responder and the image's network calls go through here and never name a driver.
//! A machine with none of them uses a USB Ethernet adapter (CDC-ECM / CDC-NCM): it may be
//! plugged in and out at any time, and the calls answer as a device without a link while
//! none is there.
//!
//! Cost per call: one atomic load and a branch on top of the driver's own.

use super::{intel_nic, r8125, virtio_net, xhci::UsbPlatform};
use makepad_os_usb_class as usb;
use core::sync::atomic::{AtomicU8, Ordering};

pub(super) const NONE: u8 = 0;
pub(super) const VIRTIO: u8 = 1;
pub(super) const R8125: u8 = 2;
pub(super) const INTEL: u8 = 3;
/// A USB Ethernet adapter, whenever one is plugged in.
pub(super) const USB_ETH: u8 = 4;

static ACTIVE: AtomicU8 = AtomicU8::new(NONE);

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

pub fn mac() -> [u8; 6] {
    match active() {
        VIRTIO => virtio_net::mac(),
        R8125 => r8125::mac(),
        INTEL => intel_nic::mac(),
        USB_ETH => usb::net_mac::<UsbPlatform>(),
        _ => [0; 6],
    }
}

/// Sends one Ethernet frame. `false` when the device took none (its transmit buffers are all
/// out, the frame is too long, or there is no device): a datagram protocol's sender repeats.
pub fn send(frame: &[u8]) -> bool {
    match active() {
        VIRTIO => virtio_net::send(frame),
        R8125 => r8125::send(frame),
        INTEL => intel_nic::send(frame),
        USB_ETH => usb::net_send::<UsbPlatform>(frame),
        _ => false,
    }
}

/// The next received frame, copied into `out` (longer frames are cut). Never waits.
pub fn recv(out: &mut [u8]) -> Option<usize> {
    match active() {
        VIRTIO => virtio_net::recv(out),
        R8125 => r8125::recv(out),
        INTEL => intel_nic::recv(out),
        USB_ETH => usb::net_recv::<UsbPlatform>(out),
        _ => None,
    }
}

/// Waits until the device has sent every frame it was given, or `timeout_ns`. For the last
/// frame before a reset (a kexec, a reboot).
pub fn drain_tx(timeout_ns: u64) -> bool {
    match active() {
        VIRTIO => virtio_net::drain_tx(timeout_ns),
        R8125 => r8125::drain_tx(timeout_ns),
        INTEL => intel_nic::drain_tx(timeout_ns),
        // Queued frames go out on the controller thread; a kexec stops it with them.
        USB_ETH => false,
        _ => false,
    }
}

/// The receive counter: read it, look for frames with `recv`, then `wait_rx` on the value.
pub fn rx_seq() -> u32 {
    match active() {
        VIRTIO => virtio_net::rx_seq(),
        R8125 => r8125::rx_seq(),
        INTEL => intel_nic::rx_seq(),
        USB_ETH => usb::net_rx_seq(),
        _ => 0,
    }
}

/// Sleeps until a frame may have arrived after `seq` was read, or the timeout.
pub fn wait_rx(seq: u32, timeout_ns: u64) {
    match active() {
        VIRTIO => virtio_net::wait_rx(seq, timeout_ns),
        R8125 => r8125::wait_rx(seq, timeout_ns),
        INTEL => intel_nic::wait_rx(seq, timeout_ns),
        USB_ETH => usb::net_wait_rx::<UsbPlatform>(seq, timeout_ns),
        _ => {}
    }
}
