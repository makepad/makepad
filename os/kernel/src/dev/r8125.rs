//! The 2.5 GbE NIC (`10ec:8125`): raw Ethernet frames in and out, with the functions of
//! `virtio_net`. The logic is `makepad_os_core::r8125`; this file finds the function on the
//! PCIe bus, gives the logic its registers, memory and interrupt, then transfers it to the
//! NIC service thread.
//!
//! The interrupt is the function's MSI-X message 0 on a worker core (the boot core on a machine
//! with one): the generic handler counts and wakes, and the thread that receives acknowledges the chip in `recv`.
//!
//! Cost per frame: one copy (at most 1514 bytes) and, for a send, one register write; no
//! allocation and no sleep in `send` or `recv`. The owner retains a frame on backpressure.

use super::mmio::{BarMmio, KClock, KDma, KDmaBuf};
use super::pci;
use crate::arch::x86_64::time::monotonic_ns;
#[cfg(feature = "selftest")]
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

static UP: AtomicBool = AtomicBool::new(false);
/// The register block's kernel address while the chip may run, 0 otherwise: `quiesce` stops
/// the chip through it without touching the service thread's queues.
static BASE: AtomicU64 = AtomicU64::new(0);
// Self-tests run on a different thread. They see published counters only.
#[cfg(feature = "selftest")]
static LINK_EVENTS: AtomicU32 = AtomicU32::new(0);
#[cfg(feature = "selftest")]
static LINK_UP_AT_INIT: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "selftest")]
static LINK_UP: AtomicBool = AtomicBool::new(false);
/// The link's speed as the service thread last read it, 0 without a link.
static LINK_MBPS: AtomicU32 = AtomicU32::new(0);
#[cfg(feature = "selftest")]
static RX_BAD: AtomicU64 = AtomicU64::new(0);
/// Interrupt handle whose counter wakes the NIC service, or `u32::MAX`.
static IRQ: AtomicU32 = AtomicU32::new(u32::MAX);
static MAC: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];

pub struct Driver {
    pub(super) nic: Nic<BarMmio, KDmaBuf>,
    link: Link,
    resume_rx_ns: Option<u64>,
}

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
    let stage = |name| move |e: &HalError| kprintln!("[r8125] {} failed: {:?}", name, e);
    pci::enable_device(index, true, false).inspect_err(stage("PCI memory decode"))?;
    let (base, size) = pci::map_bar(index, BAR, false).inspect_err(stage("BAR2"))?;
    if size < MMIO_LEN {
        return Err(HalError::Unsupported);
    }
    // SAFETY: BAR2 as `map_bar` mapped it, uncached and for good, at least `MMIO_LEN` long.
    let mmio = unsafe { BarMmio::new(base) };
    halt(&mmio, &SpinClock).inspect_err(stage("reset"))?;
    pci::enable_device(index, true, true).inspect_err(stage("bus mastering"))?;
    // From here the chip may run: a kexec stops it through `BASE`.
    BASE.store(base, Ordering::Release);
    let started = pci::enable_irq_on(index, 0, pci::Affinity::Worker).inspect_err(stage("MSI")).and_then(|handle| {
        let word = pci::irq_seq_word(handle).ok_or(HalError::Io)?;
        let nic = Nic::start(mmio, &mut KDma, &KClock::new(word)).inspect_err(|&e| {
            kprintln!("[r8125] chip XID {:#05x} startup failed: {:?}", xid(&mmio), e);
        })?;
        Ok((handle, nic))
    });
    let (handle, mut nic) = match started {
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
    let phy = nic.phy_setup();
    MAC[0].store(u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]), Ordering::Relaxed);
    MAC[1].store(u32::from_le_bytes([mac[4], mac[5], 0, 0]), Ordering::Relaxed);
    IRQ.store(handle, Ordering::Release);
    LINK_MBPS.store(u32::from(link.mbps), Ordering::Release);
    #[cfg(feature = "selftest")]
    {
        LINK_UP_AT_INIT.store(link.up, Ordering::Release);
        LINK_UP.store(link.up, Ordering::Release);
    }
    nic.enable_moderation();
    super::net::publish(super::net::Device::Realtek(Driver { nic, link, resume_rx_ns: None }));
    UP.store(true, Ordering::Release);
    kprintln!("[r8125] function {} XID {:#05x} started", index, xid(&mmio));
    kprintln!("[r8125] PHY BMCR={:x?} advertisement={:x?} timeouts={}", phy.bmcr, phy.advertisement, phy.timeouts);
    print_link(link);
    Ok(mac)
}

pub fn is_up() -> bool {
    UP.load(Ordering::Acquire)
}

pub fn link_mbps() -> u32 {
    LINK_MBPS.load(Ordering::Acquire)
}

impl Driver {
    pub(super) fn report_status(&mut self) {
        let nic = &mut self.nic;
        let phy = nic.phy_setup();
        let (tx, rx, cmd, isr) = nic.queue_status();
        let mac = nic.mac_state();
        let seq = irq_word().map_or(0, |w| w.load(Ordering::Acquire));
        print_link(self.link);
        kprintln!("[r8125] PHY {:x?}, timeouts {}, RX errors {}, TX refused {}",
            phy.bmcr, phy.timeouts, nic.rx_bad(), super::net::TX_REFUSED.load(Ordering::Relaxed));
        kprintln!("[r8125] RX {} TX {} idle {} service events {} cmd {:#x} ISR {:#x}", rx, tx, nic.tx_idle(), seq, cmd, isr);
        kprintln!("[r8125] MAC start {:#x} rings {} gated {} TxCfg {:#x} RxCfg {:#x}",
            mac.start_cmd, mac.rings_match, mac.gated, mac.tx_config, mac.rx_config);
    }

    /// The first frame opens a fixed coalescing interval. Traffic never extends
    /// the deadline. Link changes and TX pressure still interrupt during it.
    pub(super) fn recv(&mut self, out: &mut [u8]) -> Option<usize> {
        let len = self.nic.recv(out);
        if len.is_some() && self.resume_rx_ns.is_none() {
            self.nic.moderate_rx(true);
            self.resume_rx_ns = Some(monotonic_ns().saturating_add(64_000));
        }
        let events = self.nic.take_events();
        if events & INTR_LINK_CHG != 0 {
            self.link = self.nic.link();
            LINK_MBPS.store(u32::from(self.link.mbps), Ordering::Release);
            #[cfg(feature = "selftest")]
            {
                LINK_EVENTS.fetch_add(1, Ordering::Relaxed);
                LINK_UP.store(self.link.up, Ordering::Release);
            }
            print_link(self.link);
        }
        if events & INTR_SYS_ERR != 0 {
            kprintln!("[r8125] the chip reported a bus error");
        }
        #[cfg(feature = "selftest")]
        RX_BAD.store(self.nic.rx_bad(), Ordering::Release);
        len
    }

    /// Re-enable before looking at the ring so a frame arriving while masked
    /// cannot be stranded even if the device does not retrigger a pending MSI.
    pub(super) fn begin_batch(&mut self) -> Option<u64> {
        if self.resume_rx_ns.is_some_and(|at| monotonic_ns() >= at) {
            self.nic.moderate_rx(false);
            self.resume_rx_ns = None;
        }
        self.resume_rx_ns
    }
}

pub(super) fn report_missing() {
    kprintln!("[r8125] PCI devices {}  Ethernet function {:?}  DMA usable {}",
        pci::count(), find(), crate::mm::dma::usable());
}

pub fn mac() -> [u8; 6] {
    let (a, b) = (MAC[0].load(Ordering::Relaxed).to_le_bytes(), MAC[1].load(Ordering::Relaxed).to_le_bytes());
    [a[0], a[1], a[2], a[3], b[0], b[1]]
}

pub(super) fn irq_word() -> Option<&'static AtomicU32> {
    pci::irq_seq_word(IRQ.load(Ordering::Acquire))
}

/// Stops the NIC through its registers alone with interrupts off and all other cores parked.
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
    let rx_bad = RX_BAD.load(Ordering::Acquire);
    // Two lines: the second is the one the NIC's own gate has always read.
    kprintln!("[r8125] self-test: link_events={}", LINK_EVENTS.load(Ordering::Relaxed));
    kprintln!("[r8125] self-test: link_mbps={} tx_dropped={} rx_bad={}", LINK_MBPS.load(Ordering::Acquire), super::net::TX_REFUSED.load(Ordering::Relaxed), rx_bad);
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
        check(wait_until(LINK_WAIT_NS, || LINK_UP.load(Ordering::Acquire)), "no link came up in 10 s")?;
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
    check(super::net::TX_REFUSED.load(Ordering::Relaxed) == 0, "the NIC refused a transmit descriptor")?;
    check(net_safe::STATS.replies_dropped.load(Ordering::Relaxed) == 0, "frames were dropped on send")?;
    check(RX_BAD.load(Ordering::Acquire) == 0, "received frames were skipped as bad")?;
    Ok(())
}
