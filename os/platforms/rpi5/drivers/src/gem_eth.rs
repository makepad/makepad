//! Single-owner Cadence GEM, relative to BAR1 + ETH. See docs/hw-specs/rpi5-rp1-io.md §4.
//! Descriptors must be NormalNcDma: adjacent 16-byte slots share cache lines
//! across owners. The payload pool has separate, cache-line isolated buffers.

use core::mem::size_of;
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::hal::HalError;
use makepad_os_core::net_proto::{NetDevice, NetLink, ETH_MAX_FRAME, ETH_MIN_FRAME};

use crate::dma::alloc_rp1;
use crate::dsb;
use crate::msix::Mode;
use crate::pcie::Rp1DmaAddr;
use crate::phy_bcm54213::{Bcm54213, Mdio, MPE};

pub mod reg {
    pub const NCR: u32 = 0x000;
    pub const NCFGR: u32 = 0x004;
    pub const NSR: u32 = 0x008;
    pub const UR: u32 = 0x00c;
    pub const DMACFG: u32 = 0x010;
    pub const TSR: u32 = 0x014;
    pub const RBQP: u32 = 0x018;
    pub const TBQP: u32 = 0x01c;
    pub const RSR: u32 = 0x020;
    pub const ISR: u32 = 0x024;
    pub const IER: u32 = 0x028;
    pub const IDR: u32 = 0x02c;
    pub const IMR: u32 = 0x030;
    pub const MAN: u32 = 0x034;
    pub const SA1B: u32 = 0x088;
    pub const SA1T: u32 = 0x08c;
    pub const DCFG1: u32 = 0x280;
    pub const TBQPH: u32 = 0x4c8;
    pub const RBQPH: u32 = 0x4d4;
}
use reg::*;

const RXEN: u32 = 1 << 2;
const TXEN: u32 = 1 << 3;
const TSTART: u32 = 1 << 9;
const SPD: u32 = 1;
const FD: u32 = 1 << 1;
const GIGE: u32 = 1 << 10;
const ADDR64: u32 = 1 << 30;
const IRQ_MASK: u32 = (1 << 1) | (1 << 2) | (1 << 4) | (1 << 6) | (1 << 7) | (1 << 10) | (1 << 11);
const RX_USED: u32 = 1;
const RX_WRAP: u32 = 2;
const RX_FRAME: u32 = (1 << 14) | (1 << 15);
const TX_LAST: u32 = 1 << 15;
const TX_WRAP: u32 = 1 << 30;
const TX_USED: u32 = 1 << 31;

pub const RING_LEN: usize = 64;
const BUF_LEN: usize = 2048;
const DESC_LEN: usize = size_of::<Descriptor>();
const RING_BYTES: usize = RING_LEN * DESC_LEN;
const POOL_BYTES: usize = RING_LEN * BUF_LEN;
const PARK: usize = RING_BYTES * 2;

#[repr(C, align(16))]
struct Descriptor {
    lo: u32,
    status: u32,
    hi: u32,
    reserved: u32,
}
const _: () = assert!(DESC_LEN == 16 && ETH_MAX_FRAME <= BUF_LEN);

impl Descriptor {
    fn new(buffer: Rp1DmaAddr, rx: bool, last: bool) -> Self {
        let mut lo = buffer.get() as u32;
        let mut status = 0;
        if rx {
            if last {
                lo |= RX_WRAP;
            }
        } else {
            status = TX_USED | if last { TX_WRAP } else { 0 };
        }
        Self { lo, status, hi: (buffer.get() >> 32) as u32, reserved: 0 }
    }

    fn store(self, rings: &impl DmaMem, off: usize) {
        rings.w32(off, self.lo);
        rings.w32(off + 4, self.status);
        rings.w32(off + 8, self.hi);
        rings.w32(off + 12, self.reserved);
    }
}

/// For cacheable payloads, apply dc cvac / dc ivac to all intersecting lines
/// in the CPU mapping. The driver issues dsb sy after each callback.
pub trait PayloadCache<B: DmaMem> {
    fn clean(&self, pool: &B, off: usize, len: usize);
    fn invalidate(&self, pool: &B, off: usize, len: usize);
}

pub struct NonCached;

impl<B: DmaMem> PayloadCache<B> for NonCached {
    fn clean(&self, _: &B, _: usize, _: usize) {}
    fn invalidate(&self, _: &B, _: usize, _: usize) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsrClear {
    Read,
    WriteOne,
}

/// Offsets of one extra queue's base registers. They use the shared upper words.
#[derive(Clone, Copy)]
pub struct QueueBases {
    pub rbqp: u32,
    pub tbqp: u32,
}

/// AMD UG1087, receive_q1_ptr and transmit_q1_ptr.
const Q1: QueueBases = QueueBases { rbqp: 0x480, tbqp: 0x440 };
/// AMD UG1087, designcfg_debug1: ISR clears on read instead of on write.
const DCFG1_READ_CLEAR: u32 = 1 << 23;
/// The fastest clock the largest MDIO divider brings down to the 2.5 MHz of IEEE 802.3.
/// The RP1 datasheet does not name the MAC's management clock; clk_sys runs at 200 MHz.
const MAX_PCLK_HZ: u32 = 224 * 2_500_000;

pub struct Config {
    pub mac: [u8; 6],
    pub pclk_hz: u32,
    pub isr_clear: IsrClear,
    /// Entry 0 describes Q1. Supply only the queues present in DCFG6.
    pub secondary: [Option<QueueBases>; 7],
    /// [PROVISIONAL] Disable if the board does not expose UR.RGMII.
    pub set_rgmii: bool,
}

impl Config {
    pub fn new(mac: [u8; 6], pclk_hz: u32, isr_clear: IsrClear) -> Self {
        Self { mac, pclk_hz, isr_clear, secondary: [None; 7], set_rgmii: true }
    }

    /// What the capability registers of `gem` tell. `start` refuses a second extra queue: its
    /// registers are undocumented.
    pub fn detect(mac: [u8; 6], gem: &impl Mmio) -> Self {
        let caps = capabilities(gem);
        let clear = if caps[0] & DCFG1_READ_CLEAR != 0 { IsrClear::Read } else { IsrClear::WriteOne };
        let mut config = Self::new(mac, MAX_PCLK_HZ, clear);
        config.secondary[0] = (caps[5] & 2 != 0).then_some(Q1);
        config
    }

    fn validate(&self, dcfg6: u32) -> Result<(), HalError> {
        if self.mac == [0; 6] || self.mac[0] & 1 != 0 {
            return Err(HalError::InvalidArg);
        }
        if dcfg6 & (1 << 23) == 0 || dcfg6 == u32::MAX {
            return Err(HalError::Unsupported);
        }
        for (i, bases) in self.secondary.iter().enumerate() {
            if (dcfg6 & (2 << i) != 0) != bases.is_some() {
                return Err(HalError::Unsupported);
            }
            if let Some(q) = bases {
                if q.rbqp == q.tbqp || [q.rbqp, q.tbqp].iter().any(|&r| r >= 0x4000 || r % 4 != 0
                    || r <= MAN || matches!(r, SA1B | SA1T | TBQPH | RBQPH) || (DCFG1..=0x294).contains(&r)
                    || self.secondary[..i].iter().flatten().any(|prev| prev.rbqp == r || prev.tbqp == r)) {
                    return Err(HalError::InvalidArg);
                }
            }
        }
        Ok(())
    }
}

pub fn capabilities(gem: &impl Mmio) -> [u32; 6] {
    core::array::from_fn(|i| gem.r32(DCFG1 + i as u32 * 4))
}

fn ack(gem: &impl Mmio, clear: IsrClear) -> u32 {
    let events = gem.r32(ISR);
    if clear == IsrClear::WriteOne && events != 0 {
        gem.w32(ISR, events);
    }
    events
}

fn quiesce(gem: &impl Mmio, clock: &impl Clock) -> Result<(), HalError> {
    gem.w32(NCR, 0);
    gem.w32(IDR, u32::MAX);
    let deadline = clock.now_ns().saturating_add(10_000_000);
    while gem.r32(NCR) & (RXEN | TXEN) != 0 || gem.r32(TSR) & (1 << 3) != 0 {
        if clock.now_ns() >= deadline {
            return Err(HalError::Io);
        }
        clock.wait(10_000);
    }
    dsb();
    Ok(())
}

pub struct Gem<M, B, C = NonCached> {
    gem: M,
    rings: B,
    pool: B,
    cache: C,
    tx: usize,
    rx: usize,
    bad: u64,
    mac: [u8; 6],
    phy: Bcm54213,
    link: NetLink,
    clear: IsrClear,
}

impl<M: Mmio, B: DmaMem, C: PayloadCache<B>> Gem<M, B, C> {
    /// Pass a CPU-physical allocator (first allocation uncached, second for
    /// payloads). The caller polls link until negotiation completes.
    pub fn start(
        gem: M, dma: &mut impl DmaAlloc<Buf = B>, clock: &impl Clock, config: Config, cache: C,
    ) -> Result<Self, HalError> {
        config.validate(capabilities(&gem)[5])?;
        quiesce(&gem, clock)?;
        gem.w32(TSR, u32::MAX);
        gem.w32(RSR, u32::MAX);
        ack(&gem, config.isr_clear);
        let dma_cfg = ADDR64 | (1 << 24) | ((BUF_LEN as u32 / 64) << 16) | (7 << 8) | 0x10;
        gem.w32(DMACFG, dma_cfg);
        if gem.r32(DMACFG) & ADDR64 == 0 {
            return Err(HalError::Unsupported);
        }
        if config.set_rgmii {
            gem.w32(UR, gem.r32(UR) | 1);
        }
        // 64-bit bus, strip FCS and accept 1536-byte packets.
        gem.w32(NCFGR, (1 << 21) | (1 << 17) | (1 << 8));
        let [a, b, c, d, e, f] = config.mac;
        gem.w32(SA1B, u32::from_le_bytes([a, b, c, d]));
        gem.w32(SA1T, u16::from_le_bytes([e, f]).into());

        let mut bus = Mdio::enable(&gem, clock, config.pclk_hz)?;
        let phy = Bcm54213::probe(&mut bus)?;
        phy.configure_rgmii_id(&mut bus)?;
        phy.restart_autoneg(&mut bus)?;

        let (rings, rbqp) = alloc_rp1(dma, PARK + DESC_LEN)?;
        let (pool, buffers) = match alloc_rp1(dma, POOL_BYTES * 2) {
            Ok(pair) => pair,
            Err(e) => {
                dma.free(rings);
                return Err(e);
            }
        };
        // Full DMA spans were checked by alloc_rp1. Each slot keeps the same address.
        let tbqp = rbqp.checked_add(RING_BYTES as u64).unwrap();
        let parked = rbqp.checked_add(PARK as u64).unwrap();
        let split_queues = config.secondary.iter().any(Option::is_some) && rbqp.get() >> 32 != parked.get() >> 32;
        if rbqp.get() % 16 != 0 || buffers.get() % BUF_LEN as u64 != 0 || split_queues {
            dma.free(pool);
            dma.free(rings);
            return Err(HalError::UnalignedAddress);
        }
        for slot in 0..RING_LEN {
            let at = BUF_LEN * slot;
            let rx = buffers.checked_add(at as u64).unwrap();
            let tx = buffers.checked_add((POOL_BYTES + at) as u64).unwrap();
            let last = slot + 1 == RING_LEN;
            Descriptor::new(rx, true, last).store(&rings, slot * DESC_LEN);
            Descriptor::new(tx, false, last).store(&rings, RING_BYTES + slot * DESC_LEN);
        }
        // One permanently software-owned descriptor for either queue direction.
        let mut dummy = Descriptor::new(parked, true, true);
        dummy.lo |= RX_USED;
        dummy.status = TX_USED | TX_WRAP;
        dummy.store(&rings, PARK);
        cache.clean(&pool, 0, POOL_BYTES);
        dsb();
        gem.w32(RBQPH, (rbqp.get() >> 32) as u32);
        gem.w32(RBQP, rbqp.get() as u32);
        gem.w32(TBQPH, (tbqp.get() >> 32) as u32);
        gem.w32(TBQP, tbqp.get() as u32);
        for q in config.secondary.iter().flatten() {
            gem.w32(q.rbqp, parked.get() as u32);
            gem.w32(q.tbqp, parked.get() as u32);
        }
        Ok(Self {
            gem, rings, pool, cache, tx: 0, rx: 0, bad: 0, mac: config.mac, phy,
            link: NetLink::default(), clear: config.isr_clear,
        })
    }

    /// Call from a management timer, outside the packet loop. Do not reset
    /// the queue pointers on cable loss while descriptors may be in flight.
    pub fn poll_link(&mut self, clock: &impl Clock) -> Result<NetLink, HalError> {
        let link = match self.phy.link(&mut Mdio::active(&self.gem, clock)) {
            Ok(link) => link,
            Err(error) => {
                self.link = NetLink::default();
                return Err(error);
            }
        };
        if link.up && link != self.link {
            let mut cfg = self.gem.r32(NCFGR) & !(GIGE | SPD | FD);
            cfg |= match link.speed_mbps {
                1000 => GIGE,
                100 => SPD,
                _ => 0,
            };
            if link.full_duplex {
                cfg |= FD;
            }
            self.gem.w32(NCFGR, cfg);
            self.gem.w32(NCR, MPE | TXEN | RXEN);
        }
        self.link = link;
        Ok(link)
    }

    pub fn set_mode(&self, mode: Mode) {
        self.gem.w32(if mode == Mode::Msix { IER } else { IDR }, IRQ_MASK);
    }

    pub fn interrupt_mask(&self) -> u32 {
        self.gem.r32(IMR)
    }

    /// Retain the buffers for a later retry if the GEM still reports DMA activity.
    pub fn release(mut self, dma: &mut impl DmaAlloc<Buf = B>, clock: &impl Clock) -> Result<(), Self> {
        if quiesce(&self.gem, clock).is_err() {
            self.link = NetLink::default();
            return Err(self);
        }
        dma.free(self.pool);
        dma.free(self.rings);
        Ok(())
    }

    /// Call after draining RX and before RP1 IACK, including in polling mode.
    /// Recheck rx_ready afterwards to catch arrivals racing the status clear.
    /// Returns ISR, RX and TX status before clearing their latched bits.
    pub fn acknowledge(&self) -> (u32, u32, u32) {
        let irq = ack(&self.gem, self.clear);
        let rx = self.gem.r32(RSR);
        let tx = self.gem.r32(TSR);
        self.gem.w32(RSR, rx & 7);
        self.gem.w32(TSR, tx & 0x77);
        dsb();
        (irq, rx, tx)
    }

    pub fn rx_ready(&self) -> bool {
        self.rings.r32(self.rx * DESC_LEN) & RX_USED != 0
    }
}

impl<M: Mmio, B: DmaMem, C: PayloadCache<B>> NetDevice for Gem<M, B, C> {
    fn mac(&self) -> [u8; 6] { self.mac }
    fn link(&self) -> NetLink { self.link }
    fn rx_bad(&self) -> u64 { self.bad }

    fn send(&mut self, frame: &[u8]) -> bool {
        if !self.link.up || frame.is_empty() || frame.len() > ETH_MAX_FRAME {
            return false;
        }
        let status = RING_BYTES + self.tx * DESC_LEN + 4;
        if self.rings.r32(status) & TX_USED == 0 {
            return false;
        }
        dsb();
        let off = POOL_BYTES + self.tx * BUF_LEN;
        self.pool.write(off, frame);
        let len = frame.len().max(ETH_MIN_FRAME);
        if frame.len() < len {
            self.pool.write(off + frame.len(), &[0; ETH_MIN_FRAME][frame.len()..]);
        }
        self.cache.clean(&self.pool, off, len);
        dsb();
        let wrap = if self.tx + 1 == RING_LEN { TX_WRAP } else { 0 };
        // LAST, hardware FCS, USED clear. Hand off only after the clean completes.
        self.rings.w32(status, wrap | TX_LAST | len as u32);
        dsb();
        self.gem.w32(NCR, MPE | TXEN | RXEN | TSTART);
        self.tx = (self.tx + 1) % RING_LEN;
        true
    }

    fn tx_idle(&mut self) -> bool {
        let last = (self.tx + RING_LEN - 1) % RING_LEN;
        self.rings.r32(RING_BYTES + last * DESC_LEN + 4) & TX_USED != 0
    }

    fn recv(&mut self, out: &mut [u8]) -> Option<usize> {
        // An uninterrupted stream of fragments must yield after one lap.
        for _ in 0..RING_LEN {
            let off = self.rx * DESC_LEN;
            let addr = self.rings.r32(off);
            if addr & RX_USED == 0 {
                return None;
            }
            dsb();
            let status = self.rings.r32(off + 4);
            let len = (status & 0x1fff) as usize;
            let valid = status & RX_FRAME == RX_FRAME && (1..=ETH_MAX_FRAME).contains(&len);
            let copied = len.min(out.len());
            if valid {
                let start = self.rx * BUF_LEN;
                self.cache.invalidate(&self.pool, start, len);
                dsb();
                self.pool.read(start, &mut out[..copied]);
            } else {
                self.bad = self.bad.saturating_add(1);
            }
            self.rings.w32(off + 4, 0);
            dsb();
            self.rings.w32(off, addr & !RX_USED);
            dsb();
            self.rx = (self.rx + 1) % RING_LEN;
            if valid {
                return Some(copied);
            }
        }
        None
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::mock::{Buffer, Pool, Regs, Timer};
    use core::cell::{Cell, RefCell};
    use std::vec::Vec;

    pub(crate) struct Mock {
        pub regs: Regs,
        pub phy: [Cell<u16>; 32],
        address: u8,
        stuck_after_man: Cell<bool>,
        latched_low: Cell<bool>,
    }

    impl Mock {
        pub fn new(address: u8) -> Self {
            let m = Self {
                regs: Regs::default(), phy: Default::default(), address,
                stuck_after_man: Cell::new(false), latched_low: Cell::new(true),
            };
            m.regs.set(DCFG1 + 20, (1 << 23) | 1);
            m.regs.set(NSR, 4);
            m.phy[2].set(0x600d);
            m.phy[3].set(0x84a2);
            m.phy[1].set(0x24);
            m.phy[0x19].set(0x704);
            m
        }
    }

    impl Mmio for Mock {
        fn r8(&self, _: u32) -> u8 { panic!("expected word access") }
        fn r16(&self, _: u32) -> u16 { panic!("expected word access") }
        fn r32(&self, off: u32) -> u32 { self.regs.r32(off) }
        fn w8(&self, _: u32, _: u8) { panic!("expected word access") }
        fn w16(&self, _: u32, _: u16) { panic!("expected word access") }
        fn w32(&self, off: u32, value: u32) {
            let old = self.regs.r32(off);
            self.regs.w32(off, value);
            match off {
                IDR => self.regs.set(IMR, self.r32(IMR) | value),
                IER => self.regs.set(IMR, self.r32(IMR) & !value),
                RSR | TSR | ISR => self.regs.set(off, old & !value),
                MAN => {
                    let phy = ((value >> 23) & 31) as u8;
                    let reg = ((value >> 18) & 31) as usize;
                    assert_eq!((value >> 30, value >> 16 & 3), (1, 2));
                    match (value >> 28) & 3 {
                        1 => {
                            assert_eq!(phy, self.address);
                            if !matches!((reg, value as u16), (0x18, 0x7007) | (0x1c, 0x0c00)) {
                                self.phy[reg].set(value as u16);
                            }
                        }
                        2 => {
                            let data = if phy != self.address {
                                u16::MAX
                            } else if reg == 1 && self.latched_low.replace(false) {
                                0
                            } else {
                                self.phy[reg].get()
                            };
                            self.regs.set(MAN, value | u32::from(data));
                        }
                        _ => panic!("invalid Clause 22 opcode"),
                    }
                    if self.stuck_after_man.get() {
                        self.regs.set(NSR, 0);
                    }
                }
                _ => {}
            }
        }
    }

    fn config() -> Config {
        Config::new([2, 1, 2, 3, 4, 5], 240_000_000, IsrClear::WriteOne)
    }

    #[test]
    fn configuration_follows_the_capability_registers() {
        let m = Mock::new(1);
        let clock = Timer::default();
        let start = |m| Gem::start(m, &mut Pool::new(0), &clock, Config::detect([2, 1, 2, 3, 4, 5], m), NonCached);
        let nic = start(&m).ok().unwrap();
        assert_eq!(nic.clear, IsrClear::WriteOne);
        assert_eq!(m.r32(NCFGR) >> 18 & 7, 7);
        m.regs.set(DCFG1, DCFG1_READ_CLEAR);
        m.regs.set(DCFG1 + 20, (1 << 23) | 3);
        let nic = start(&m).ok().unwrap();
        assert_eq!(nic.clear, IsrClear::Read);
        // The unused queue is parked on the descriptor behind both rings.
        assert_eq!((m.r32(0x440), m.r32(0x480)), (PARK as u32, PARK as u32));
        for dcfg6 in [0, (1 << 23) | 7, u32::MAX] {
            m.regs.set(DCFG1 + 20, dcfg6);
            assert!(matches!(start(&m), Err(HalError::Unsupported)));
        }
    }

    #[test]
    fn mdio_idle_is_required_before_and_after_man() {
        let clock = Timer::default();
        let m = Mock::new(1);
        assert!(Mdio::enable(&m, &clock, 560_000_001).is_err());
        let mut bus = Mdio::enable(&m, &clock, 240_000_000).unwrap();
        assert_eq!(m.r32(NCFGR) >> 18 & 7, 5);
        assert_eq!(bus.read(32, 0), Err(HalError::InvalidArg));
        assert_eq!(bus.write(1, 32, 0), Err(HalError::InvalidArg));
        m.regs.set(NSR, 0);
        assert_eq!(bus.read(1, 2), Err(HalError::Io));
        assert_eq!(m.r32(MAN), 0);
        m.regs.set(NSR, 4);
        m.stuck_after_man.set(true);
        assert_eq!(bus.read(1, 2), Err(HalError::Io));
        assert_eq!(m.r32(MAN), 0x608a_600d);
    }

    #[test]
    fn probe_default_then_scan_and_preserve_phy_shadow_bits() {
        let m = Mock::new(31);
        let clock = Timer::default();
        let mut bus = Mdio::enable(&m, &clock, 100_000_000).unwrap();
        let phy = Bcm54213::probe(&mut bus).unwrap();
        assert_eq!(phy.address(), 31);
        assert_eq!(m.regs.writes.borrow()[2], (MAN, 0x608a_0000));
        m.phy[0x18].set(0x0047);
        m.phy[0x1c].set(0x0c10);
        phy.configure_rgmii_id(&mut bus).unwrap();
        assert!(m.regs.writes.borrow().ends_with(&[
            (MAN, 0x5fe2_7007), (MAN, 0x6fe2_0000), (MAN, 0x5fe2_8147),
            (MAN, 0x5ff2_0c00), (MAN, 0x6ff2_0000), (MAN, 0x5ff2_8e10),
        ]));
        let n = m.regs.writes.borrow().len();
        phy.configure_rgmii_id(&mut bus).unwrap();
        assert_eq!(m.regs.writes.borrow().len(), n + 4);
        m.phy[4].set(1);
        phy.restart_autoneg(&mut bus).unwrap();
        assert_eq!((m.phy[4].get(), m.phy[9].get(), m.phy[0].get()), (0x1e1, 0x200, 0x1200));
        m.phy[0x1c].set(u16::MAX);
        assert_eq!(phy.configure_rgmii_id(&mut bus), Err(HalError::Io));
        m.phy[3].set(0x84b0);
        assert_eq!(Bcm54213::probe(&mut bus), Err(HalError::Unsupported));
        m.phy[2].set(u16::MAX);
        assert_eq!(Bcm54213::probe(&mut bus), Err(HalError::NotFound));
        let zero = Mock::new(0);
        let mut bus = Mdio::enable(&zero, &clock, 100_000_000).unwrap();
        assert_eq!(Bcm54213::probe(&mut bus).unwrap().address(), 0);
    }

    #[test]
    fn negotiated_link_programs_speed_duplex_and_latch_low_is_read_twice() {
        let m = Mock::new(1);
        let clock = Timer::default();
        let mut nic = Gem::start(&m, &mut Pool::new(0), &clock, config(), NonCached).unwrap();
        assert_eq!(m.r32(NCR), MPE);
        assert!(!nic.send(&[0; 60]));
        for (aux, speed, duplex, bits) in [
            (7, 1000, true, GIGE | FD), (6, 1000, false, GIGE), (5, 100, true, SPD | FD),
            (3, 100, false, SPD), (2, 10, true, FD), (1, 10, false, 0),
        ] {
            m.phy[0x19].set((aux << 8) | 4);
            let link = nic.poll_link(&clock).unwrap();
            assert_eq!(link, NetLink { up: true, speed_mbps: speed, full_duplex: duplex });
            assert_eq!(m.r32(NCFGR) & (GIGE | SPD | FD), bits);
            assert_eq!(m.r32(NCR), MPE | TXEN | RXEN);
        }
        m.phy[1].set(4);
        assert!(!nic.poll_link(&clock).unwrap().up);
        m.phy[1].set(0x24);
        assert!(nic.poll_link(&clock).unwrap().up);
        m.phy[1].set(0xffff);
        assert_eq!(nic.poll_link(&clock), Err(HalError::Io));
        assert!(!nic.send(&[0x55; 60]));
    }

    #[derive(Default)]
    struct CacheLog {
        cleaned: RefCell<Vec<(usize, usize)>>,
        invalidated: RefCell<Vec<(usize, usize)>>,
    }

    impl PayloadCache<Buffer> for CacheLog {
        fn clean(&self, _: &Buffer, off: usize, len: usize) {
            self.cleaned.borrow_mut().push((off, len));
        }
        fn invalidate(&self, _: &Buffer, off: usize, len: usize) {
            self.invalidated.borrow_mut().push((off, len));
        }
    }

    #[test]
    fn dma64_queues_mac_and_irq_acknowledgement() {
        let m = Mock::new(1);
        let mut dma = Pool::new(0x1_0123_4000);
        let mut cfg = config();
        m.regs.set(DCFG1 + 20, (1 << 23) | 5);
        cfg.secondary[1] = Some(QueueBases { rbqp: 0x800, tbqp: 0x804 });
        let nic = Gem::start(&m, &mut dma, &Timer::default(), cfg, NonCached).unwrap();
        assert_eq!(nic.mac(), config().mac);
        assert!(m.regs.writes.borrow().windows(2).any(|w| w == [(SA1B, 0x0302_0102), (SA1T, 0x0504)]));
        assert_eq!(m.r32(NCFGR) & (1 << 17), 1 << 17);
        assert_eq!(m.r32(UR) & 1, 1);
        assert_eq!(m.r32(DMACFG), 0x4120_0710);
        assert_eq!((m.r32(RBQPH), m.r32(RBQP)), (0x11, 0x0123_4000));
        assert_eq!((m.r32(TBQPH), m.r32(TBQP)), (0x11, 0x0123_4400));
        assert_eq!((m.r32(0x800), m.r32(0x804)), (0x0123_4800, 0x0123_4800));
        assert_eq!(nic.rings.r64(PARK), 0xc000_0000_0123_4803);
        assert_eq!(nic.rings.r32(PARK + 8), 0x11);
        assert_eq!((nic.rings.r32(0), nic.rings.r32(8)), (0x0123_5000, 0x11));
        assert_eq!((nic.rings.r32(RING_BYTES), nic.rings.r32(RING_BYTES + 8)), (0x0125_5000, 0x11));
        nic.set_mode(Mode::Msix);
        assert_eq!(nic.interrupt_mask() & IRQ_MASK, 0);
        m.regs.set(ISR, 0x82);
        m.regs.set(RSR, 5);
        m.regs.set(TSR, 0x28);
        assert_eq!(nic.acknowledge(), (0x82, 5, 0x28));
        assert_eq!(nic.acknowledge(), (0, 0, 8));
        assert!(!nic.rx_ready());
        nic.rings.w32(0, nic.rings.r32(0) | RX_USED);
        assert!(nic.rx_ready());
        nic.set_mode(Mode::Polling);
        assert_eq!(nic.interrupt_mask(), u32::MAX);
    }

    #[test]
    fn tx_wrap_padding_hardware_crc_and_backpressure() {
        let m = Mock::new(1);
        let clock = Timer::default();
        let mut nic = Gem::start(&m, &mut Pool::new(0), &clock, config(), CacheLog::default()).unwrap();
        nic.poll_link(&clock).unwrap();
        assert!(nic.tx_idle());
        assert!(!nic.send(&[]) && !nic.send(&[0; ETH_MAX_FRAME + 1]));
        for i in 0..RING_LEN {
            let status = RING_BYTES + i * DESC_LEN + 4;
            let wrap = if i + 1 == RING_LEN { TX_WRAP } else { 0 };
            assert_eq!(nic.rings.r32(status), TX_USED | wrap);
            assert!(nic.send(&[0xaa; ETH_MAX_FRAME]));
            assert_eq!(nic.rings.r32(status), wrap | TX_LAST | 1514);
            assert_eq!(m.r32(NCR), MPE | TXEN | RXEN | TSTART);
        }
        assert!(!nic.tx_idle());
        assert!(!nic.send(&[0x55; 40]));
        assert_eq!(nic.cache.cleaned.borrow().len(), RING_LEN + 1);
        assert_eq!(nic.pool.r32(POOL_BYTES), 0xaaaa_aaaa);
        nic.rings.w32(RING_BYTES + 4, TX_USED);
        assert!(nic.send(&[0x55; 40]));
        assert_eq!(nic.rings.r32(RING_BYTES + 4), TX_LAST | 60);
        assert_eq!(nic.pool.r32(POOL_BYTES + 36), 0x5555_5555);
        assert_eq!(nic.pool.r32(POOL_BYTES + 40), 0);
        assert_eq!(nic.cache.cleaned.borrow().last(), Some(&(POOL_BYTES, 60)));
    }

    #[test]
    fn rx_skips_fragments_invalidates_truncates_and_rearms_across_wrap() {
        let m = Mock::new(1);
        let mut nic = Gem::start(&m, &mut Pool::new(0), &Timer::default(), config(), CacheLog::default()).unwrap();
        let mut out = [0; 64];
        assert_eq!(nic.recv(&mut out), None);
        for i in 0..RING_LEN {
            let d = i * DESC_LEN;
            let addr = nic.rings.r32(d);
            assert_eq!(addr & 3, if i + 1 == RING_LEN { RX_WRAP } else { 0 });
            let status = match i {
                0 => (1 << 14) | 64,
                1 => (1 << 15) | 64,
                2 => RX_FRAME | 8191,
                _ => RX_FRAME | 128,
            };
            nic.pool.write(i * BUF_LEN, &[i as u8; 128]);
            nic.rings.w32(d + 4, status);
            nic.rings.w32(d, addr | RX_USED);
        }
        for i in 3..RING_LEN {
            assert_eq!(nic.recv(&mut out), Some(64));
            assert_eq!(out, [i as u8; 64]);
            assert_eq!(nic.cache.invalidated.borrow().last(), Some(&(i * BUF_LEN, 128)));
        }
        assert_eq!(nic.rx_bad(), 3);
        assert_eq!(nic.rx, 0);
        assert_eq!(nic.rings.r32(RING_BYTES - DESC_LEN) & 3, RX_WRAP);
        assert_eq!(nic.rings.r32(RING_BYTES - DESC_LEN + 4), 0);
        assert_eq!(nic.recv(&mut out), None);
    }

    #[test]
    fn rejects_missing_dma64_unknown_queues_and_aperture_crossing() {
        let m = Mock::new(1);
        let clock = Timer::default();
        let mut dma = Pool::new(0xf_ffff_f000);
        for dcfg6 in [0, (1 << 23) | 3] {
            m.regs.set(DCFG1 + 20, dcfg6);
            assert!(matches!(Gem::start(&m, &mut dma, &clock, config(), NonCached), Err(HalError::Unsupported)));
        }
        assert!(dma.buffers.is_empty());
        m.regs.set(DCFG1 + 20, 1 << 23);
        assert!(matches!(Gem::start(&m, &mut dma, &clock, config(), NonCached), Err(HalError::NotMapped)));
        assert_eq!(dma.freed, [0x10_0000_0000, 0xf_ffff_f000]);
        assert_eq!(m.r32(NCR), MPE);
    }

    #[test]
    fn busy_engine_keeps_dma_pages_until_quiescent() {
        let m = Mock::new(1);
        let clock = Timer::default();
        let mut dma = Pool::new(0);
        let mut nic = Gem::start(&m, &mut dma, &clock, config(), NonCached).unwrap();
        nic.poll_link(&clock).unwrap();
        m.regs.set(TSR, 8);
        let nic = nic.release(&mut dma, &clock).err().unwrap();
        assert!(dma.freed.is_empty());
        assert!(!nic.link().up);
        m.regs.set(TSR, 0);
        assert!(nic.release(&mut dma, &clock).is_ok());
        assert_eq!(dma.freed, [4096, 0]);
    }
}
