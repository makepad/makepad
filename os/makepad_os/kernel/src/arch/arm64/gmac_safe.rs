//! Polled DWMAC1000. Descriptor words and packet buffers use a single Normal-NC mapping.
//! Only DMA owns a descriptor with OWN set. The CPU publishes OWN after every other store.
use super::{mm_heap, mmu, rk3399_boot::{soc_mmio, PhysMmio}};
use core::arch::asm;
use makepad_os_core::arm64::GmacDesc;
use makepad_os_rk3399_soc::{
    cru_grf::{hiword, CRU_BASE, CRU_CLKGATE_CON0, CRU_CLKSEL_CON0, CRU_SOFTRST_CON0, GRF_BASE, PMU_BASE},
    gpio::{dho900::GMAC_PHY_RESET, Gpio},
    mmio::{poll_until, MmioSpace},
};

const MAC: u64 = 0xfe30_0000;
const CON5: u64 = GRF_BASE + 0xc214;
const CON6: u64 = GRF_BASE + 0xc218;
const BUS: u64 = MAC + 0x1000;
const TX_POLL: u64 = MAC + 0x1004;
const RX_POLL: u64 = MAC + 0x1008;
const STATUS: u64 = MAC + 0x1014;
const OP: u64 = MAC + 0x1018;
const MDIO: u64 = MAC + 0x10;
const DATA: u64 = MAC + 0x14;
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
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
}

fn enable(io: &PhysMmio) -> Result<(), &'static str> {
    for (reg, mask) in [(6, 0xfe0), (32, 0xf), (5, 0x3e0), (31, 1 << 4)] {
        io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * reg, hiword(mask, 0));
    }
    io.modify32(PMU_BASE + 0x14, 1 << 25, 0);
    poll_until(io, 10000, || io.read32(PMU_BASE + 0x18) & (1 << 25) == 0).map_err(|_| "GMAC power domain")?;
    io.modify32(PMU_BASE + 0x60, 1 << 23, 0);
    poll_until(io, 10000, || (io.read32(PMU_BASE + 0x64) | io.read32(PMU_BASE + 0x68)) & (1 << 23) == 0).map_err(|_| "GMAC bus idle")?;
    io.write32(CRU_BASE + CRU_SOFTRST_CON0 + 8 * 4, hiword(1 << 9, 0));
    io.write32(CRU_BASE + CRU_CLKSEL_CON0 + 19 * 4, hiword(1 << 4, 1 << 4)); // external clkin_gmac
    // Match live RK3399 RMII config: phy_intf_sel=4 (RMII), rmii_speed=100M, rmii_mode=1, rmii_clk_sel=25MHz.
    io.write32(CON5, hiword((7 << 9) | (1 << 7) | (1 << 6) | (1 << 3), (4 << 9) | (1 << 7) | (1 << 6) | (1 << 3)));
    io.write32(CON6, hiword(0xffff, 0));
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

fn reset_phy(io: PhysMmio) {
    let gpio = Gpio::new(io);
    gpio.set_output(GMAC_PHY_RESET, false);
    io.delay_us(15_000);
    gpio.write(GMAC_PHY_RESET, true);
    io.delay_us(60_000);
}

fn probe(io: &PhysMmio) -> Option<u8> {
    (0..32).find(|&phy| matches!(mdio(io,phy,1,None),Some(bits) if bits != 0 && bits != 0xffff))
}

fn link(io: &PhysMmio, phy: u8) -> Option<(bool, bool)> {
    mdio(io, phy, 1, None)?; // BMSR.link is latched low
    let status = mdio(io, phy, 1, None)?;
    if status == 0xffff || status & 4 == 0 {
        return None;
    }
    let control = mdio(io, phy, 0, None)?;
    if control & (1 << 12) == 0 {
        return Some((control & (1 << 13) != 0, control & (1 << 8) != 0));
    }
    if status & (1 << 5) == 0 {
        return None;
    }
    let common = mdio(io, phy, 4, None)? & mdio(io, phy, 5, None)?;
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
    va: usize,
    pa: u32,
    rx: usize,
    tx: usize,
    mode: Option<(bool, bool)>,
    check_link: u64,
}

impl Gmac {
    pub fn start(mac: [u8; 6]) -> Result<Self, alloc::string::String> {
        use alloc::format;
        let io = soc_mmio();
        enable(&io).map_err(|e| format!("{e}"))?;
        // Reset PHY first so external 50 MHz RMII clkin_gmac is guaranteed running
        // even after Linux shutdown powered the PHY down.
        reset_phy(io);
        if let Some(p) = probe(&io) {
            let _ = mdio(&io, p, 0, Some((1 << 12) | (1 << 9)));
            io.delay_us(20_000);
        }
        // Pulse MAC soft reset in CRU now that clocks and PHY refclk are active.
        io.write32(CRU_BASE + CRU_SOFTRST_CON0 + 8 * 4, hiword(1 << 9, 1 << 9));
        io.delay_us(50);
        io.write32(CRU_BASE + CRU_SOFTRST_CON0 + 8 * 4, hiword(1 << 9, 0));
        io.delay_us(50);
        io.write32(BUS, 1);
        let ready = || poll_until(&io, 200_000, || io.read32(BUS) & 1 == 0);
        if ready().is_err() {
            let bus = io.read32(BUS);
            let ver = io.read32(MAC + 0x20);
            let c5 = io.read32(CON5);
            let g5 = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 5 * 4);
            let g6 = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 6 * 4);
            let g32 = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 32 * 4);
            let cs19 = io.read32(CRU_BASE + CRU_CLKSEL_CON0 + 19 * 4);
            let p0 = mdio(&io, 0, 0, None);
            let p1 = mdio(&io, 0, 1, None);
            let p2 = mdio(&io, 0, 2, None);
            return Err(format!(
                "SWR timeout bus={bus:#x} ver={ver:#x} con5={c5:#x} g5={g5:#x} g6={g6:#x} g32={g32:#x} cs19={cs19:#x} phy0={p0:?}/{p1:?}/{p2:?}"
            ));
        }
        let phy = probe(&io).ok_or_else(|| format!("no Clause 22 PHY"))?;
        let _ = mdio(&io, phy, 0, Some((1 << 12) | (1 << 9)));
        let order = mm_heap::order_for(SIZE, 4096);
        let pa = mm_heap::alloc_frames_below(order, 1 << 32).ok_or_else(|| format!("GMAC DMA32 frames"))?;
        let va = mmu::map_dma_nc(pa, SIZE as u64).map_err(|_| {
            mm_heap::free_frames(pa, order);
            format!("GMAC DMA mapping")
        })?;
        let mut nic = Self { io, phy, va: va as usize, pa: pa as u32, rx: 0, tx: 0, mode: None, check_link: 0 };
        for i in 0..N {
            nic.publish(i, rx_normal_desc(nic.buf_pa(i), i == N - 1));
            nic.publish(TX + i, tx_idle_desc(nic.buf_pa(TX + i), i == N - 1));
        }
        io.write32(MAC + 0x40, (1 << 31) | u32::from(u16::from_le_bytes([mac[4], mac[5]])));
        io.write32(MAC + 0x44, u32::from_le_bytes(mac[..4].try_into().unwrap()));
        io.write32(MAC + 4, 0); // perfect unicast plus broadcasts
        // 16-byte enhanced descriptors (ATDS=0), fixed burst, address-aligned beats, PBL=8.
        io.write32(BUS, (1 << 25) | (1 << 16) | (8 << 8));
        io.write32(MAC + 0x1028, 0x0011_0001); // AXI bus mode (matches RK3399)
        io.write32(MAC + 0x101c, 0); // polled
        io.write32(MAC + 0x100c, nic.pa);
        io.write32(MAC + 0x1010, nic.pa + (TX * DESC) as u32);
        nic.refresh_link();
        io.write32(OP, (1 << 25) | (1 << 21) | (1 << 13) | (1 << 1));
        fence();
        io.write32(RX_POLL, 1);
        Ok(nic)
    }

    pub fn debug_summary(&self) -> alloc::string::String {
        use alloc::format;
        let b0 = mdio(&self.io, self.phy, 0, None);
        let b1 = mdio(&self.io, self.phy, 1, None);
        let b4 = mdio(&self.io, self.phy, 4, None);
        let b5 = mdio(&self.io, self.phy, 5, None);
        let bus = self.io.read32(BUS);
        let st = self.io.read32(STATUS);
        let mac = self.io.read32(MAC);
        let op = self.io.read32(OP);
        let cur_rx = self.io.read32(MAC + 0x104c);
        let r0 = unsafe { self.word(0, 0).read_volatile() };
        let r1 = unsafe { self.word(0, 1).read_volatile() };
        format!(
            "phy={} mode={:?} bmcr={b0:?} bmsr={b1:?} anar={b4:?} lpa={b5:?} bus={bus:#x} st={st:#x} mac={mac:#x} op={op:#x} cur_rx={cur_rx:#x} rdes0={r0:#x} rdes1={r1:#x}",
            self.phy, self.mode
        )
    }

    fn refresh_link(&mut self) {
        let now = self.io.now_us();
        if now < self.check_link {
            return;
        }
        self.check_link = now + 250_000;
        let mode = link(&self.io, self.phy);
        if mode != self.mode {
            self.mode = mode;
            if let Some((fast, full)) = mode {
                let speed = (1 << 7) | (1 << 3);
                self.io.write32(CON5, hiword(speed, if fast { speed } else { 0 }));
                self.io.write32(MAC, (1 << 15) | (u32::from(fast) << 14) | (u32::from(full) << 11) | (1 << 3) | (1 << 2));
                kprintln!(
                    "[gmac] PHY {} link {} Mbps {} duplex",
                    self.phy,
                    if fast { 100 } else { 10 },
                    if full { "full" } else { "half" }
                );
            } else {
                self.io.write32(MAC, 0);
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
            return None;
        }
        fence();
        let len = GmacDesc::rx_length(status).filter(|&n| n <= out.len());
        if let Some(n) = len {
            unsafe { core::ptr::copy_nonoverlapping(self.buf(i), out.as_mut_ptr(), n) };
        }
        self.publish(i, rx_normal_desc(self.buf_pa(i), self.rx == N - 1));
        self.rx = (self.rx + 1) % N;
        self.io.write32(STATUS, 1 << 7); // clear receive-buffer-unavailable
        self.io.write32(RX_POLL, 1);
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
