//! VirtIO network device: raw Ethernet frames in and out, nothing more.
//!
//! All buffers are the driver's own, allocated once at start: 32 receive and 16 transmit
//! buffers of 2 KiB. `recv` and `send` copy one frame and never allocate or sleep, so the
//! safe-mode responder can run on them alone.
//!
//! Cost per frame: one copy (at most 1514 bytes) and one device notification.

use super::{hook_irq, VirtioMmio};
use crate::arch::x86_64::apic::PlatformIrqController;
use crate::arch::x86_64::time::monotonic_ns;
use crate::arch::x86_64::RankedKLock;
use crate::mm::{self, phys_to_virt, PAGE_SIZE};
use crate::sched::futex::{futex_wait, futex_wake};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::abi::{BootInfo, NET_GUEST_MAC, VIRTIO_ID_NET};
use makepad_os_core::hal::{HalError, IrqController, PhysAddr};
use makepad_os_core::lockdep::rank;
use makepad_os_core::net_proto::ETH_MAX_FRAME;
use makepad_os_core::virtio::{
    driver_ack_interrupt, driver_negotiate, driver_reset, driver_set_queue, driver_start, reg, DescBuf, DriverQueue, MmioBus, NET_HDR_LEN, NET_QUEUE_RX, NET_QUEUE_TX,
    VIRTIO_NET_F_MAC,
};

const BUF_LEN: u64 = 2048;
const RX_BUFS: u64 = 32;
const TX_BUFS: u64 = 16;
const RX_ORDER: usize = 4; // 16 pages = 32 buffers
const TX_ORDER: usize = 3; // 8 pages = 16 buffers
const _: () = assert!(RX_BUFS * BUF_LEN == PAGE_SIZE << RX_ORDER && TX_BUFS * BUF_LEN == PAGE_SIZE << TX_ORDER);
const _: () = assert!(NET_HDR_LEN + ETH_MAX_FRAME <= BUF_LEN as usize);

struct Net {
    bus: VirtioMmio,
    rx: DriverQueue,
    tx: DriverQueue,
    rx_phys: u64,
    tx_phys: u64,
    /// Bit per transmit buffer the device does not hold.
    tx_free: u32,
}

static NET: RankedKLock<Option<Net>, { rank::IRQ_DEV }> = RankedKLock::new(None);
static UP: AtomicBool = AtomicBool::new(false);
static MMIO_BASE: AtomicU64 = AtomicU64::new(0);
static GSI: AtomicU32 = AtomicU32::new(u32::MAX);
static MAC: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
/// Counts interrupts; a thread waiting for a frame sleeps on it.
static RX_SEQ: AtomicU32 = AtomicU32::new(0);
/// Frames `send` could not take because the device held every transmit buffer.
pub static TX_DROPPED: AtomicU64 = AtomicU64::new(0);

#[cfg_attr(relax, makepad::irq_context)]
fn irq() {
    let base = MMIO_BASE.load(Ordering::Acquire);
    if base != 0 {
        driver_ack_interrupt(&VirtioMmio::at(base));
    }
    RX_SEQ.fetch_add(1, Ordering::AcqRel);
    futex_wake(&RX_SEQ, u32::MAX);
}

/// Finds and starts the network device. Returns its MAC address.
pub fn init(bi: &BootInfo) -> Result<[u8; 6], HalError> {
    let (bus, gsi) = VirtioMmio::find(bi, VIRTIO_ID_NET)?;
    let features = driver_negotiate(&bus, VIRTIO_ID_NET, VIRTIO_NET_F_MAC)?;
    let mut frames = [(PhysAddr(0), 0usize); 4];
    let mut have = 0;
    let started = (|| {
        for order in [0, 0, RX_ORDER, TX_ORDER] {
            frames[have] = (mm::alloc_zeroed_order(order).ok_or(HalError::OutOfMemory)?, order);
            have += 1;
        }
        let [rx_queue, tx_queue, rx_bufs, tx_bufs] = frames.map(|f| f.0 .0);
        let mut net = unsafe { Net { bus, rx: DriverQueue::bind(phys_to_virt(rx_queue)), tx: DriverQueue::bind(phys_to_virt(tx_queue)), rx_phys: rx_bufs, tx_phys: tx_bufs, tx_free: (1 << TX_BUFS) - 1 } };
        driver_set_queue(&bus, NET_QUEUE_RX, rx_queue)?;
        driver_set_queue(&bus, NET_QUEUE_TX, tx_queue)?;
        for i in 0..RX_BUFS {
            net.rx.add_chain(&[DescBuf { addr: rx_bufs + i * BUF_LEN, len: BUF_LEN as u32, device_writes: true }]).ok_or(HalError::Io)?;
        }
        MMIO_BASE.store(bus.base, Ordering::Release);
        hook_irq(gsi, irq)?;
        Ok(net)
    })();
    let net = match started {
        Ok(net) => net,
        Err(e) => {
            driver_reset(&bus);
            MMIO_BASE.store(0, Ordering::Release);
            for &(frame, order) in &frames[..have] {
                let _ = mm::free_order(frame, order);
            }
            return Err(e);
        }
    };
    let mut mac = NET_GUEST_MAC;
    if features & VIRTIO_NET_F_MAC != 0 {
        for (i, byte) in mac.iter_mut().enumerate() {
            *byte = bus.read_config8(i as u64);
        }
    }
    MAC[0].store(u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]), Ordering::Relaxed);
    MAC[1].store(u32::from_le_bytes([mac[4], mac[5], 0, 0]), Ordering::Relaxed);
    GSI.store(gsi, Ordering::Release);
    *NET.lock() = Some(net);
    driver_start(&bus);
    bus.write32(reg::QUEUE_NOTIFY, NET_QUEUE_RX);
    UP.store(true, Ordering::Release);
    Ok(mac)
}

pub fn is_up() -> bool {
    UP.load(Ordering::Acquire)
}

pub fn mac() -> [u8; 6] {
    let (a, b) = (MAC[0].load(Ordering::Relaxed).to_le_bytes(), MAC[1].load(Ordering::Relaxed).to_le_bytes());
    [a[0], a[1], a[2], a[3], b[0], b[1]]
}

/// Resets the device and masks its interrupt (kexec): the device forgets the receive buffers,
/// so it cannot write into memory the next kernel owns.
pub fn quiesce() {
    UP.store(false, Ordering::Release);
    let base = MMIO_BASE.swap(0, Ordering::AcqRel);
    if base != 0 {
        driver_reset(&VirtioMmio::at(base));
        PlatformIrqController.disable(GSI.load(Ordering::Acquire));
    }
}

/// The next received frame, copied into `out` (longer frames are cut). Its buffer goes straight
/// back to the device.
pub fn recv(out: &mut [u8]) -> Option<usize> {
    let mut guard = NET.lock();
    let net = guard.as_mut().filter(|_| is_up())?;
    let (head, written) = net.rx.pop_used()?;
    let addr = net.rx.desc_addr(head);
    let index = addr.wrapping_sub(net.rx_phys) / BUF_LEN;
    if addr < net.rx_phys || index >= RX_BUFS || addr % BUF_LEN != net.rx_phys % BUF_LEN {
        return Some(0); // not one of ours: a broken device, an empty frame to the caller
    }
    let len = (written as usize).min(BUF_LEN as usize).saturating_sub(NET_HDR_LEN).min(out.len());
    unsafe { core::ptr::copy_nonoverlapping(phys_to_virt(addr).add(NET_HDR_LEN), out.as_mut_ptr(), len) };
    net.rx.add_chain(&[DescBuf { addr, len: BUF_LEN as u32, device_writes: true }]);
    net.bus.write32(reg::QUEUE_NOTIFY, NET_QUEUE_RX);
    Some(len)
}

/// Sends one Ethernet frame. `false` when the device holds every transmit buffer (the frame is
/// dropped and counted; a datagram protocol's sender repeats) or the frame is too long.
pub fn send(frame: &[u8]) -> bool {
    let mut guard = NET.lock();
    let Some(net) = guard.as_mut().filter(|_| is_up()) else { return false };
    while let Some((head, _)) = net.tx.pop_used() {
        let index = net.tx.desc_addr(head).wrapping_sub(net.tx_phys) / BUF_LEN;
        if index < TX_BUFS {
            net.tx_free |= 1 << index;
        }
    }
    let index = u64::from(net.tx_free.trailing_zeros());
    if frame.len() > ETH_MAX_FRAME || index >= TX_BUFS {
        TX_DROPPED.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    let addr = net.tx_phys + index * BUF_LEN;
    unsafe {
        let buf = phys_to_virt(addr);
        buf.write_bytes(0, NET_HDR_LEN);
        core::ptr::copy_nonoverlapping(frame.as_ptr(), buf.add(NET_HDR_LEN), frame.len());
    }
    if net.tx.add_chain(&[DescBuf { addr, len: (NET_HDR_LEN + frame.len()) as u32, device_writes: false }]).is_none() {
        TX_DROPPED.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    net.tx_free &= !(1 << index);
    net.bus.write32(reg::QUEUE_NOTIFY, NET_QUEUE_TX);
    true
}

/// Waits, spinning, until the device has sent every frame it was given, or `timeout_ns`. For
/// the last frame before a reset (a kexec, a reboot): a reset drops what is still queued.
pub fn drain_tx(timeout_ns: u64) -> bool {
    let deadline = monotonic_ns() + timeout_ns;
    loop {
        {
            let mut guard = NET.lock();
            let Some(net) = guard.as_mut().filter(|_| is_up()) else { return false };
            while let Some((head, _)) = net.tx.pop_used() {
                let index = net.tx.desc_addr(head).wrapping_sub(net.tx_phys) / BUF_LEN;
                if index < TX_BUFS {
                    net.tx_free |= 1 << index;
                }
            }
            if net.tx_free == (1 << TX_BUFS) - 1 {
                return true;
            }
        }
        if monotonic_ns() > deadline {
            return false;
        }
        core::hint::spin_loop();
    }
}

/// The interrupt counter: read it, look for frames with `recv`, then `wait_rx` on the value.
pub fn rx_seq() -> u32 {
    RX_SEQ.load(Ordering::Acquire)
}

/// Sleeps until an interrupt arrives after `seq` was read, or the timeout.
pub fn wait_rx(seq: u32, timeout_ns: u64) {
    futex_wait(&RX_SEQ, seq, Some(timeout_ns));
}
