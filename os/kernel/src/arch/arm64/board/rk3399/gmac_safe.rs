//! Polled DWMAC1000. Descriptor words and packet buffers use a single Normal-NC mapping.
//! Only DMA owns a descriptor with OWN set. The CPU publishes OWN after every other store.
#[cfg(not(test))]
use super::{mm_heap, mmu, rk3399_boot::{soc_mmio, PhysMmio}};
#[cfg(test)]
extern crate alloc;
#[cfg(test)]
use std::println as kprintln;
#[cfg(test)]
type PhysMmio = makepad_os_rk3399_soc::mmio::MockMmio<tests::MacPhy>;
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
const MDIO: u64 = MAC + 0x10;
const DATA: u64 = MAC + 0x14;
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
const N: usize = 16;
/// Normal 16-byte DWMAC 3.50a descriptor (RK3399 `Enhanced descriptors: N`, `ATDS=0`).
/// Normal-mode RBS1/TBS1 is 11 bits (`0..=2047`), so each slot holds 1536 bytes (`0x600`)
/// while buffers remain 2048-byte spaced; RER/TER live at bit 25 of word 1; FS/LS live at
/// bits 29/30 of TDES1.
const DESC: usize = 16;
const RX_BUF_LEN: u32 = 1536; // 0x600: fits in normal-descriptor 11-bit RBS1[10:0]
const DESC_END_OF_RING: u32 = 1 << 25; // RER / TER in normal DWMAC 3.50a descriptors
const TDES1_FS: u32 = 1 << 29;
const TDES1_LS: u32 = 1 << 30;
const RX: usize = 0;
const TX: usize = N;
const BUFFERS: usize = 4096;
const SIZE: usize = BUFFERS + 2 * N * GmacDesc::BUFFER;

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

fn link(io: &PhysMmio, phy: u8, yt8512: bool) -> Option<(bool, bool)> {
    mdio(io, phy, mii::BMSR, None)?; // BMSR.link is latched low
    let status = mdio(io, phy, mii::BMSR, None)?;
    if status == 0xffff || status & mii::BMSR_LINK == 0 {
        return None;
    }
    if !yt8512 {
        let control = mdio(io, phy, mii::BMCR, None)?;
        if control == 0xffff {
            return None;
        }
        if control & mii::BMCR_ANENABLE == 0 {
            return Some((control & (1 << 13) != 0, control & (1 << 8) != 0));
        }
    }
    if status & mii::BMSR_ANEGCOMPLETE == 0 {
        return None;
    }
    if yt8512 {
        let spec = mdio(io, phy, YT8512_STATUS, None)?;
        let ready = (1 << 11) | (1 << 10);
        let speed = spec >> 14;
        if spec & ready != ready || speed > 1 {
            return None;
        }
        return Some((speed == 1, spec & (1 << 13) != 0));
    }
    let local = mdio(io, phy, mii::ANAR, None)?;
    let partner = mdio(io, phy, mii::ANLPAR, None)?;
    if local == 0xffff || partner == 0xffff {
        return None;
    }
    let common = local & partner;
    for (bit, fast, full) in [(8, true, true), (7, true, false), (6, false, true), (5, false, false)] {
        if common & (1 << bit) != 0 {
            return Some((fast, full));
        }
    }
    None
}

pub struct Gmac {
    io: PhysMmio,
    phy: u8,
    yt8512: bool,
    va: usize,
    pa: u32,
    rx: usize,
    tx: usize,
    mode: Option<(bool, bool)>,
    check_link: u64,
    link_up_us: u64,
    rx_count: u64,
    recoveries: u8,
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
        io.write32(BUS, bits::BUS_SWR);
        if poll_until(io, 200_000, || io.read32(BUS) & bits::BUS_SWR == 0).is_err() {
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
            io, phy, yt8512, va, pa, rx: 0, tx: 0, mode: None, check_link: 0,
            link_up_us: 0, rx_count: 0, recoveries: 0,
        };
        let io = &nic.io;
        for i in 0..N {
            nic.publish(i, rx_normal_desc(nic.buf_pa(i), i == N - 1));
            nic.publish(TX + i, tx_idle_desc(nic.buf_pa(TX + i), i == N - 1));
        }
        io.write32(MAC + 0x40, (1 << 31) | u32::from(u16::from_le_bytes([mac[4], mac[5]])));
        io.write32(MAC + 0x44, u32::from_le_bytes(mac[..4].try_into().unwrap()));
        io.write32(MAC + 4, 0); // perfect unicast plus broadcasts
        // Normal 16-byte descriptors, fixed burst, address-aligned beats, PBL=8.
        io.write32(BUS, (1 << 25) | (1 << 16) | (8 << 8));
        io.write32(MAC + 0x1028, 0x0011_0001); // AXI bus mode (matches RK3399)
        io.write32(MAC + 0x101c, 0); // polled
        io.write32(MAC + 0x100c, nic.pa);
        io.write32(MAC + 0x1010, nic.pa + (TX * DESC) as u32);
        io.write32(OP, OP_IDLE);
        nic.refresh_link();
        nic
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
            "phy={} mode={:?} rx_count={} recoveries={} bmcr={b0:?} bmsr={b1:?} anar={b4:?} lpa={b5:?} \
             phy11={phy11:x?} ext2027={ext2027:x?} bus={bus:#x} st={st:#x} mac={mac:#x} op={op:#x} \
             cur_rx={cur_rx:#x} rdes0={r0:#x} rdes1={r1:#x} con5={:#x} con6={:#x} g5={:#x} g6={:#x} \
             g31={:#x} g32={:#x} cs19={:#x} srst8={:#x} mac_dbg={:#x} flt={:#x} addr0={:#x}/{:#x} \
             missed={:#x} mmc_rx={:#x} mmc_crc={:#x} g3a={:#x} g3b={:#x} p3a={:#x} p3b={:#x} vsel={:#x}",
            self.phy, self.mode, self.rx_count, self.recoveries,
            self.io.read32(CON5), self.io.read32(CON6), gate(5), gate(6), gate(31), gate(32),
            self.io.read32(CLKSEL19), self.io.read32(SRST8), self.io.read32(MAC + 0x24),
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

    fn recover_rx(&mut self) -> Result<(), &'static str> {
        self.recoveries += 1;
        kprintln!("[gmac] RX stall recovery #{}: {}", self.recoveries, self.debug_summary());
        self.mode = None;
        self.program_link(None)?;
        enable_clocks(&self.io);
        configure_rmii_pins(&self.io);
        configure_rmii(&self.io);
        fence();
        if self.io.read32(CON5) & u32::from(RMII_MASK) != u32::from(RMII_100M) || self.io.read32(CLKSEL19) & (1 << 4) == 0
            || self.io.read32(GPIO3A_IOMUX) & u32::from(RMII_GPIO3A_MASK) != u32::from(RMII_GPIO3A_IOMUX)
            || self.io.read32(GPIO3B_IOMUX) & u32::from(RMII_GPIO3B_MASK) != u32::from(RMII_GPIO3B_IOMUX)
            || CLOCK_GATES.iter().any(|&(n, mask)| self.io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * n) & u32::from(mask) != 0)
        {
            return Err("RMII pins, mode or clocks did not latch");
        }
        restart_an(&self.io, self.phy, self.yt8512)
    }

    fn refresh_link(&mut self) {
        let now = self.io.now_us();
        if now < self.check_link {
            return;
        }
        self.check_link = now + 250_000;
        let mode = link(&self.io, self.phy, self.yt8512);
        if mode != self.mode {
            if let Err(e) = self.program_link(mode) {
                self.mode = None;
                kprintln!("[gmac] {e}");
                return;
            }
            self.mode = mode;
            super::raw_net::set_link_mbps(match mode {
                Some((fast, _)) => if fast { 100 } else { 10 },
                None => 0,
            });
            if let Some((fast, full)) = mode {
                self.link_up_us = self.io.now_us();
                self.rx_count = 0;
                kprintln!(
                    "[gmac] PHY {} link {} Mbps {} duplex",
                    self.phy,
                    if fast { 100 } else { 10 },
                    if full { "full" } else { "half" }
                );
            }
        } else if mode.is_some() && self.rx_count == 0 && self.recoveries < 2 && now - self.link_up_us >= 15_000_000 {
            // poll_rx checks the link before draining the ring. A descriptor can have
            // arrived on this very poll, while rx_count still reads zero.
            if unsafe { self.word(RX + self.rx, 0).read_volatile() } & GmacDesc::OWN == 0 {
                return;
            }
            if let Err(e) = self.recover_rx() {
                kprintln!("[gmac] RX stall recovery #{} failed: {e}", self.recoveries);
            }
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

    pub fn poll_rx(&mut self, out: &mut [u8]) -> Option<usize> {
        self.refresh_link();
        let i = RX + self.rx;
        let status = unsafe { self.word(i, 0).read_volatile() };
        if status & GmacDesc::OWN != 0 {
            if self.mode.is_some() && self.io.read32(STATUS) & bits::ST_RU != 0 {
                self.io.write32(STATUS, bits::ST_RU);
                self.io.write32(RX_POLL, 1);
            }
            return None;
        }
        fence();
        let received = GmacDesc::rx_length(status);
        if received.is_some() {
            self.rx_count += 1;
        }
        let len = received.filter(|&n| n <= out.len());
        if let Some(n) = len {
            unsafe { core::ptr::copy_nonoverlapping(self.buf(i), out.as_mut_ptr(), n) };
        }
        self.publish(i, rx_normal_desc(self.buf_pa(i), self.rx == N - 1));
        self.rx = (self.rx + 1) % N;
        self.io.write32(STATUS, bits::ST_RU);
        if self.mode.is_some() {
            self.io.write32(RX_POLL, 1);
        }
        len
    }

    pub fn tx_frame(&mut self, frame: &[u8]) -> bool {
        let i = TX + self.tx;
        let Some(desc) = tx_normal_desc(self.buf_pa(i), frame.len(), self.tx == N - 1) else { return false };
        if self.mode.is_none() || unsafe { self.word(i, 0).read_volatile() } & GmacDesc::OWN != 0 {
            return false;
        }
        fence();
        unsafe { core::ptr::copy_nonoverlapping(frame.as_ptr(), self.buf(i), frame.len()) };
        self.publish(i, desc);
        self.tx = (self.tx + 1) % N;
        self.io.write32(STATUS, 1 << 2);
        self.io.write32(TX_POLL, 1);
        true
    }

    pub fn drain_and_stop(&mut self) -> bool {
        let drained =
            poll_until(&self.io, 100_000, || (TX..TX + N).all(|i| unsafe { self.word(i, 0).read_volatile() } & GmacDesc::OWN == 0)).is_ok();
        self.io.delay_us(5000);
        self.io.modify32(OP, (1 << 13) | (1 << 1), 0);
        let stopped = poll_until(&self.io, 100_000, || self.io.read32(STATUS) & ((7 << 20) | (7 << 17)) == 0).is_ok();
        self.io.modify32(MAC, (1 << 3) | (1 << 2), 0);
        fence();
        drained && stopped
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
        nic.io.delay_us(250_000);
        nic.refresh_link();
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

    #[test]
    fn gmac_safe_recover_rx_reasserts_rmii_pinmux() {
        let mut rings = vec![0; SIZE / 4];
        let mut nic = nic(&mut rings);
        nic.io.set(GPIO3A_IOMUX, 0);
        nic.io.set(GPIO3B_IOMUX, 0);
        assert_eq!(nic.recover_rx(), Ok(()));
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
                for spec in [0x6400, 0x6800, 0x8c00, 0xffff] {
                    io.dev.borrow_mut().phy[usize::from(YT8512_STATUS)] = spec;
                    assert_eq!(link(&io, phy, yt8512), None, "invalid PHY status {spec:#x}");
                }
                io.dev.borrow_mut().phy[usize::from(YT8512_STATUS)] = 0x4c00;
                assert_eq!(link(&io, phy, true), Some((true, false)));
            } else {
                assert_eq!(link(&io, phy, false), Some((false, true)));
                assert!(!writes.contains(&(MDIO, cmd(EXT_ADDR))));
            }
            io.dev.borrow_mut().phy[usize::from(mii::BMSR)] = mii::BMSR_LINK;
            assert_eq!(link(&io, phy, yt8512), None, "AN must complete");
            if !yt8512 {
                io.dev.borrow_mut().phy[usize::from(mii::BMCR)] = 1 << 13;
                assert_eq!(link(&io, phy, false), Some((true, false)), "forced 100/half");
            }
        }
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
        nic.io.clear_writes();
        resolve(&mut nic);
        let writes: Vec<_> = nic.io.writes().into_iter().filter(|&(reg, _)| reg != MDIO).collect();
        assert_eq!(writes, [
            (OP, OP_IDLE), (OP, OP_IDLE | OP_FTF), (CON5, hiword(RMII_SPEED, RMII_SPEED)),
            (STATUS, 0x0001_ffff), (MAC, 0xc88c), (OP, OP_IDLE | bits::OP_ST | bits::OP_SR), (RX_POLL, 1),
        ]);
        nic.io.clear_writes();
        nic.io.set(STATUS, bits::ST_RU);
        assert_eq!(nic.poll_rx(&mut []), None);
        assert_eq!(nic.io.writes(), [(STATUS, bits::ST_RU), (RX_POLL, 1)]);
        nic.io.dev.borrow_mut().phy[usize::from(mii::BMSR)] = 0;
        nic.io.delay_us(250_000);
        nic.refresh_link();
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
    fn gmac_safe_rx_stall_triggers_bounded_recovery() {
        let mut rings = vec![0; SIZE / 4];
        let mut nic = nic(&mut rings);
        resolve(&mut nic);
        nic.io.delay_us(15_000_000);
        rings[0] = (64 << 16) | (3 << 8);
        assert_eq!(nic.poll_rx(&mut [0; 64]), Some(60));
        assert_eq!(nic.recoveries, 0, "a frame pending on the deadline must be drained");
        nic.io.delay_us(15_000_000);
        nic.refresh_link();
        assert_eq!(nic.recoveries, 0, "a link that has received a frame stays up");
        nic.io.dev.borrow_mut().phy[usize::from(mii::BMSR)] = 0;
        nic.io.delay_us(250_000);
        nic.refresh_link();
        for attempt in 1..=2 {
            resolve(&mut nic);
            assert_eq!(nic.rx_count, 0);
            nic.io.delay_us(14_749_000);
            nic.refresh_link();
            assert_eq!(nic.recoveries, attempt - 1, "premature recovery");
            nic.io.dev.borrow_mut().sleep |= YT8512_SLEEP_EN;
            nic.io.delay_us(251_000);
            nic.refresh_link();
            assert_eq!(nic.recoveries, attempt);
            assert_eq!(nic.mode, None);
            assert_eq!(nic.io.get(OP), OP_IDLE);
            assert_eq!(nic.io.get(MAC), 0);
            assert_eq!(nic.io.dev.borrow().sleep & YT8512_SLEEP_EN, 0);
            assert_eq!(nic.io.dev.borrow().phy[usize::from(mii::BMSR)] & mii::BMSR_ANEGCOMPLETE, 0);
        }
        resolve(&mut nic);
        nic.io.clear_writes();
        nic.io.delay_us(15_000_000);
        nic.refresh_link();
        assert_eq!(nic.recoveries, 2);
        assert_eq!(nic.mode, Some((true, true)));
        assert!(nic.io.writes_to(OP).is_empty(), "third recovery must not stop DMA");
    }
}
