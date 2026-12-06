//! The 2.5 GbE NIC (`10ec:8125`): raw Ethernet frames in and out, with the functions of
//! `virtio_net`. The logic is `makepad_os_core::r8125`; this file finds the function on the
//! PCIe bus, gives the logic its registers, its memory and its interrupt, and keeps the one
//! instance.
//!
//! The interrupt is the function's MSI-X message 0 on the boot core: the generic handler
//! counts and wakes, and the thread that receives acknowledges the chip in `recv`.
//!
//! Cost per frame: one copy (at most 1514 bytes) and, for a send, one register write; no
//! allocation and no sleep in `send` or `recv`. A frame `send` could not take is counted and
//! the sender repeats it.

use super::mmio::{BarMmio, KClock, KDma, KDmaBuf};
use super::pci;
use crate::arch::x86_64::time::monotonic_ns;
use crate::arch::x86_64::KLock;
use crate::sched::futex::futex_wait;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
#[cfg(feature = "selftest")]
use makepad_os_core::abi::BootInfo;
use makepad_os_core::drv::Clock;
use makepad_os_core::hal::HalError;
use makepad_os_core::r8125::{halt, xid, Link, Nic, INTR_LINK_CHG, INTR_SYS_ERR, MMIO_LEN};

const CLASS_NETWORK: u8 = 0x02;
const SUBCLASS_ETHERNET: u8 = 0x00;
const VENDOR: u16 = 0x10EC;
const DEVICE: u16 = 0x8125;
/// The register block.
const BAR: u8 = 2;

static NIC: KLock<Option<Nic<BarMmio, KDmaBuf>>> = KLock::new(None);
static UP: AtomicBool = AtomicBool::new(false);
/// The register block's kernel address while the chip may run, 0 otherwise: `quiesce` stops
/// the chip through it, without the lock the `Nic` lives under.
static BASE: AtomicU64 = AtomicU64::new(0);
/// Link changes the chip reported by its interrupt.
static LINK_EVENTS: AtomicU32 = AtomicU32::new(0);
/// The link was already up when `init` looked (after a kexec the PHY keeps its link).
static LINK_UP_AT_INIT: AtomicBool = AtomicBool::new(false);
/// The interrupt handle whose count is the receive counter; `u32::MAX` without a NIC.
static IRQ: AtomicU32 = AtomicU32::new(u32::MAX);
static MAC: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
/// Frames `send` could not take: the device held every transmit descriptor, or the frame was
/// too long.
pub static TX_DROPPED: AtomicU64 = AtomicU64::new(0);

/// The clock of the two moments nothing may sleep: before the chip has an interrupt, and a
/// kexec, which stops the chip with interrupts off.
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

fn find() -> Option<u32> {
    (0..pci::count()).map_while(|nth| pci::find_class(CLASS_NETWORK, SUBCLASS_ETHERNET, None, nth)).find(|&index| pci::info(index).is_ok_and(|d| d.vendor_id == VENDOR && d.device_id == DEVICE))
}

fn print_link(link: Link) {
    if link.up {
        kprintln!("[r8125] link up, {} Mb/s {} duplex", link.mbps, if link.full_duplex { "full" } else { "half" });
    } else {
        kprintln!("[r8125] link down");
    }
}

/// Finds and starts the NIC. Returns its MAC address; `NotFound` on a machine without one.
///
/// The chip is silenced before it may master the bus: whatever ring addresses the firmware
/// left in it are gone before it can use them. `init` does not wait for the link: it says
/// what the link is when the chip is up, and a link that comes later is said by `recv`, from
/// the chip's link interrupt.
pub fn init() -> Result<[u8; 6], HalError> {
    let index = find().ok_or(HalError::NotFound)?;
    pci::enable_device(index, true, false)?;
    let (base, size) = pci::map_bar(index, BAR, false)?;
    if size < MMIO_LEN {
        return Err(HalError::Unsupported);
    }
    // SAFETY: BAR2 as `map_bar` mapped it, uncached and for good, at least `MMIO_LEN` long.
    let mmio = unsafe { BarMmio::new(base) };
    halt(&mmio, &SpinClock)?;
    pci::enable_device(index, true, true)?;
    // From here the chip may run: a kexec stops it through `BASE`.
    BASE.store(base, Ordering::Release);
    let started = pci::enable_irq(index, 0).and_then(|handle| {
        let word = pci::irq_seq_word(handle).ok_or(HalError::Io)?;
        let nic = Nic::start(mmio, &mut KDma, &KClock::new(word)).inspect_err(|&e| {
            if e == HalError::Unsupported {
                kprintln!("[r8125] chip XID {:#05x} is not one this driver knows", xid(&mmio));
            }
        })?;
        Ok((handle, nic))
    });
    let (handle, nic) = match started {
        Ok(started) => started,
        Err(e) => {
            // The chip is not driven: it is silenced again (a start that failed half way may
            // have left a direction on), and the function gives back bus mastering and its
            // interrupt.
            BASE.store(0, Ordering::Release);
            let _ = halt(&mmio, &SpinClock);
            let _ = pci::stop_device(index);
            return Err(e);
        }
    };
    let (mac, link) = (nic.mac(), nic.link());
    MAC[0].store(u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]), Ordering::Relaxed);
    MAC[1].store(u32::from_le_bytes([mac[4], mac[5], 0, 0]), Ordering::Relaxed);
    IRQ.store(handle, Ordering::Release);
    LINK_UP_AT_INIT.store(link.up, Ordering::Release);
    *NIC.lock() = Some(nic);
    UP.store(true, Ordering::Release);
    kprintln!("[r8125] function {} XID {:#05x} started", index, xid(&mmio));
    print_link(link);
    Ok(mac)
}

pub fn is_up() -> bool {
    UP.load(Ordering::Acquire)
}

pub fn mac() -> [u8; 6] {
    let (a, b) = (MAC[0].load(Ordering::Relaxed).to_le_bytes(), MAC[1].load(Ordering::Relaxed).to_le_bytes());
    [a[0], a[1], a[2], a[3], b[0], b[1]]
}

/// Sends one Ethernet frame. `false` when the NIC took none (it holds every transmit
/// descriptor, or the frame is too long): the frame is counted and the sender repeats it.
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
        kprintln!("[r8125] tx_dropped={}: the transmit ring is full or a frame was too long", dropped);
    }
    false
}

/// The next received frame, copied into `out` (longer frames are cut). Never waits. When
/// there is none the chip's interrupt status was acknowledged; a link change or a bus error
/// it held is said on the console.
pub fn recv(out: &mut [u8]) -> Option<usize> {
    let (events, link) = {
        let mut guard = NIC.lock();
        let nic = guard.as_mut().filter(|_| is_up())?;
        if let Some(len) = nic.recv(out) {
            return Some(len);
        }
        (nic.take_events(), nic.link())
    };
    if events & INTR_LINK_CHG != 0 {
        LINK_EVENTS.fetch_add(1, Ordering::Relaxed);
        print_link(link);
    }
    if events & INTR_SYS_ERR != 0 {
        kprintln!("[r8125] the chip reported a bus error");
    }
    None
}

/// Waits, spinning, until the NIC has sent every frame it was given, or `timeout_ns`.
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

/// The receive counter: read it, look for frames with `recv`, then `wait_rx` on the value.
pub fn rx_seq() -> u32 {
    irq_word().map_or(0, |word| word.load(Ordering::Acquire))
}

/// Sleeps until a frame may have arrived after `seq` was read, or the timeout.
pub fn wait_rx(seq: u32, timeout_ns: u64) {
    if let Some(word) = irq_word() {
        futex_wait(word, seq, Some(timeout_ns));
    }
}

/// Stops the NIC (kexec): nothing of its touches memory afterwards. Runs with interrupts off
/// and every other core parked, so it takes no lock (a core parked inside `NIC`'s would hang
/// it) and never sleeps: the chip is stopped through its registers alone.
pub fn quiesce() {
    UP.store(false, Ordering::Release);
    let base = BASE.swap(0, Ordering::AcqRel);
    if base != 0 {
        // SAFETY: the address `init` got from `map_bar` and checked against `MMIO_LEN`.
        // A chip that does not finish its reset still has both directions off and its mask
        // empty; `pci::quiesce` takes bus mastering away next.
        let _ = halt(&unsafe { BarMmio::new(base) }, &SpinClock);
    }
}

/// The driver's self-test on the machine's own NIC: `None` without one.
///
/// On any machine: the station address is a unicast one, and nothing was dropped on send or
/// skipped on receive. Under the test monitor, whose gateway answers, also what the VirtIO
/// device's tests check: the gateway's ARP reply and echo reply come back within 2 s; and on a
/// trial boot from a disk, the host's Ping, ReadPstore, source patch (this kernel's own image,
/// compared byte for byte) and CommitSlot all arrive through the NIC.
#[cfg(feature = "selftest")]
pub fn selftest(bi: &BootInfo) -> Option<bool> {
    if !is_up() {
        return None;
    }
    let result = selftest_run(bi);
    if let Err(why) = result {
        kprintln!("[r8125] self-test: {}", why);
    }
    let (rx_bad, link) = NIC.lock().as_ref().map_or((0, Link::default()), |nic| (nic.rx_bad(), nic.link()));
    // Two lines: the second is the one the NIC's own gate has always read.
    kprintln!("[r8125] self-test: link_events={}", LINK_EVENTS.load(Ordering::Relaxed));
    kprintln!("[r8125] self-test: link_mbps={} tx_dropped={} rx_bad={}", link.mbps, TX_DROPPED.load(Ordering::Relaxed), rx_bad);
    Some(result.is_ok())
}

#[cfg(feature = "selftest")]
fn selftest_run(bi: &BootInfo) -> Result<(), &'static str> {
    use crate::net_safe;
    use makepad_os_core::abi::{BOOT_FLAG_KVM, BOOT_FLAG_TRIAL_BOOT, NET_GUEST_MAC, NET_SAFE_UDP_PORT};
    use makepad_os_core::ota::OtaStatus;

    const HOST_WAIT_NS: u64 = 30_000_000_000;
    /// How long the monitor's PHY may take to negotiate its link.
    const LINK_WAIT_NS: u64 = 10_000_000_000;
    fn wait_until(timeout_ns: u64, mut done: impl FnMut() -> bool) -> bool {
        static NEVER: AtomicU32 = AtomicU32::new(0);
        let deadline = monotonic_ns().saturating_add(timeout_ns);
        while !done() {
            if monotonic_ns() > deadline {
                return false;
            }
            futex_wait(&NEVER, 0, Some(2_000_000));
        }
        true
    }
    let check = |ok: bool, why: &'static str| if ok { Ok(()) } else { Err(why) };

    let mac = mac();
    check(mac != [0; 6] && mac[0] & 1 == 0, "the station address is not a unicast address")?;
    if bi.boot_flags & BOOT_FLAG_KVM != 0 {
        let stats = &net_safe::STATS;
        check(mac == NET_GUEST_MAC, "the station address is not the monitor's guest address")?;
        // `init` did not wait for the link: it comes when the PHY has negotiated it, and the
        // receive path says so from the chip's link interrupt.
        check(wait_until(LINK_WAIT_NS, || NIC.lock().as_ref().is_some_and(|nic| nic.link().up)), "no link came up in 10 s")?;
        check(
            LINK_UP_AT_INIT.load(Ordering::Acquire) || wait_until(2_000_000_000, || LINK_EVENTS.load(Ordering::Relaxed) != 0),
            "the link came up after the start, but the chip's link interrupt never reported it",
        )?;
        let (arp0, echo0) = (stats.arp_replies.load(Ordering::Acquire), stats.echo_replies.load(Ordering::Acquire));
        check(net_safe::probe_gateway(), "the ARP request or the ping could not be sent")?;
        check(
            wait_until(2_000_000_000, || stats.arp_replies.load(Ordering::Acquire) > arp0 && stats.echo_replies.load(Ordering::Acquire) > echo0),
            "the gateway's ARP reply and echo reply did not both arrive in 2 s",
        )?;
        kprintln!("[r8125] self-test: the gateway answered ARP and ping");
        if bi.boot_flags & BOOT_FLAG_TRIAL_BOOT != 0 && super::virtio_blk::is_up() {
            net_safe::attach_patch_consumer().map_err(|_| "the patch queue got no memory")?;
            kprintln!("[r8125-test] waiting for Ping, ReadPstore, a source patch and CommitSlot on UDP port {}", NET_SAFE_UDP_PORT);
            // The host pushes this kernel's own image: hundreds of full frames through the
            // receive ring, each acknowledged through the transmit ring.
            let image = unsafe { core::slice::from_raw_parts(crate::mm::phys_to_virt(bi.kernel_elf_phys), bi.kernel_elf_len as usize) };
            let mut buf = alloc::vec::Vec::new();
            buf.try_reserve_exact(image.len() + 4096).map_err(|_| "no memory for the source patch")?;
            buf.resize(image.len() + 4096, 0u8);
            let patch = net_safe::take_patch(&mut buf, HOST_WAIT_NS).ok_or("no source patch arrived in 30 s")?;
            check(patch.source == image, "the source patch differs from the kernel image it is a copy of")?;
            check(net_safe::send_ack(&patch.peer, OtaStatus::Ok, patch.seq, patch.source.len() as u32), "the patch could not be acknowledged")?;
            check(wait_until(HOST_WAIT_NS, || stats.commits.load(Ordering::Acquire) != 0), "no CommitSlot arrived in 30 s")?;
            check(stats.pings.load(Ordering::Acquire) != 0 && stats.pstore_reads.load(Ordering::Acquire) != 0, "the host's Ping or ReadPstore did not arrive")?;
            kprintln!("[r8125] self-test: Ping, ReadPstore, a {} byte source patch and CommitSlot arrived", image.len());
        }
    }
    check(TX_DROPPED.load(Ordering::Relaxed) == 0, "frames were dropped on send")?;
    check(NIC.lock().as_ref().is_some_and(|nic| nic.rx_bad() == 0), "received frames were skipped as bad")?;
    Ok(())
}
