//! The RK3399 kernel's only Ethernet driver: the OTA responder and the raw bridge both send and
//! receive through its [`Gmac`]. The portable crate's `gmac` module supplies register names.
//!
//! A DWMAC1000 polled while there is work, and asleep on its interrupt while there is none
//! ([`Gmac::arm_irq`]). Descriptor words and packet buffers use a single Normal-NC mapping.
//! Only DMA owns a descriptor with OWN set. The CPU publishes OWN after every other store.
#[cfg(not(test))]
use super::{dho900_hw::DeviceLine, mm_heap, mmu, rk3399_boot::{soc_mmio, PhysMmio}};
#[cfg(not(test))]
use makepad_os_core::drv::{irq::Progress, resources::Generation};
#[cfg(test)]
extern crate alloc;
#[cfg(test)]
use std::println as kprintln;
#[cfg(test)]
type PhysMmio = makepad_os_rk3399_soc::mmio::MockMmio<tests::MacPhy>;
/// The kernel's interrupt routes, tested here with this card's line: the kernel proper has no
/// host build.
#[cfg(test)]
#[path = "../../../../drv/irq.rs"]
mod irq;
#[cfg(test)]
use tests::kernel::{now_ns, record, timer};
use makepad_os_core::arm64::GmacDesc;
use makepad_os_rk3399_soc::{
    cru_grf::{hiword, CRU_BASE, CRU_CLKGATE_CON0, CRU_CLKSEL_CON0, CRU_SOFTRST_CON0, GRF_BASE},
    gpio::{dho900::GMAC_PHY_RESET, Gpio},
    mmio::{poll_until, MmioSpace},
};
use rk3399_net_usb::gmac::{bits, mii};

const MAC: u64 = 0xfe30_0000;
const GPIO3A_IOMUX: u64 = GRF_BASE + 0xe010;
const GPIO3B_IOMUX: u64 = GRF_BASE + 0xe014;
const GPIO3A_P: u64 = GRF_BASE + 0xe050;
const GPIO3B_P: u64 = GRF_BASE + 0xe054;
const IO_VSEL: u64 = GRF_BASE + 0xe640; // Telemetry only; GPIO3A/B has no voltage-select bit.
const RMII_GPIO3A_MASK: u16 = 0xff00; // A4..A7: TXD0/1 and RXD0/1
const RMII_GPIO3A_IOMUX: u16 = 0x5500;
const RMII_GPIO3A_PULL: u16 = 0;
const RMII_GPIO3B_MASK: u16 = 0xcfff; // B0..B5: RMII; B7: GPIO PHY reset; preserve B6
const RMII_GPIO3B_IOMUX: u16 = 0x0555;
const RMII_GPIO3B_PULL: u16 = 0x4000; // Pull up PHY reset only.
const CON5: u64 = GRF_BASE + 0xc214;
const CON6: u64 = GRF_BASE + 0xc218;
const BUS: u64 = MAC + 0x1000;
const TX_POLL: u64 = MAC + 0x1004;
const RX_POLL: u64 = MAC + 0x1008;
const STATUS: u64 = MAC + 0x1014;
const OP: u64 = MAC + 0x1018;
const INTEN: u64 = MAC + 0x101c;
/// The MAC's own interrupts (link, power, timestamp, low-power idle) and its statistics
/// counters' (receive, transmit, checksum) share the line, and `INTEN` does not gate them: all
/// masked, as nothing here serves them.
const UNUSED_IRQ_MASKS: [(u64, u32); 4] =
    [(MAC + 0x3c, 0x60f), (MAC + 0x10c, u32::MAX), (MAC + 0x110, u32::MAX), (MAC + 0x200, u32::MAX)];
const MDIO: u64 = MAC + 0x10;
const DATA: u64 = MAC + 0x14;
const MAC_DEBUG: u64 = MAC + 0x24;
const RX_FIFO_LEVEL: u32 = 3 << 8; // Zero while the receive FIFO is empty.
const ST_BUS_FAULT: u32 = 1 << 13; // Both DMA engines stay stopped until a software reset.
const CLKSEL19: u64 = CRU_BASE + CRU_CLKSEL_CON0 + 19 * 4;
const SRST8: u64 = CRU_BASE + CRU_SOFTRST_CON0 + 8 * 4;
const CLOCK_GATES: [(u64, u16); 4] = [(6, 0xfe0), (32, 0xf), (5, 0x3e0), (31, 1 << 4)];
const RMII_SPEED: u16 = (1 << 7) | (1 << 3);
const RMII_MASK: u16 = (7 << 9) | (1 << 6) | RMII_SPEED;
const RMII_100M: u16 = (4 << 9) | (1 << 6) | RMII_SPEED;
const OP_IDLE: u32 = bits::OP_RSF | bits::OP_TSF;
const OP_FTF: u32 = 1 << 20;
const DMA_PROCESS_STATES: u32 = (7 << 20) | (7 << 17);
const BMCR_PDOWN: u16 = 1 << 11;
const BMCR_ISOLATE: u16 = 1 << 10;
const BMCR_WAKE_MASK: u16 = BMCR_PDOWN | BMCR_ISOLATE;
const EXT_ADDR: u8 = 0x1e;
const EXT_DATA: u8 = 0x1f;
const YT8512_STATUS: u8 = 0x11;
const YT8512_SLEEP_CTRL: u16 = 0x2027;
const YT8512_SLEEP_EN: u16 = 1 << 15;
const LINK_POLL_US: u64 = 250_000;
/// The same while the link is up: its loss costs frames that nothing would deliver anyway.
const LINK_UP_POLL_US: u64 = 1_000_000;
/// A sample that disagrees with the running mode is taken again this soon.
const LINK_CONFIRM_US: u64 = 10_000;
/// Consecutive agreeing samples it takes to change the mode, link loss included.
const LINK_SAMPLES: u8 = 3;
/// A frame leaves in 1.2 ms at 10 Mbit/s, so a ring that moves nothing for this long is wedged.
const STALL_US: u64 = 2_000_000;
/// A link this long up without one frame received may have lost its pins, clocks or PHY.
const RX_SILENCE_US: u64 = 15_000_000;
/// Recoveries never stop. The gap between two doubles from the first to the second of these.
const RECOVERY_MIN_US: u64 = 15_000_000;
const RECOVERY_MAX_US: u64 = 300_000_000;
/// The receive ring holds two full bridge passes.
const RX_N: usize = 64;
const TX_N: usize = 128;
/// Normal 16-byte DWMAC 3.50a descriptor (RK3399 `Enhanced descriptors: N`, `ATDS=0`).
/// Normal-mode RBS1/TBS1 is 11 bits (`0..=2047`), so each slot holds 1536 bytes (`0x600`)
/// while buffers remain 2048-byte spaced; RER/TER live at bit 25 of word 1; FS/LS live at
/// bits 29/30 of TDES1.
const DESC: usize = 16;
const RX_BUF_LEN: u32 = 1536; // 0x600: fits in normal-descriptor 11-bit RBS1[10:0]
const DESC_END_OF_RING: u32 = 1 << 25; // RER / TER in normal DWMAC 3.50a descriptors
const TDES1_FS: u32 = 1 << 29;
const TDES1_LS: u32 = 1 << 30;
/// Interrupt on completion.
const TDES1_IC: u32 = 1 << 31;
/// One transmit slot in this many asks for an interrupt: a sender facing a full ring sleeps
/// until that many slots are free at most.
const TX_IRQ_STRIDE: usize = 32;
const RX: usize = 0;
const TX: usize = RX_N;
const BUFFERS: usize = 4096;
const SIZE: usize = BUFFERS + (RX_N + TX_N) * GmacDesc::BUFFER;
const _: () = assert!((RX_N + TX_N) * DESC <= BUFFERS);

fn rx_normal_desc(buffer: u32, last: bool) -> [u32; 4] {
    [GmacDesc::OWN, (if last { DESC_END_OF_RING } else { 0 }) | RX_BUF_LEN, buffer, 0]
}

fn tx_idle_desc(buffer: u32, last: bool) -> [u32; 4] {
    [0, if last { DESC_END_OF_RING } else { 0 }, buffer, 0]
}

fn tx_normal_desc(buffer: u32, len: usize, last: bool) -> Option<[u32; 4]> {
    if !(1..=RX_BUF_LEN as usize).contains(&len) {
        return None;
    }
    let w1 = TDES1_LS | TDES1_FS | (if last { DESC_END_OF_RING } else { 0 }) | (len as u32);
    Some([GmacDesc::OWN, w1, buffer, 0])
}

/// SPI 12 (INTID 44), level high: `macirq` of `ethernet@fe300000` in the board's device tree.
#[cfg(not(test))]
pub(super) static LINE: DeviceLine = DeviceLine::new("gmac", "fe300000", 12, gmac_irq);

/// One shot: off until the responder has emptied the ring and goes to sleep again.
#[cfg(not(test))]
#[cfg_attr(relax, makepad::irq_context)]
fn gmac_irq(_: Generation) -> Progress {
    let io = soc_mmio();
    io.write32(INTEN, 0);
    let raised = io.read32(INTEN) == 0 && io.read32(STATUS) & (bits::ST_RI | bits::ST_TI) != 0;
    LINE.fire();
    super::raw_net::wake_service();
    if raised { Progress::Useful(1) } else { Progress::Empty }
}

fn fence() {
    #[cfg(not(test))]
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
    #[cfg(test)]
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
}

fn enable_clocks(io: &PhysMmio) {
    for (reg, mask) in CLOCK_GATES {
        io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * reg, hiword(mask, 0));
    }
}

fn configure_rmii_pins(io: &PhysMmio) {
    io.write32(GPIO3A_IOMUX, hiword(RMII_GPIO3A_MASK, RMII_GPIO3A_IOMUX));
    io.write32(GPIO3B_IOMUX, hiword(RMII_GPIO3B_MASK, RMII_GPIO3B_IOMUX));
    io.write32(GPIO3A_P, hiword(RMII_GPIO3A_MASK, RMII_GPIO3A_PULL));
    io.write32(GPIO3B_P, hiword(RMII_GPIO3B_MASK, RMII_GPIO3B_PULL));
    fence();
}

fn configure_rmii(io: &PhysMmio) {
    io.write32(CLKSEL19, hiword(1 << 4, 1 << 4)); // external clkin_gmac
    io.write32(CON5, hiword(RMII_MASK, RMII_100M));
    io.write32(CON6, hiword(0xffff, 0));
}

#[cfg(not(test))]
fn enable(io: &PhysMmio) -> Result<(), &'static str> {
    use makepad_os_rk3399_soc::pmu::{IDLE_GMAC, PD_GMAC};
    enable_clocks(io);
    // PD_GMAC on and its bus out of idle, serialized with every other PMU change.
    if !super::rk3399_boot::pmu_power_up_and_unidle(PD_GMAC, IDLE_GMAC) {
        return Err("GMAC power domain or bus idle");
    }
    io.write32(SRST8, hiword(1 << 9, 0));
    configure_rmii_pins(io);
    configure_rmii(io);
    Ok(())
}

fn mdio(io: &PhysMmio, phy: u8, reg: u8, write: Option<u16>) -> Option<u16> {
    let ready = || poll_until(io, 2000, || io.read32(MDIO) & 1 == 0).ok();
    ready()?;
    if let Some(value) = write {
        io.write32(DATA, u32::from(value));
    }
    // CSR clock / 124 keeps MDC below 2.5 MHz up to a 300 MHz bus clock.
    io.write32(MDIO, u32::from(phy) << 11 | u32::from(reg) << 6 | 5 << 2 | u32::from(write.is_some()) << 1 | 1);
    ready()?;
    Some(io.read32(DATA) as u16)
}

fn mdio_ext_read(io: &PhysMmio, phy: u8, reg: u16) -> Option<u16> {
    mdio(io, phy, EXT_ADDR, Some(reg))?;
    mdio(io, phy, EXT_DATA, None)
}

fn mdio_ext_write(io: &PhysMmio, phy: u8, reg: u16, value: u16) -> Option<()> {
    mdio(io, phy, EXT_ADDR, Some(reg))?;
    mdio(io, phy, EXT_DATA, Some(value))?;
    Some(())
}

fn configure_yt8512(io: &PhysMmio, phy: u8) -> Result<(), &'static str> {
    let sleep = mdio_ext_read(io, phy, YT8512_SLEEP_CTRL).ok_or("YT8512 sleep control read")?;
    mdio_ext_write(io, phy, YT8512_SLEEP_CTRL, sleep & !YT8512_SLEEP_EN).ok_or("YT8512 sleep control write")
}

fn is_yt8512(io: &PhysMmio, phy: u8) -> Result<bool, &'static str> {
    let id1 = mdio(io, phy, mii::PHYID1, None).ok_or("PHY ID1 read")?;
    let id2 = mdio(io, phy, mii::PHYID2, None).ok_or("PHY ID2 read")?;
    Ok(id1 == 0x0000 && (id2 & 0xffc0) == 0x0100)
}

fn restart_an(io: &PhysMmio, phy: u8, yt8512: bool) -> Result<(), &'static str> {
    if yt8512 {
        configure_yt8512(io, phy)?;
    }
    mdio(io, phy, mii::ANAR, Some(mii::ADV_ALL)).ok_or("PHY advertisement write")?;
    mdio(io, phy, mii::BMCR, Some(mii::BMCR_ANENABLE | mii::BMCR_ANRESTART)).ok_or("PHY AN restart")?;
    Ok(())
}

fn reset_phy(io: &PhysMmio) {
    let gpio = Gpio::new(io);
    gpio.set_output(GMAC_PHY_RESET, false);
    io.delay_us(15_000);
    gpio.write(GMAC_PHY_RESET, true);
    io.delay_us(60_000);
}

/// Resets the MAC and its DMA, which needs the PHY's reference clock.
fn soft_reset(io: &PhysMmio) -> bool {
    io.write32(BUS, bits::BUS_SWR);
    poll_until(io, 200_000, || io.read32(BUS) & bits::BUS_SWR == 0).is_ok()
}

fn probe(io: &PhysMmio) -> Option<u8> {
    (0..32).find(|&phy| matches!(mdio(io, phy, mii::BMSR, None), Some(bits) if bits != 0 && bits != 0xffff))
}

fn wake_phy_for_refclk(io: &PhysMmio) {
    let Some(phy) = probe(io) else { return };
    if is_yt8512(io, phy) == Ok(true) {
        let _ = configure_yt8512(io, phy);
    }
    let Some(bmcr) = mdio(io, phy, mii::BMCR, None) else { return };
    if bmcr & BMCR_WAKE_MASK != 0 {
        let _ = mdio(io, phy, mii::BMCR, Some(bmcr & !BMCR_WAKE_MASK));
        io.delay_us(25_000);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct InvalidLinkSample;

fn link(io: &PhysMmio, phy: u8, yt8512: bool) -> Result<Option<(bool, bool)>, InvalidLinkSample> {
    let read = |reg| mdio(io, phy, reg, None).filter(|&value| value != 0xffff).ok_or(InvalidLinkSample);
    read(mii::BMSR)?; // BMSR.link is latched low
    let status = read(mii::BMSR)?;
    if status & mii::BMSR_LINK == 0 {
        return Ok(None);
    }
    if !yt8512 {
        let control = read(mii::BMCR)?;
        if control & mii::BMCR_ANENABLE == 0 {
            return Ok(Some((control & (1 << 13) != 0, control & (1 << 8) != 0)));
        }
    }
    if status & mii::BMSR_ANEGCOMPLETE == 0 {
        return Ok(None);
    }
    if yt8512 {
        let spec = read(YT8512_STATUS)?;
        let ready = (1 << 11) | (1 << 10);
        if spec & ready != ready {
            return Ok(None);
        }
        let speed = spec >> 14;
        if speed > 1 {
            return Err(InvalidLinkSample);
        }
        return Ok(Some((speed == 1, spec & (1 << 13) != 0)));
    }
    let local = read(mii::ANAR)?;
    let partner = read(mii::ANLPAR)?;
    let common = local & partner;
    for (bit, fast, full) in [(8, true, true), (7, true, false), (6, false, true), (5, false, false)] {
        if common & (1 << bit) != 0 {
            return Ok(Some((fast, full)));
        }
    }
    Ok(None)
}

/// How long outstanding work has shown no progress, in its caller's time unit. Counts from the
/// first look that finds work outstanding, so a gap between two looks is never a stall.
#[derive(Default)]
pub(super) struct StallClock(Option<u64>);

impl StallClock {
    /// `settled`: nothing is outstanding, or something completed since the last look.
    pub(super) fn observe(&mut self, now: u64, settled: bool) -> u64 {
        if settled {
            self.0 = None;
            return 0;
        }
        now.saturating_sub(*self.0.get_or_insert(now))
    }
}

/// A discarded frame returned a descriptor to DMA and counts against the
/// caller's drain budget. Only an empty ring lets the worker sleep.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RxPoll { Empty, Discarded, Frame(usize) }

pub struct Gmac {
    io: PhysMmio,
    phy: u8,
    yt8512: bool,
    va: usize,
    pa: u32,
    mac: [u8; 6],
    rx: usize,
    tx: usize,
    /// Slots from `tx` on that the DMA is known to have given back.
    tx_free: usize,
    mode: Option<(bool, bool)>,
    /// A mode the PHY reports instead of `mode`, and how many samples in a row agreed on it.
    candidate: Option<(Option<(bool, bool)>, u8)>,
    check_link: u64,
    link_up_us: u64,
    rx_count: u64,
    /// The ring gave back a descriptor since the last stall check.
    rx_moved: bool,
    tx_moved: bool,
    rx_stall: StallClock,
    tx_stall: StallClock,
    /// The DMA did not stop or flush, or its reset failed. It must not run before a reset.
    dma_fault: bool,
    recoveries: u32,
    recovery_streak: u32,
    recover_after: u64,
}

impl Gmac {
    fn reset_and_probe(io: &PhysMmio) -> Result<(u8, bool), alloc::string::String> {
        use alloc::format;
        // The PHY supplies the 50 MHz reference clock needed to complete the DMA reset.
        configure_rmii_pins(io);
        reset_phy(io);
        wake_phy_for_refclk(io);
        io.write32(SRST8, hiword(1 << 9, 1 << 9));
        io.delay_us(50);
        io.write32(SRST8, hiword(1 << 9, 0));
        io.delay_us(50);
        if !soft_reset(io) {
            let bus = io.read32(BUS);
            let ver = io.read32(MAC + 0x20);
            let c5 = io.read32(CON5);
            let g5 = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 5 * 4);
            let g6 = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 6 * 4);
            let g32 = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 32 * 4);
            let cs19 = io.read32(CLKSEL19);
            let p0 = mdio(io, 0, 0, None);
            let p1 = mdio(io, 0, 1, None);
            let p2 = mdio(io, 0, 2, None);
            return Err(format!(
                "SWR timeout bus={bus:#x} ver={ver:#x} con5={c5:#x} g5={g5:#x} g6={g6:#x} g32={g32:#x} cs19={cs19:#x} phy0={p0:?}/{p1:?}/{p2:?} g3a={:#x} g3b={:#x} p3a={:#x} p3b={:#x} vsel={:#x}",
                io.read32(GPIO3A_IOMUX), io.read32(GPIO3B_IOMUX), io.read32(GPIO3A_P), io.read32(GPIO3B_P), io.read32(IO_VSEL),
            ));
        }
        let phy = probe(io).ok_or("no Clause 22 PHY")?;
        let yt8512 = is_yt8512(io, phy)?;
        restart_an(io, phy, yt8512)?;
        Ok((phy, yt8512))
    }

    #[cfg(not(test))]
    pub fn start(mac: [u8; 6]) -> Result<Self, alloc::string::String> {
        use alloc::format;
        let io = soc_mmio();
        enable(&io)?;
        let (phy, yt8512) = Self::reset_and_probe(&io)?;
        let order = mm_heap::order_for(SIZE, 4096);
        let pa = mm_heap::alloc_frames_below(order, 1 << 32).ok_or_else(|| format!("GMAC DMA32 frames"))?;
        let va = mmu::map_dma_nc(pa, SIZE as u64).map_err(|_| {
            mm_heap::free_frames(pa, order);
            format!("GMAC DMA mapping")
        })?;
        Ok(Self::with_rings(io, phy, yt8512, va as usize, pa as u32, mac))
    }

    fn with_rings(io: PhysMmio, phy: u8, yt8512: bool, va: usize, pa: u32, mac: [u8; 6]) -> Self {
        let mut nic = Self {
            io, phy, yt8512, va, pa, mac, rx: 0, tx: 0, tx_free: TX_N, mode: None, candidate: None, check_link: 0,
            link_up_us: 0, rx_count: 0, rx_moved: false, tx_moved: false, rx_stall: StallClock::default(),
            tx_stall: StallClock::default(), dma_fault: false, recoveries: 0, recovery_streak: 0, recover_after: 0,
        };
        nic.init_dma();
        nic.refresh_link();
        nic
    }

    /// Hands the DMA fresh rings after a reset. Frames still queued are lost.
    fn init_dma(&mut self) {
        (self.rx, self.tx, self.tx_free) = (0, 0, TX_N);
        let (io, mac) = (&self.io, self.mac);
        for i in 0..RX_N {
            self.publish(RX + i, rx_normal_desc(self.buf_pa(RX + i), i == RX_N - 1));
        }
        for i in 0..TX_N {
            self.publish(TX + i, tx_idle_desc(self.buf_pa(TX + i), i == TX_N - 1));
        }
        io.write32(MAC + 0x40, (1 << 31) | u32::from(u16::from_le_bytes([mac[4], mac[5]])));
        io.write32(MAC + 0x44, u32::from_le_bytes(mac[..4].try_into().unwrap()));
        io.write32(MAC + 4, bits::FILTER_PM); // our address, broadcasts and every group (mDNS)
        // Normal 16-byte descriptors, fixed burst, address-aligned beats, PBL=8.
        io.write32(BUS, (1 << 25) | (1 << 16) | (8 << 8));
        io.write32(MAC + 0x1028, 0x0011_0001); // AXI bus mode (matches RK3399)
        io.write32(INTEN, 0); // until `arm_irq`
        for (reg, mask) in UNUSED_IRQ_MASKS {
            io.write32(reg, mask);
        }
        io.write32(MAC + 0x100c, self.pa);
        io.write32(MAC + 0x1010, self.pa + (TX * DESC) as u32);
        io.write32(OP, OP_IDLE);
        self.dma_fault = false;
    }

    pub fn debug_summary(&self) -> alloc::string::String {
        use alloc::format;
        let b0 = mdio(&self.io, self.phy, 0, None);
        let b1 = mdio(&self.io, self.phy, 1, None);
        let b4 = mdio(&self.io, self.phy, 4, None);
        let b5 = mdio(&self.io, self.phy, 5, None);
        let phy11 = self.yt8512.then(|| mdio(&self.io, self.phy, YT8512_STATUS, None)).flatten();
        let ext2027 = self.yt8512.then(|| mdio_ext_read(&self.io, self.phy, YT8512_SLEEP_CTRL)).flatten();
        let bus = self.io.read32(BUS);
        let st = self.io.read32(STATUS);
        let mac = self.io.read32(MAC);
        let op = self.io.read32(OP);
        let cur_rx = self.io.read32(MAC + 0x104c);
        let gate = |n: u64| self.io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * n);
        let r0 = unsafe { self.word(0, 0).read_volatile() };
        let r1 = unsafe { self.word(0, 1).read_volatile() };
        format!(
            "phy={} mode={:?} rx_count={} tx={}+{} recoveries={} bmcr={b0:?} bmsr={b1:?} anar={b4:?} lpa={b5:?} \
             phy11={phy11:x?} ext2027={ext2027:x?} bus={bus:#x} st={st:#x} mac={mac:#x} op={op:#x} \
             cur_rx={cur_rx:#x} rdes0={r0:#x} rdes1={r1:#x} con5={:#x} con6={:#x} g5={:#x} g6={:#x} \
             g31={:#x} g32={:#x} cs19={:#x} srst8={:#x} mac_dbg={:#x} flt={:#x} addr0={:#x}/{:#x} \
             missed={:#x} mmc_rx={:#x} mmc_crc={:#x} g3a={:#x} g3b={:#x} p3a={:#x} p3b={:#x} vsel={:#x}",
            self.phy, self.mode, self.rx_count, self.tx, TX_N - self.tx_free, self.recoveries,
            self.io.read32(CON5), self.io.read32(CON6), gate(5), gate(6), gate(31), gate(32),
            self.io.read32(CLKSEL19), self.io.read32(SRST8), self.io.read32(MAC_DEBUG),
            self.io.read32(MAC + 4), self.io.read32(MAC + 0x40), self.io.read32(MAC + 0x44),
            self.io.read32(MAC + 0x1020), self.io.read32(MAC + 0x180), self.io.read32(MAC + 0x194),
            self.io.read32(GPIO3A_IOMUX), self.io.read32(GPIO3B_IOMUX), self.io.read32(GPIO3A_P),
            self.io.read32(GPIO3B_P), self.io.read32(IO_VSEL),
        )
    }

    fn program_link(&self, mode: Option<(bool, bool)>) -> Result<(), &'static str> {
        let io = &self.io;
        io.write32(OP, OP_IDLE);
        if poll_until(io, 5000, || io.read32(STATUS) & DMA_PROCESS_STATES == 0).is_err() {
            io.write32(MAC, 0);
            return Err("DMA stop timed out");
        }
        let Some((fast, full)) = mode else {
            io.write32(MAC, 0);
            return Ok(());
        };
        io.write32(OP, OP_IDLE | OP_FTF);
        if poll_until(io, 5000, || io.read32(OP) & OP_FTF == 0).is_err() {
            io.write32(MAC, 0);
            return Err("TX FIFO flush timed out");
        }
        io.write32(CON5, hiword(RMII_SPEED, if fast { RMII_SPEED } else { 0 }));
        fence();
        io.delay_us(50);
        io.write32(STATUS, 0x0001_ffff);
        let speed = if fast { bits::CFG_FES } else { 0 };
        let duplex = if full { bits::CFG_DM } else { 0 };
        io.write32(MAC, bits::CFG_PS | speed | duplex | bits::CFG_ACS | bits::CFG_TE | bits::CFG_RE);
        io.write32(OP, OP_IDLE | bits::OP_ST | bits::OP_SR);
        fence();
        io.write32(RX_POLL, 1);
        Ok(())
    }

    fn set_mode(&mut self, mode: Option<(bool, bool)>) {
        self.mode = mode;
        #[cfg(not(test))]
        super::raw_net::set_link_mbps(match mode {
            Some((fast, _)) => if fast { 100 } else { 10 },
            None => 0,
        });
    }

    /// Why the card needs a recovery, if it does. Each check costs three register reads and one
    /// look at every descriptor in flight, at the link poll's pace.
    fn stalled(&mut self, now: u64) -> Option<&'static str> {
        self.reclaim_tx();
        let down = self.mode.is_none();
        // poll_rx checks the link before draining the ring, so a frame can be waiting there.
        let waiting = unsafe { self.word(RX + self.rx, 0).read_volatile() } & GmacDesc::OWN == 0;
        let tx_settled = core::mem::take(&mut self.tx_moved) || down || self.tx_free == TX_N;
        let rx_settled = core::mem::take(&mut self.rx_moved) || down || waiting || self.io.read32(MAC_DEBUG) & RX_FIFO_LEVEL == 0;
        let tx = self.tx_stall.observe(now, tx_settled);
        let rx = self.rx_stall.observe(now, rx_settled);
        if self.dma_fault {
            Some("DMA fault")
        } else if down {
            None
        } else if self.io.read32(STATUS) & ST_BUS_FAULT != 0 {
            Some("bus fault")
        } else if tx >= STALL_US {
            Some("TX stall")
        } else if rx >= STALL_US {
            Some("RX stall")
        } else if self.rx_count == 0 && !waiting && now - self.link_up_us >= RX_SILENCE_US {
            Some("RX silence")
        } else {
            None
        }
    }

    fn recover(&mut self, why: &str, now: u64) {
        // A card that stayed well past its due time starts over at the shortest gap.
        if now - self.recover_after >= RECOVERY_MAX_US {
            self.recovery_streak = 0;
        }
        let gap = (RECOVERY_MIN_US << self.recovery_streak.min(5)).min(RECOVERY_MAX_US);
        self.recover_after = now + gap;
        self.recovery_streak += 1;
        self.recoveries += 1;
        kprintln!("[gmac] {why}, recovery #{} (next in {} s at the earliest): {}", self.recoveries, gap / 1_000_000, self.debug_summary());
        if let Err(e) = self.restart() {
            kprintln!("[gmac] recovery #{} failed: {e}", self.recoveries);
        }
    }

    /// Resets the MAC, its DMA and both rings, and negotiates the link again.
    fn restart(&mut self) -> Result<(), alloc::string::String> {
        self.set_mode(None);
        // The reset below also ends a DMA that will not stop.
        let _ = self.program_link(None);
        self.dma_fault = true;
        enable_clocks(&self.io);
        configure_rmii_pins(&self.io);
        configure_rmii(&self.io);
        fence();
        if soft_reset(&self.io) {
            self.init_dma();
            restart_an(&self.io, self.phy, self.yt8512)?;
        } else {
            // No reference clock: the PHY needs its reset too.
            (self.phy, self.yt8512) = Self::reset_and_probe(&self.io)?;
            self.init_dma();
        }
        Ok(())
    }

    fn refresh_link(&mut self) {
        let now = self.io.now_us();
        if now < self.check_link {
            return;
        }
        self.check_link = now + if self.mode.is_some() { LINK_UP_POLL_US } else { LINK_POLL_US };
        if let Some(why) = self.stalled(now) {
            if now >= self.recover_after {
                return self.recover(why, now);
            }
        }
        if self.dma_fault {
            return;
        }
        // Keep the running mode until several usable samples in a row agree on another.
        let mode = match link(&self.io, self.phy, self.yt8512) {
            Ok(mode) if mode != self.mode => mode,
            _ => {
                self.candidate = None;
                return;
            }
        };
        let samples = self.candidate.filter(|&(seen, _)| seen == mode).map_or(1, |(_, n)| n + 1);
        if samples < LINK_SAMPLES {
            self.candidate = Some((mode, samples));
            self.check_link = now + LINK_CONFIRM_US;
            return;
        }
        self.candidate = None;
        if let Err(e) = self.program_link(mode) {
            self.set_mode(None);
            self.dma_fault = true;
            kprintln!("[gmac] {e}");
            return;
        }
        self.set_mode(mode);
        if let Some((fast, full)) = mode {
            self.link_up_us = self.io.now_us();
            self.rx_count = 0;
            kprintln!(
                "[gmac] PHY {} link {} Mbps {} duplex",
                self.phy,
                if fast { 100 } else { 10 },
                if full { "full" } else { "half" }
            );
        } else {
            kprintln!("[gmac] PHY {} link down", self.phy);
        }
    }

    fn word(&self, i: usize, n: usize) -> *mut u32 {
        (self.va + i * DESC + 4 * n) as *mut u32
    }
    fn buf_pa(&self, i: usize) -> u32 {
        self.pa + (BUFFERS + i * GmacDesc::BUFFER) as u32
    }
    fn buf(&self, i: usize) -> *mut u8 {
        (self.va + BUFFERS + i * GmacDesc::BUFFER) as *mut u8
    }

    fn publish(&self, i: usize, desc: [u32; 4]) {
        // SAFETY: the CPU owns this descriptor until the final volatile store.
        unsafe {
            for n in 1..4 {
                self.word(i, n).write_volatile(desc[n]);
            }
            fence();
            self.word(i, 0).write_volatile(desc[0]);
        }
        fence();
    }

    pub(super) fn poll_rx(&mut self, out: &mut [u8]) -> RxPoll {
        self.refresh_link();
        let i = RX + self.rx;
        let status = unsafe { self.word(i, 0).read_volatile() };
        if status & GmacDesc::OWN != 0 {
            if self.mode.is_some() && self.io.read32(STATUS) & bits::ST_RU != 0 {
                self.io.write32(STATUS, bits::ST_RU);
                self.io.write32(RX_POLL, 1);
            }
            return RxPoll::Empty;
        }
        fence();
        self.rx_moved = true;
        let received = GmacDesc::rx_length(status);
        if received.is_some() {
            self.rx_count += 1;
        }
        let len = received.filter(|&n| n <= out.len());
        if let Some(n) = len {
            unsafe { core::ptr::copy_nonoverlapping(self.buf(i), out.as_mut_ptr(), n) };
        }
        self.publish(i, rx_normal_desc(self.buf_pa(i), self.rx == RX_N - 1));
        self.rx = (self.rx + 1) % RX_N;
        self.io.write32(STATUS, bits::ST_RU);
        if self.mode.is_some() {
            self.io.write32(RX_POLL, 1);
        }
        len.map_or(RxPoll::Discarded, RxPoll::Frame)
    }

    /// How long until the link and the rings are looked at again.
    pub(super) fn next_look_ns(&self) -> u64 {
        self.check_link.saturating_sub(self.io.now_us()).saturating_mul(1000)
    }

    /// Whether the card has something for its owner: a received frame, or room for a
    /// frame that found the ring full.
    pub(super) fn has_work(&mut self, tx_blocked: bool) -> bool {
        // SAFETY: a descriptor of this card's ring.
        let received = unsafe { self.word(RX + self.rx, 0).read_volatile() } & GmacDesc::OWN == 0;
        received || (tx_blocked && self.mode.is_some() && self.reclaim_tx())
    }

    /// Turns the interrupt on for the next frame, and for transmit room if `tx_blocked`. True
    /// when the owner may sleep now: what arrived before is still to be fetched, what arrives
    /// from here on interrupts. A fault does not: it would again at once until the card is reset,
    /// and the link poll looks for it. Without a link there is nothing to interrupt for.
    pub(super) fn arm_irq(&mut self, tx_blocked: bool) -> bool {
        if self.mode.is_none() || self.dma_fault {
            return true;
        }
        let events = bits::ST_RI | if tx_blocked { bits::ST_TI } else { 0 };
        // Stale events only: the ring is looked at again below.
        self.io.write32(STATUS, events | bits::ST_NIS);
        fence();
        self.io.write32(INTEN, events | bits::ST_NIS);
        fence();
        self.io.read32(INTEN);
        !self.has_work(tx_blocked)
    }

    /// Counts the slots the DMA gave back since the last look, in ring order. False while it has
    /// all of them.
    fn reclaim_tx(&mut self) -> bool {
        let before = self.tx_free;
        while self.tx_free < TX_N {
            let i = TX + (self.tx + self.tx_free) % TX_N;
            if (unsafe { self.word(i, 0).read_volatile() }) & GmacDesc::OWN != 0 {
                break;
            }
            self.tx_free += 1;
        }
        fence();
        self.tx_moved |= self.tx_free != before;
        self.tx_free != 0
    }

    /// Queues a frame without telling the DMA (`tx_kick` does, once for a burst). False without
    /// a link, for a length no frame has, and while the ring is full.
    pub fn tx_queue(&mut self, frame: &[u8]) -> bool {
        let i = TX + self.tx;
        let Some(mut desc) = tx_normal_desc(self.buf_pa(i), frame.len(), self.tx == TX_N - 1) else { return false };
        if self.tx % TX_IRQ_STRIDE == TX_IRQ_STRIDE - 1 {
            desc[1] |= TDES1_IC;
        }
        // Look only once the known free slots are used up, so a burst reads no descriptor of its own.
        if self.mode.is_none() || (self.tx_free == 0 && !self.reclaim_tx()) {
            return false;
        }
        unsafe { core::ptr::copy_nonoverlapping(frame.as_ptr(), self.buf(i), frame.len()) };
        self.publish(i, desc);
        self.tx = (self.tx + 1) % TX_N;
        self.tx_free -= 1;
        true
    }

    /// Wakes a transmit DMA that suspended on the empty ring.
    pub fn tx_kick(&self) {
        self.io.write32(STATUS, 1 << 2);
        self.io.write32(TX_POLL, 1);
    }

    pub fn tx_frame(&mut self, frame: &[u8]) -> bool {
        let queued = self.tx_queue(frame);
        if queued {
            self.tx_kick();
        }
        queued
    }

    /// True once the DMA is stopped, which is what makes its memory safe to reuse. Frames a
    /// wedged transmitter never sent are dropped, so they cannot block a reboot or kexec.
    pub fn drain_and_stop(&mut self) -> bool {
        self.io.write32(INTEN, 0);
        // A full ring takes 160 ms at 10 Mbit/s.
        let _ = poll_until(&self.io, 200_000, || (TX..TX + TX_N).all(|i| (unsafe { self.word(i, 0).read_volatile() }) & GmacDesc::OWN == 0));
        self.io.delay_us(5000);
        self.io.modify32(OP, (1 << 13) | (1 << 1), 0);
        let stopped = poll_until(&self.io, 100_000, || self.io.read32(STATUS) & ((7 << 20) | (7 << 17)) == 0).is_ok();
        self.io.modify32(MAC, (1 << 3) | (1 << 2), 0);
        fence();
        stopped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_rk3399_soc::mmio::{MockDevice, MockMmio, MockRegs};

    pub(super) struct MacPhy {
        phy: [u16; 32],
        sleep: u16,
        flush_stuck: bool,
    }

    impl MockDevice for MacPhy {
        fn read(&mut self, regs: &mut MockRegs, addr: u64) -> Option<u32> {
            if addr == BUS && regs.get(BUS) == bits::BUS_SWR {
                if self.phy[usize::from(mii::BMCR)] & BMCR_PDOWN == 0 {
                    regs.set(BUS, 0);
                }
                return Some(bits::BUS_SWR);
            }
            None
        }

        fn write(&mut self, regs: &mut MockRegs, addr: u64, value: u32) -> bool {
            match addr {
                MDIO => {
                    assert_eq!(regs.get(BUS) & bits::BUS_SWR, 0, "MDIO before DMA reset completed");
                    let reg = ((value >> 6) & 31) as usize;
                    if value & (1 << 1) != 0 {
                        self.phy[reg] = regs.get(DATA) as u16;
                        if reg == usize::from(EXT_DATA) {
                            assert_eq!(self.phy[usize::from(EXT_ADDR)], YT8512_SLEEP_CTRL);
                            self.sleep = self.phy[reg];
                        }
                        if reg == usize::from(mii::BMCR) {
                            self.phy[usize::from(mii::BMSR)] &= !mii::BMSR_ANEGCOMPLETE;
                        }
                    } else {
                        let data = if reg == usize::from(EXT_DATA) { self.sleep } else { self.phy[reg] };
                        regs.set(DATA, u32::from(data));
                    }
                }
                OP if !self.flush_stuck => regs.set(OP, value & !OP_FTF),
                STATUS => regs.set(STATUS, regs.get(STATUS) & !value),
                _ => return false,
            }
            true
        }
    }

    /// What `drv::irq` takes from the kernel around it.
    pub(super) mod kernel {
        use makepad_os_core::drv::{irq::RouteId, resources::Generation, DriverFlight};
        use std::cell::{Cell, RefCell};

        std::thread_local! {
            pub static NOW: Cell<u64> = const { Cell::new(0) };
            pub static RECORDS: Cell<u32> = const { Cell::new(0) };
            pub static LINES: RefCell<Vec<(u16, bool)>> = const { RefCell::new(Vec::new()) };
        }

        pub fn now_ns() -> u64 { NOW.get() }
        pub fn record(_: DriverFlight) { RECORDS.set(RECORDS.get() + 1); }

        pub mod timer {
            use super::*;
            pub struct Event;
            impl Event {
                pub fn unthrottle(_: RouteId, _: Generation) -> Self { Self }
            }
            pub fn event_generation(generation: Generation) -> u64 { generation.0 }
            /// No timer slot free: a throttled line is unmasked at once.
            pub fn arm(_: u64, _: Event) -> Result<(), ()> { Err(()) }
        }
    }

    struct Lines;
    impl irq::LineControl for Lines {
        fn mask(route: makepad_os_core::drv::irq::RouteId) { kernel::LINES.with_borrow_mut(|l| l.push((route.0, false))); }
        fn unmask(route: makepad_os_core::drv::irq::RouteId) { kernel::LINES.with_borrow_mut(|l| l.push((route.0, true))); }
    }

    #[test]
    fn a_device_line_is_dispatched_masked_in_a_storm_and_retired() {
        use makepad_os_core::drv::{irq::{Progress, RouteId, StormState}, resources::{DeviceId, Generation, Trigger}};
        std::thread_local!(static TAKEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });
        fn useful(_: Generation) -> Progress { TAKEN.set(TAKEN.get() + 1); Progress::Useful(1) }
        fn empty(_: Generation) -> Progress { Progress::Empty }
        let lines = || kernel::LINES.with_borrow_mut(core::mem::take);
        // The RK3399 table: route n is INTID n, 256 of them.
        static DOMAIN: irq::IrqDomain<Lines, 256> = irq::IrqDomain::new();
        let (gmac, vepu) = (RouteId(44), RouteId(146));
        let (card, encoder) = (DeviceId(0x0004_0000 | 44), DeviceId(0x0004_0000 | 146));
        assert_eq!(DOMAIN.dispatch(gmac, 44, 0), None, "no owner: the dispatcher masks it itself");
        assert_eq!(DOMAIN.dispatch(RouteId(300), 300, 0), None, "past the table");
        DOMAIN.attach(gmac, card, Generation(1), Trigger::Level, useful).unwrap();
        DOMAIN.attach(vepu, encoder, Generation(1), Trigger::Level, empty).unwrap();
        assert!(DOMAIN.attach(gmac, encoder, Generation(1), Trigger::Level, empty).is_err(), "one owner a line");
        assert_eq!(lines(), [(44, true), (146, true)]);
        assert_eq!((DOMAIN.dispatch(gmac, 44, 1), TAKEN.get()), (Some(44), 1), "the raw value ends the interrupt");
        assert!(lines().is_empty());

        // Nothing to do, over and over: three bad windows and the line stays masked.
        let policy = irq::DEVICE_STORM;
        let mut now = 0;
        for _ in 0..=policy.mask_after {
            for _ in 0..=policy.max_empty { let _ = DOMAIN.dispatch(vepu, 146, now); }
            now += policy.window_ns;
        }
        assert_eq!(DOMAIN.diagnostics_of(encoder).unwrap().state, StormState::MaskedFault);
        assert_eq!(lines().last(), Some(&(146, false)));
        DOMAIN.unthrottle(vepu, 1);
        assert!(lines().is_empty(), "no timer brings a faulty line back");
        assert!(kernel::RECORDS.get() != 0);

        // Retired: masked, a late interrupt reaches nobody, a new generation may come back.
        let _ = DOMAIN.retire(card, Generation(1)).unwrap();
        assert_eq!(lines(), [(44, false)]);
        assert_eq!((DOMAIN.dispatch(gmac, 44, now), TAKEN.get()), (Some(44), 1));
        assert_eq!(lines(), [(44, false)]);
        assert!(DOMAIN.diagnostics_of(card).unwrap().retired);
        assert!(DOMAIN.attach(gmac, card, Generation(1), Trigger::Level, useful).is_err());
        DOMAIN.attach(gmac, card, Generation(2), Trigger::Level, useful).unwrap();
        assert_eq!((DOMAIN.dispatch(gmac, 44, now), TAKEN.get()), (Some(44), 2));
    }

    #[test]
    fn a_line_that_reports_nothing_is_given_up() {
        let line = irq::MissedIrqs::new();
        for _ in 0..100 { assert!(!line.timed_out(false), "a busy device says nothing about its line"); }
        for _ in 0..3 {
            for _ in 1..irq::MissedIrqs::LIMIT { assert!(!line.timed_out(true)); }
            line.delivered();
        }
        for _ in 1..irq::MissedIrqs::LIMIT { assert!(!line.timed_out(true)); }
        assert!(line.timed_out(true));
    }

    #[test]
    fn gmac_safe_sleeps_only_on_an_empty_ring_with_the_interrupt_on() {
        const RX_ON: u32 = bits::ST_RI | bits::ST_NIS;
        let mut rings = vec![0; SIZE / 4];
        let ring = rings.as_mut_ptr();
        let mut nic = nic(&mut rings);
        for (reg, mask) in UNUSED_IRQ_MASKS { assert_eq!(nic.io.get(reg), mask); }
        nic.io.clear_writes();
        assert!(nic.arm_irq(true), "no link: only the timeout ends the sleep");
        assert!(nic.io.writes().is_empty());
        resolve(&mut nic);
        assert_eq!(nic.io.get(INTEN), 0);
        nic.io.clear_writes();
        assert!(nic.arm_irq(false));
        assert_eq!(nic.io.writes(), [(STATUS, RX_ON), (INTEN, RX_ON)], "stale status goes before the enable");
        // SAFETY: the ring outlives the card, and the card holds no reference into it.
        let give_back = |i: usize, status: u32| unsafe { ring.add(i * DESC / 4).write_volatile(status) };
        // A frame that came before the enable is seen by the look after it.
        give_back(RX, (64 << 16) | (3 << 8));
        assert!(!nic.arm_irq(false));
        assert_eq!(nic.poll_rx(&mut [0; 64]), RxPoll::Frame(60));
        assert!(nic.arm_irq(false));
        // A full ring waits for room, one it did not fill does not.
        while nic.tx_queue(&[1; 60]) {}
        assert!(nic.arm_irq(true));
        assert_eq!(nic.io.get(INTEN), RX_ON | bits::ST_TI);
        give_back(TX, 0);
        assert!(nic.arm_irq(false) && !nic.arm_irq(true));
        assert!(nic.drain_and_stop() && nic.io.get(INTEN) == 0);
    }

    fn mock(id2: u16) -> PhysMmio {
        let mut phy = [0; 32];
        phy[usize::from(mii::BMSR)] = 1 << 3; // AN capable
        phy[usize::from(mii::PHYID2)] = id2;
        let io = MockMmio::with_device(MacPhy { phy, sleep: 0x8234, flush_stuck: false });
        io.hiword_range(CON5, 8);
        io.hiword_range(GPIO3A_IOMUX, 8);
        io.hiword_range(GPIO3A_P, 8);
        io.hiword_range(SRST8, 4);
        io.hiword_range(CLKSEL19, 4);
        io.hiword_range(CRU_BASE + CRU_CLKGATE_CON0, 33 * 4);
        io
    }

    fn nic(rings: &mut [u32]) -> Gmac {
        let io = mock(0x011a);
        let (phy, yt8512) = Gmac::reset_and_probe(&io).unwrap();
        Gmac::with_rings(io, phy, yt8512, rings.as_mut_ptr() as usize, 0, [0; 6])
    }

    fn resolve(nic: &mut Gmac) {
        nic.io.dev.borrow_mut().phy[usize::from(mii::BMSR)] = mii::BMSR_LINK | mii::BMSR_ANEGCOMPLETE;
        nic.io.dev.borrow_mut().phy[usize::from(YT8512_STATUS)] = 0x6c00; // 100/full, resolved and up
        confirm(nic);
    }

    /// Lets the PHY's present state hold for as many samples as a mode change takes.
    fn confirm(nic: &mut Gmac) {
        nic.io.delay_us(LINK_UP_POLL_US);
        for _ in 0..LINK_SAMPLES {
            nic.refresh_link();
            nic.io.delay_us(LINK_CONFIRM_US);
        }
    }

    #[test]
    fn gmac_safe_configures_rmii_iomux_and_pulls_before_phy_reset_and_mdio() {
        use makepad_os_rk3399_soc::gpio::{SWPORTA_DR, SWPORTA_DDR};
        let io = mock(0x011a);
        io.set(GPIO3A_IOMUX, 0x00aa);
        io.set(GPIO3B_IOMUX, 0x3000);
        io.set(GPIO3A_P, 0xff5a);
        io.set(GPIO3B_P, 0x1fff);
        io.set(IO_VSEL, 0);
        assert_eq!(Gmac::reset_and_probe(&io), Ok((0, true)));
        assert_eq!((io.get(GPIO3A_IOMUX), io.get(GPIO3B_IOMUX)), (0x55aa, 0x3555));
        assert_eq!((io.get(GPIO3A_P), io.get(GPIO3B_P)), (0x005a, 0x5000));
        assert!(io.writes_to(IO_VSEL).is_empty());
        let writes = io.writes();
        let first = |reg| writes.iter().position(|&(addr, _)| addr == reg).unwrap();
        let dr = GMAC_PHY_RESET.base() + SWPORTA_DR;
        let ddr = GMAC_PHY_RESET.base() + SWPORTA_DDR;
        for reg in [GPIO3A_IOMUX, GPIO3B_IOMUX, GPIO3A_P, GPIO3B_P] {
            assert!(first(reg) < first(dr), "pins must latch before driving PHY reset");
        }
        let release = writes.iter().position(|&(addr, value)| addr == dr && value & GMAC_PHY_RESET.mask() != 0).unwrap();
        assert!(first(dr) < first(ddr) && first(ddr) < release && release < first(MDIO));
        assert!(first(MDIO) < first(SRST8) && first(SRST8) < first(BUS));
        assert_eq!(io.writes_to(SRST8), [hiword(1 << 9, 1 << 9), hiword(1 << 9, 0)]);
        assert_eq!(io.writes_to(BUS), [bits::BUS_SWR]);
    }

    /// Without it the MAC drops every mDNS question before software sees it.
    #[test]
    fn gmac_safe_receives_multicast_but_not_other_machines_unicast() {
        let mut rings = vec![0; SIZE / 4];
        assert_eq!(nic(&mut rings).io.get(MAC + 4), 1 << 4);
    }

    #[test]
    fn gmac_safe_recovery_reasserts_rmii_pinmux() {
        let mut rings = vec![0; SIZE / 4];
        let mut nic = nic(&mut rings);
        nic.io.set(GPIO3A_IOMUX, 0);
        nic.io.set(GPIO3B_IOMUX, 0);
        assert_eq!(nic.restart(), Ok(()));
        assert_eq!((nic.io.get(GPIO3A_IOMUX), nic.io.get(GPIO3B_IOMUX)), (0x5500, 0x0555));
    }

    #[test]
    fn gmac_safe_wakes_powered_down_phy_before_dma_swr() {
        let wrote_phy = |writes: &[(u64, u32)], reg: u8, data: u32| {
            let cmd = u32::from(reg) << 6 | 5 << 2 | 3;
            writes.windows(2).any(|pair| pair == [(DATA, data), (MDIO, cmd)])
        };
        for bmcr in [0x1800, 0x1400] { // Auto-negotiation enabled, powered down or isolated.
            let io = mock(0x011a);
            io.dev.borrow_mut().phy[usize::from(mii::BMCR)] = bmcr;
            assert_eq!(Gmac::reset_and_probe(&io), Ok((0, true)));
            let writes = io.writes();
            let srst = writes.iter().position(|w| *w == (SRST8, hiword(1 << 9, 1 << 9))).unwrap();
            let swr = writes.iter().position(|w| *w == (BUS, bits::BUS_SWR)).unwrap();
            assert!(srst < swr);
            assert!(wrote_phy(&writes[..srst], EXT_DATA, 0x0234), "disable auto-sleep before reset");
            assert!(wrote_phy(&writes[..srst], mii::BMCR, 0x1000), "wake PHY before reset");
            assert!(wrote_phy(&writes[swr + 1..], mii::ANAR, 0x01e1));
            assert!(wrote_phy(&writes[swr + 1..], mii::BMCR, 0x1200));
        }
    }

    #[test]
    fn gmac_safe_yt8512_disables_autosleep_and_restarts_an_once() {
        for id in [0x011a, 0x0128, 0x0140] {
            let io = mock(id);
            let (phy, yt8512) = Gmac::reset_and_probe(&io).unwrap();
            assert_eq!(yt8512, id != 0x0140);
            assert_eq!(io.dev.borrow().sleep, if yt8512 { 0x0234 } else { 0x8234 });
            let cmd = |reg: u8| (u32::from(reg) << 6) | (5 << 2) | 3;
            let writes = io.writes();
            let reset = writes.iter().position(|w| *w == (BUS, bits::BUS_SWR)).unwrap();
            let anar = writes.iter().position(|w| *w == (MDIO, cmd(mii::ANAR))).unwrap();
            let bmcr = writes.iter().position(|w| *w == (MDIO, cmd(mii::BMCR))).unwrap();
            assert!(reset < anar && anar < bmcr);
            assert_eq!(writes[anar - 1], (DATA, 0x01e1));
            assert_eq!(writes[bmcr - 1], (DATA, 0x1200));
            assert_eq!(writes.iter().filter(|w| **w == (MDIO, cmd(mii::BMCR))).count(), 1);
            io.dev.borrow_mut().phy[usize::from(mii::BMSR)] = mii::BMSR_LINK | mii::BMSR_ANEGCOMPLETE;
            io.dev.borrow_mut().phy[usize::from(mii::ANLPAR)] = mii::ADV_10FULL;
            if yt8512 {
                for spec in [0x6400, 0x6800] {
                    io.dev.borrow_mut().phy[usize::from(YT8512_STATUS)] = spec;
                    assert_eq!(link(&io, phy, yt8512), Ok(None), "PHY not ready {spec:#x}");
                }
                for spec in [0x8c00, 0xcc00, 0xffff] {
                    io.dev.borrow_mut().phy[usize::from(YT8512_STATUS)] = spec;
                    assert_eq!(link(&io, phy, yt8512), Err(InvalidLinkSample), "invalid PHY status {spec:#x}");
                }
                io.dev.borrow_mut().phy[usize::from(YT8512_STATUS)] = 0x4c00;
                assert_eq!(link(&io, phy, true), Ok(Some((true, false))));
            } else {
                assert_eq!(link(&io, phy, false), Ok(Some((false, true))));
                for reg in [mii::BMCR, mii::ANAR, mii::ANLPAR].map(usize::from) {
                    let valid = io.dev.borrow().phy[reg];
                    io.dev.borrow_mut().phy[reg] = 0xffff;
                    assert_eq!(link(&io, phy, false), Err(InvalidLinkSample));
                    io.dev.borrow_mut().phy[reg] = valid;
                }
                assert!(!writes.contains(&(MDIO, cmd(EXT_ADDR))));
            }
            io.dev.borrow_mut().phy[usize::from(mii::BMSR)] = mii::BMSR_LINK;
            assert_eq!(link(&io, phy, yt8512), Ok(None), "AN must complete");
            if !yt8512 {
                io.dev.borrow_mut().phy[usize::from(mii::BMCR)] = 1 << 13;
                assert_eq!(link(&io, phy, false), Ok(Some((true, false))), "forced 100/half");
            }
        }
    }

    #[test]
    fn gmac_safe_bad_mdio_samples_preserve_dma_until_carrier_loss() {
        let mut rings = vec![0; SIZE / 4];
        let mut nic = nic(&mut rings);
        resolve(&mut nic);
        let up_since = nic.link_up_us;
        let up = mii::BMSR_LINK | mii::BMSR_ANEGCOMPLETE;
        nic.io.clear_writes();
        for (sent, (busy, status, spec)) in [
            (bits::MII_BUSY, up, 0x6c00), (0, 0xffff, 0x6c00), (0, up, 0xffff), (0, up, 0x8c00),
        ].into_iter().enumerate() {
            nic.io.set(MDIO, busy);
            nic.io.dev.borrow_mut().phy[usize::from(mii::BMSR)] = status;
            nic.io.dev.borrow_mut().phy[usize::from(YT8512_STATUS)] = spec;
            nic.io.delay_us(1_000_000);
            assert_eq!(nic.next_look_ns(), 0);
            let now = nic.io.now_us();
            nic.refresh_link();
            assert_eq!(nic.check_link, now + 1_000_000, "a link that is up is looked at once a second");
            assert_eq!(nic.mode, Some((true, true)));
            assert!(nic.tx_queue(&[7; 64]));
            rings[(TX + sent) * DESC / 4] = 0;
        }
        resolve(&mut nic);
        assert_eq!(nic.link_up_us, up_since);
        assert!(nic.io.writes().iter().all(|&(addr, _)| addr == MDIO));
        // One latched drop or one misread speed between good samples changes nothing.
        for (status, spec) in [(1 << 3, 0x6c00), (up, 0x2c00), (1 << 3, 0x6c00)] {
            nic.io.dev.borrow_mut().phy[usize::from(mii::BMSR)] = status;
            nic.io.dev.borrow_mut().phy[usize::from(YT8512_STATUS)] = spec;
            nic.io.delay_us(LINK_UP_POLL_US);
            nic.refresh_link();
            assert_eq!(nic.candidate.map(|(_, n)| n), Some(1));
            resolve(&mut nic);
            assert_eq!((nic.mode, nic.candidate, nic.link_up_us), (Some((true, true)), None, up_since));
        }
        assert!(nic.io.writes().iter().all(|&(addr, _)| addr == MDIO));
        nic.io.dev.borrow_mut().phy[usize::from(YT8512_STATUS)] = 0x2c00; // 10/full, for good
        confirm(&mut nic);
        assert_eq!(nic.mode, Some((false, true)));
        nic.io.dev.borrow_mut().phy[usize::from(mii::BMSR)] = 1 << 3; // AN capable, no carrier
        confirm(&mut nic);
        assert_eq!(nic.mode, None);
        assert!(nic.io.writes().ends_with(&[(OP, OP_IDLE), (MAC, 0)]));
        assert!(!nic.tx_queue(&[7; 64]));
    }

    #[test]
    fn gmac_safe_link_up_orders_con5_mac_then_dma_start_and_rx_poll() {
        let mut rings = vec![0; SIZE / 4];
        let mut nic = nic(&mut rings);
        assert_eq!(nic.io.writes_to(OP), [OP_IDLE]);
        assert!(nic.io.writes_to(RX_POLL).is_empty());
        nic.io.dev.borrow_mut().flush_stuck = true;
        resolve(&mut nic);
        assert_eq!(nic.mode, None);
        assert!(nic.io.writes_to(CON5).is_empty(), "speed change while TX FIFO is busy");
        nic.io.dev.borrow_mut().flush_stuck = false;
        nic.io.delay_us(LINK_POLL_US);
        nic.refresh_link();
        assert_eq!((nic.recoveries, nic.dma_fault), (1, false), "a DMA that will not flush is reset");
        nic.io.clear_writes();
        resolve(&mut nic);
        let writes: Vec<_> = nic.io.writes().into_iter().filter(|&(reg, _)| reg != MDIO).collect();
        assert_eq!(writes, [
            (OP, OP_IDLE), (OP, OP_IDLE | OP_FTF), (CON5, hiword(RMII_SPEED, RMII_SPEED)),
            (STATUS, 0x0001_ffff), (MAC, 0xc88c), (OP, OP_IDLE | bits::OP_ST | bits::OP_SR), (RX_POLL, 1),
        ]);
        nic.io.clear_writes();
        nic.io.set(STATUS, bits::ST_RU);
        assert_eq!(nic.poll_rx(&mut []), RxPoll::Empty);
        assert_eq!(nic.io.writes(), [(STATUS, bits::ST_RU), (RX_POLL, 1)]);
        nic.io.dev.borrow_mut().phy[usize::from(mii::BMSR)] = 0;
        confirm(&mut nic);
        assert_eq!(nic.mode, None);
        assert!(nic.io.writes().ends_with(&[(OP, OP_IDLE), (MAC, 0)]));
        nic.io.set(STATUS, 1 << 17);
        nic.io.clear_writes();
        resolve(&mut nic);
        assert_eq!(nic.mode, None);
        assert!(nic.io.writes_to(CON5).is_empty(), "speed change while RX DMA is busy");
        assert_eq!(nic.io.writes_to(OP), [OP_IDLE]);
    }

    #[test]
    fn gmac_safe_tx_burst_fills_the_ring_under_one_doorbell() {
        let mut rings = vec![0; SIZE / 4];
        let ring = rings.as_mut_ptr();
        let mut nic = nic(&mut rings);
        // SAFETY: the ring outlives the card, and the card holds no reference into it.
        let word = |i: usize, n: usize| unsafe { ring.add((TX + i) * DESC / 4 + n) };
        assert!(!nic.tx_queue(&[0; 60]), "no link");
        resolve(&mut nic);
        nic.io.clear_writes();
        for n in 0..TX_N {
            assert!(nic.tx_queue(&[n as u8; 60]), "slot {n}");
        }
        assert!(!nic.tx_queue(&[0; 60]), "a full ring takes no frame");
        assert!(nic.io.writes().is_empty(), "the burst's doorbell is its caller's");
        nic.tx_kick();
        assert_eq!(nic.io.writes(), [(STATUS, 1 << 2), (TX_POLL, 1)]);
        for n in 0..TX_N {
            let (w0, w1) = unsafe { (word(n, 0).read_volatile(), word(n, 1).read_volatile()) };
            assert_eq!(w0, GmacDesc::OWN);
            assert_eq!(w1, TDES1_FS | TDES1_LS | 60 | if n == TX_N - 1 { DESC_END_OF_RING } else { 0 }
                | if n % TX_IRQ_STRIDE == TX_IRQ_STRIDE - 1 { TDES1_IC } else { 0 });
            assert_eq!(unsafe { nic.buf(TX + n).read() }, n as u8);
        }
        // The DMA hands back in order: a slot behind one it still owns stays its own.
        for n in [0, 1, 3] {
            unsafe { word(n, 0).write_volatile(0) };
        }
        nic.io.clear_writes();
        assert!(nic.tx_frame(&[7; 64]) && nic.tx_frame(&[8; 64]));
        assert!(!nic.tx_frame(&[9; 64]));
        assert_eq!(nic.io.writes_to(TX_POLL), [1, 1], "a refused frame rings nothing");
        assert!(!nic.tx_queue(&[]) && !nic.tx_queue(&[0; RX_BUF_LEN as usize + 1]));
    }

    #[test]
    fn a_discard_does_not_hide_the_next_receive_descriptor() {
        let mut rings = vec![0; SIZE / 4];
        let mut nic = nic(&mut rings);
        resolve(&mut nic);
        let mut rx = [0xaa; makepad_os_core::net_proto::ETH_MAX_FRAME];
        rings[0] = (1522 << 16) | (3 << 8);
        rings[DESC / 4] = (64 << 16) | (1 << 15) | (3 << 8);
        rings[2 * DESC / 4] = (64 << 16) | (3 << 8);
        for i in 0..2 {
            assert_eq!(nic.poll_rx(&mut rx), RxPoll::Discarded);
            assert_eq!(rings[i * DESC / 4], GmacDesc::OWN);
            assert!(rx.iter().all(|&b| b == 0xaa));
        }
        assert_eq!(nic.poll_rx(&mut rx), RxPoll::Frame(60));
        assert_eq!(rx[..60], [0; 60]);
        assert_eq!(rx[60], 0xaa);
        assert_eq!(nic.poll_rx(&mut rx), RxPoll::Empty);
        assert!(nic.debug_summary().contains("rx_count=2 "));
        assert!(nic.drain_and_stop());
    }

    #[test]
    fn gmac_safe_silent_link_recovers_without_a_cap() {
        let mut rings = vec![0; SIZE / 4];
        let mut nic = nic(&mut rings);
        resolve(&mut nic);
        nic.io.delay_us(RX_SILENCE_US);
        rings[0] = (64 << 16) | (3 << 8);
        assert_eq!(nic.poll_rx(&mut [0; 64]), RxPoll::Frame(60));
        assert_eq!(nic.recoveries, 0, "a frame pending on the deadline must be drained");
        nic.io.delay_us(RX_SILENCE_US);
        nic.refresh_link();
        assert_eq!(nic.recoveries, 0, "a link that has received a frame stays up");
        nic.io.dev.borrow_mut().phy[usize::from(mii::BMSR)] = 0;
        confirm(&mut nic);
        let mut last = 0;
        for attempt in 1..=8 {
            resolve(&mut nic);
            assert_eq!((nic.mode, nic.rx_count), (Some((true, true)), 0));
            nic.io.dev.borrow_mut().sleep |= YT8512_SLEEP_EN;
            while nic.recoveries < attempt {
                nic.io.delay_us(LINK_POLL_US);
                nic.refresh_link();
            }
            let now = nic.io.now_us();
            assert!(now - nic.link_up_us.min(now) >= RX_SILENCE_US);
            if attempt > 1 {
                let gap = (RECOVERY_MIN_US << (attempt - 2).min(5)).min(RECOVERY_MAX_US);
                assert!((gap..gap + 5_000_000).contains(&(now - last)), "attempt {attempt} after {} us", now - last);
            }
            last = now;
            assert_eq!(nic.mode, None);
            assert_eq!((nic.io.get(OP), nic.io.get(MAC)), (OP_IDLE, 0));
            assert_eq!(nic.io.dev.borrow().sleep & YT8512_SLEEP_EN, 0);
            assert_eq!(nic.io.dev.borrow().phy[usize::from(mii::BMSR)] & mii::BMSR_ANEGCOMPLETE, 0);
        }
    }

    #[test]
    fn gmac_safe_wedged_rings_are_reset_and_send_again() {
        let mut rings = vec![0; SIZE / 4];
        let ring = rings.as_mut_ptr();
        let mut nic = nic(&mut rings);
        // SAFETY: the ring outlives the card, and the card holds no reference into it.
        let own = |i: usize, v: u32| unsafe { ring.add(i * DESC / 4).write_volatile(v) };
        let wait = |nic: &mut Gmac, us: u64| for _ in 0..us / LINK_POLL_US {
            nic.io.delay_us(LINK_POLL_US);
            nic.refresh_link();
        };
        resolve(&mut nic);
        nic.rx_count = 1;
        // One completion per second is slow, not wedged. Nor is a look after a long absence.
        for _ in 0..8 { assert!(nic.tx_frame(&[1; 60])); }
        for i in 0..8 {
            wait(&mut nic, 1_000_000);
            own(TX + i, 0);
        }
        wait(&mut nic, LINK_POLL_US);
        nic.io.delay_us(60_000_000);
        assert!(nic.tx_frame(&[1; 60]));
        nic.refresh_link();
        assert_eq!((nic.recoveries, nic.tx_free), (0, TX_N - 1));
        for attempt in 1..=4 {
            nic.rx_count = 1;
            while nic.tx_queue(&[2; 60]) {}
            nic.io.clear_writes();
            let due = nic.recover_after.max(nic.io.now_us() + STALL_US);
            while nic.recoveries < attempt { wait(&mut nic, LINK_POLL_US); }
            assert!((due..due + 2 * LINK_UP_POLL_US).contains(&nic.io.now_us()), "attempt {attempt}");
            assert_eq!((nic.recoveries, nic.mode, nic.tx_free), (attempt, None, TX_N));
            assert!(nic.io.writes_to(BUS).contains(&bits::BUS_SWR));
            resolve(&mut nic);
            assert!(nic.tx_frame(&[3; 60]), "the reset ring takes frames again");
        }
        // A frame held in the receive FIFO while the DMA owns every descriptor.
        own(TX, 0);
        nic.recover_after = 0;
        nic.rx_count = 1;
        nic.io.set(MAC_DEBUG, 1 << 8);
        wait(&mut nic, STALL_US);
        assert_eq!(nic.recoveries, 4);
        wait(&mut nic, LINK_UP_POLL_US);
        assert_eq!(nic.recoveries, 5);
    }

    #[test]
    fn gmac_safe_a_wedged_transmitter_does_not_block_the_handoff() {
        let mut rings = vec![0; SIZE / 4];
        let mut nic = nic(&mut rings);
        resolve(&mut nic);
        assert!(nic.tx_frame(&[1; 60]));
        assert!(nic.drain_and_stop(), "an unsent frame is dropped once the DMA has stopped");
        nic.io.set(STATUS, 1 << 20);
        assert!(!nic.drain_and_stop(), "a running DMA still owns its memory");
    }

    #[test]
    fn stall_clock_counts_from_the_first_look_without_progress() {
        let mut clock = StallClock::default();
        assert_eq!(clock.observe(100, false), 0);
        assert_eq!(clock.observe(130, false), 30);
        assert_eq!(clock.observe(140, true), 0);
        assert_eq!(clock.observe(900, false), 0);
        assert_eq!(clock.observe(905, false), 5);
    }
}
