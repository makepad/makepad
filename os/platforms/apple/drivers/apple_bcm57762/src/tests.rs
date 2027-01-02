#![forbid(unsafe_code)]

use super::{regs::*, *};
use makepad_os_core::{
    drv::{Clock, DmaAlloc, DmaMem, Mmio},
    hal::HalError,
    net_proto::{self as net, Endpoint, Packet},
};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};

type Memory = Rc<RefCell<Vec<u8>>>;
type Bus = Rc<RefCell<BTreeMap<u64, Memory>>>;
const FACTORY: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
const OVERRIDE: [u8; 6] = [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee];

struct Buffer {
    bus: u64,
    bytes: Memory,
}
impl DmaMem for Buffer {
    fn bus(&self) -> u64 {
        self.bus
    }
    fn len(&self) -> usize {
        self.bytes.borrow().len()
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        dst.copy_from_slice(&self.bytes.borrow()[off..off + dst.len()]);
    }
    fn write(&self, off: usize, src: &[u8]) {
        self.bytes.borrow_mut()[off..off + src.len()].copy_from_slice(src);
    }
    fn r32(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.bytes.borrow()[off..off + 4].try_into().unwrap())
    }
    fn w32(&self, off: usize, v: u32) {
        self.write(off, &v.to_le_bytes());
    }
    fn r64(&self, off: usize) -> u64 {
        u64::from_le_bytes(self.bytes.borrow()[off..off + 8].try_into().unwrap())
    }
    fn w64(&self, off: usize, v: u64) {
        self.write(off, &v.to_le_bytes());
    }
}

struct Dma {
    bus: Bus,
    next: u64,
    calls: usize,
    frees: usize,
    fail: Option<usize>,
    misalign: Option<usize>,
}
impl DmaAlloc for Dma {
    type Buf = Buffer;
    fn alloc(&mut self, len: usize, below_4g: bool) -> Result<Buffer, HalError> {
        self.calls += 1;
        if self.fail == Some(self.calls) {
            return Err(HalError::OutOfMemory);
        }
        let addr = self.next + if self.misalign == Some(self.calls) { 256 } else { 0 };
        if below_4g && addr + len as u64 > 1 << 32 {
            return Err(HalError::OutOfMemory);
        }
        self.next += len.next_multiple_of(16384) as u64;
        // Exercise the driver's explicit clearing of a recycled status block.
        let fill = if len == 32 { 0xa5 } else { 0 };
        let bytes = Rc::new(RefCell::new(vec![fill; len]));
        self.bus.borrow_mut().insert(addr, bytes.clone());
        Ok(Buffer { bus: addr, bytes })
    }
    fn free(&mut self, b: Buffer) {
        assert!(self.bus.borrow_mut().remove(&b.bus).is_some());
        self.frees += 1;
    }
}

#[derive(Clone, Default)]
struct Ticks(Rc<Cell<u64>>);
impl Clock for Ticks {
    fn now_ns(&self) -> u64 {
        self.0.get()
    }
    fn wait(&self, ns: u64) {
        self.0.set(self.0.get() + ns);
    }
}

struct Chip {
    regs: RefCell<Vec<u32>>,
    writes: RefCell<Vec<(u32, u32)>>,
    phy: RefCell<[u16; 32]>,
    boot: Cell<bool>,
    boot_reads: Cell<usize>,
    boot_ack_write_count: Cell<usize>,
    clock: Ticks,
    bar_ready_ns: Cell<u64>,
    mdio_ready_ns: Cell<u64>,
    mdio_transfer_ns: Cell<u64>,
    mdio_busy_until_ns: Cell<u64>,
    grant: Cell<bool>,
    nv_complete: Cell<bool>,
    nvram: Cell<[u32; 2]>,
    bus: Bus,
    tx: Cell<u16>,
    std_rx: Cell<u16>,
    ret: Cell<u16>,
    tag: Cell<u8>,
    flushed_irq: Cell<u32>,
    irq_reads: Cell<usize>,
    loopback: Cell<bool>,
    bad_next: Cell<bool>,
}

fn rig() -> (Chip, Dma, Ticks) {
    let bus = Bus::default();
    let clock = Ticks::default();
    let chip = Chip {
        regs: RefCell::new(vec![0; 65536 / 4]),
        writes: RefCell::default(),
        phy: RefCell::default(),
        boot: Cell::new(true),
        boot_reads: Cell::new(0),
        boot_ack_write_count: Cell::new(0),
        clock: clock.clone(),
        bar_ready_ns: Cell::new(0),
        mdio_ready_ns: Cell::new(0),
        mdio_transfer_ns: Cell::new(0),
        mdio_busy_until_ns: Cell::new(0),
        grant: Cell::new(true),
        nv_complete: Cell::new(true),
        nvram: Cell::new([0; 2]),
        bus: bus.clone(),
        tx: Cell::new(0),
        std_rx: Cell::new(0),
        ret: Cell::new(0),
        tag: Cell::new(0),
        flushed_irq: Cell::new(0),
        irq_reads: Cell::new(0),
        loopback: Cell::new(true),
        bad_next: Cell::new(false),
    };
    chip.put(PCI_VID_DID, EXPECTED_VID_DID);
    (chip, Dma { bus, next: 0x1_8000_0000, calls: 0, frees: 0, fail: None, misalign: None }, clock)
}

impl Chip {
    fn put(&self, off: u32, v: u32) {
        self.regs.borrow_mut()[off as usize / 4] = v;
    }
    fn address(&self, reg: u32) -> u64 {
        u64::from(self.r32(reg)) << 32 | u64::from(self.r32(reg + 4))
    }
    fn region(&self, addr: u64) -> (Buffer, usize) {
        let map = self.bus.borrow();
        let (&start, bytes) = map.range(..=addr).next_back().expect("unmapped bus address");
        let offset = usize::try_from(addr - start).unwrap();
        assert!(offset < bytes.borrow().len(), "DMA outside a live region");
        (Buffer { bus: start, bytes: bytes.clone() }, offset)
    }
    fn mdio(&self, value: u32) {
        assert_eq!((value >> 21) & 31, 1, "integrated PHY address");
        assert_ne!(value & (1 << 29), 0);
        self.mdio_busy_until_ns.set(self.clock.now_ns() + self.mdio_transfer_ns.get());
        let reg = ((value >> 16) & 31) as usize;
        match (value >> 26) & 3 {
            1 => {
                self.phy.borrow_mut()[reg] = value as u16;
                self.put(0x44c, 0);
            }
            2 if self.clock.now_ns() < self.mdio_ready_ns.get() => self.put(0x44c, (value & !MI_BUSY) | MI_READ_FAILED),
            2 => self.put(0x44c, u32::from(self.phy.borrow()[reg])),
            op => panic!("unexpected MDIO operation {op}"),
        }
    }

    fn publish_status(&self, mem: &Buffer) {
        mem.w32(4, u32::from(self.tag.get()));
        mem.w32(8, u32::from(self.std_rx.get()) << 16);
    }

    /// Emulate the device using only BAR addresses and the descriptor bytes visible on the bus.
    fn transfer(&self, end: u16) {
        if self.tx.get() == end || !self.loopback.get() {
            return;
        }
        assert_eq!(self.r32(0x3c00), 0x102, "32-byte host coalescing mode");
        assert_ne!(self.r32(0x468) & 2, 0);
        assert_ne!(self.std_rx.get(), self.r32(0x26c) as u16, "RX buffer supplied");
        let (tx, _) = self.region(self.address(0x8100));
        let desc = usize::from(self.tx.get()) * 16;
        let flags = tx.r32(desc + 8);
        assert_eq!(flags & 0xffff, 4, "end of frame");
        let len = (flags >> 16) as usize;
        let (src, start) = self.region(u64::from(tx.r32(desc)) << 32 | u64::from(tx.r32(desc + 4)));
        let mut frame = vec![0; len + 4];
        src.read(start, &mut frame[..len]);
        frame[len..].copy_from_slice(&[0x76, 0x54, 0x32, 0x10]); // stand-in for the wire FCS

        assert_eq!(self.r32(0x2458), (512 << 16) | (1522 << 2));
        assert_eq!(self.r32(0x2448), 2);
        assert_eq!(self.r32(0x2010), 0x0181);
        assert_eq!(self.r32(0x4800), 0x03fe);
        assert_ne!(self.r32(0x4900) & 4, 0);
        assert_eq!(self.r32(0x45c), 0x102);
        assert_ne!(self.r32(0x68) & 2, 0, "PCI interrupts masked while polling");
        assert_eq!(self.r32(0x0500), 0x08);
        assert_eq!(self.r32(0x2c18), 25);
        assert_eq!(self.r32(0x2d00), 32);
        assert_eq!(self.r32(0x3c20), 1);
        assert_eq!(self.r32(0x3c24), 1);
        let (rx, _) = self.region(self.address(0x2450));
        let slot = usize::from(self.std_rx.get()) * 32;
        assert_eq!(rx.r32(slot + 12), 0, "flags belong to the return BD");
        let (dst, start) = self.region(u64::from(rx.r32(slot)) << 32 | u64::from(rx.r32(slot + 4)));
        assert!(usize::from(rx.r32(slot + 8) as u16) >= frame.len());
        dst.write(start, &frame);
        let (returns, _) = self.region(self.address(0x8200));
        let off = usize::from(self.ret.get()) * 32;
        let bad = self.bad_next.replace(false);
        returns.w32(off + 8, (rx.r32(slot + 8) & 0xffff_0000) | frame.len() as u32);
        returns.w32(off + 12, if bad { 0x404 } else { 4 });
        returns.w32(off + 20, if bad { 1 << 16 } else { 1 << 31 }); // reserved bits may read back set
        returns.w32(off + 28, rx.r32(slot + 28));
        self.tx.set((self.tx.get() + 1) % 512);
        self.std_rx.set((self.std_rx.get() + 1) % 512);
        self.ret.set((self.ret.get() + 1) % 512);
        self.tag.set(self.tag.get().wrapping_add(1));
        let (status, _) = self.region(self.address(0x3c38));
        status.w32(0x10, u32::from(self.tx.get()) << 16 | u32::from(self.ret.get()));
        self.publish_status(&status);
        status.w32(0, 1);
    }
}

impl Mmio for Chip {
    fn r8(&self, _: u32) -> u8 {
        panic!("BCM BAR requires word accesses")
    }
    fn r16(&self, _: u32) -> u16 {
        panic!("BCM BAR requires word accesses")
    }
    fn r32(&self, off: u32) -> u32 {
        assert!(self.clock.now_ns() >= self.bar_ready_ns.get(), "BAR0 read during core reset at {off:#x}");
        if off == 0x8b50 {
            assert_eq!(self.r32(MEMARB_MODE), ENABLE, "SRAM arbiter enabled before reading bootcode");
            let count = self.boot_reads.get();
            self.boot_reads.set(count + 1);
            if self.boot.get() && count == 2 {
                self.put(off, 0xb49a_89ab);
                self.boot_ack_write_count.set(self.writes.borrow().len());
            }
        }
        let value = self.regs.borrow()[off as usize / 4];
        if off == MAC_MI_COM && self.clock.now_ns() < self.mdio_busy_until_ns.get() {
            return value | MI_BUSY;
        }
        if off == 0x204 {
            self.flushed_irq.set(value);
            self.irq_reads.set(self.irq_reads.get() + 1);
        }
        value
    }
    fn w8(&self, _: u32, _: u8) {
        panic!("BCM BAR requires word accesses")
    }
    fn w16(&self, _: u32, _: u16) {
        panic!("BCM BAR requires word accesses")
    }
    fn w32(&self, off: u32, v: u32) {
        assert!(self.clock.now_ns() >= self.bar_ready_ns.get(), "BAR0 write during core reset at {off:#x}");
        self.writes.borrow_mut().push((off, v));
        self.put(off, v);
        match off {
            0x6804 if v & 1 != 0 => {
                self.put(off, v | 0xfe); // inherited timer prescaler
                self.boot_reads.set(0);
                self.bar_ready_ns.set(self.clock.now_ns() + 1_000_000);
            }
            0x3c3c => {
                let (status, _) = self.region(self.address(0x3c38));
                assert!((0..8).all(|i| status.r32(4 * i) == 0), "clear status before publishing its address");
            }
            0x44c => self.mdio(v),
            0x7020 => {
                let granted = self.grant.get() && v == 2;
                self.put(off, if granted { 1 << 9 } else { 0 });
            }
            0x7000 if v == 8 => self.put(off, 0),
            0x7000 => {
                assert_eq!(v, 0x190, "read-only NVRAM single-word command");
                assert_eq!(self.r32(0x7020) & 0x200, 0x200, "arbitration held");
                let i = match self.r32(0x700c) {
                    0x7c => 0,
                    0x80 => 1,
                    a => panic!("unexpected flash offset {a}"),
                };
                self.put(0x7010, self.nvram.get()[i]);
                if self.nv_complete.get() {
                    self.put(off, 8);
                }
            }
            0x7008 => panic!("attempted to write nonvolatile data"),
            0x304 if self.loopback.get() => {
                assert!(v < RING_LEN as u32);
                while self.tx.get() != v as u16 {
                    self.transfer(v as u16);
                }
            }
            _ => {}
        }
    }
}

#[test]
fn grc_reset_bootcode_handshake_and_phy_power_kept() {
    let (chip, mut dma, clock) = rig();
    chip.put(0x4900, 0x80);
    let mut nic = driver_probe(&chip, &mut dma, &clock, Some(FACTORY)).unwrap();
    let writes = chip.writes.borrow();
    assert_eq!(writes[0], (0x68, 0x2ba), "mask PCI interrupts and enable tagged status and SRAM word swap");
    let i = writes.iter().position(|&w| w == (0x8b50, 0x4b65_7654)).unwrap();
    assert_eq!(writes[i - 2..i], [(0x6894, 0), (0x7c, 0)]);
    assert_eq!(writes[i + 1..i + 3], [(0x6804, 0x2000_0000), (0x6804, 0x2400_0001)], "protect PCIe before resetting the core");
    assert_eq!(chip.r32(0x8b50), 0xb49a_89ab);
    let ack = chip.boot_ack_write_count.get();
    assert_eq!(writes[i + 3..ack], [(0x68, 0x2ba), (0x7c, 0), (0x4000, 2)]);
    assert_eq!(writes[ack..ack + 3], [(0x68, 0x2ba), (0x4000, 2), (0x6800, 0x0093_0034)]);
    assert!(clock.now_ns() >= 1_200_000, "reset delay and at least two handshake waits");
    assert_eq!(chip.r32(0x6804), 0x2400_0082, "set the timer prescaler without issuing a second reset");
    assert!(writes.iter().all(|&(reg, _)| !(0x2460..0x2470).contains(&reg)), "reserved mini RCB");

    for reg in (0x480..0x4c0).step_by(4).chain([0x630, 0x2c1c, 0x2440, 0x2444, 0x244c]) {
        assert!(writes.contains(&(reg, 0)), "clear inherited register {reg:#x}");
    }
    for reg in [0x8118, 0x8128, 0x8138, 0x8218, 0x8228, 0x8238] {
        assert_eq!(chip.r32(reg), 2, "disable unused ring at {reg:#x}");
    }
    for (reg, expected) in [(0x504, 1), (0x2d04, 16), (0x245c, 0x6000), (0x8108, 512 << 16),
                            (0x810c, 0x4000), (0x8208, 512 << 16), (0x820c, 0)] {
        assert!(writes.contains(&(reg, expected)), "program register {reg:#x}");
    }
    let enabled: Vec<_> = writes.iter().filter(|(off, value)| BD_ENGINES.contains(off) && *value == 2).map(|w| w.0).collect();
    assert_eq!(enabled, [0x3000, 0x2000, 0x2800, 0x1c00, 0x1400, 0x1000, 0xc00, 0x1800, 0x2c00, 0x2400]);
    let enable_dma = writes.iter().position(|&w| w == (0x4c00, 0x2000_0002)).unwrap();
    for reg in [0x304, 0x284, 0x26c] {
        assert!(writes[..enable_dma].contains(&(reg, 0)), "zero mailbox {reg:#x} before enabling DMA");
    }
    let doorbell = writes.iter().position(|&w| w == (0x26c, 511)).unwrap();
    assert!(enable_dma < doorbell);
    let bufmgr = writes.iter().position(|&w| w == (0x4400, 2)).unwrap();
    assert_eq!(writes[bufmgr - 3..bufmgr], [(0x4410, 0), (0x4414, 0x2a), (0x4418, 0xa0)]);
    assert_eq!(writes[enable_dma + 1..enable_dma + 3], [(0x4900, 0x84), (0x4800, 0x03fe)]);
    assert_eq!(chip.r32(0x45c), 0x102);
    assert!(writes.iter().filter(|w| w.0 == 0x68).all(|w| w.1 == 0x2ba));
    for engine in enabled {
        assert!(writes[enable_dma + 3..doorbell].contains(&(engine, 2)), "enable engine {engine:#x} before posting RX");
    }
    drop(writes);
    assert_eq!(nic.stop(&clock), Ok(()));
    for reg in [0x468, 0x45c, 0x3c00, 0x4800, 0x4c00, 0x4400, 0x6000, 0x6800] {
        assert_eq!(chip.r32(reg), 0, "engine {reg:#x} halted");
    }
    assert_ne!(chip.r32(0x68) & 2, 0);
    assert!(!nic.send(&[1]));
    let (stuck, mut dma, clock) = rig();
    stuck.boot.set(false);
    let mut nic = Bcm57762::start(&stuck, &mut dma, &clock, Some(FACTORY)).unwrap();
    assert_eq!(clock.now_ns(), 51_080_000, "1 ms reset, 50 ms advisory bootcode wait and 80 us MDIO settle");
    assert!(nic.send(&[1]));
    stuck.put(PCI_VID_DID, u32::MAX);
    assert_eq!(nic.stop(&clock), Err(HalError::Io));
    assert!(!nic.send(&[1]));
    assert_eq!(nic.link(), NetLink::default());

    for id in [u32::MAX, 0, 0x1683_14e4] {
        let (dead, mut dma, clock) = rig();
        dead.put(PCI_VID_DID, id);
        assert_eq!(Bcm57762::start(&dead, &mut dma, &clock, Some(FACTORY)).err(), Some(HalError::Io));
        assert_eq!(clock.now_ns(), 1_000_000);
        assert_eq!(dead.boot_reads.get(), 0, "dead BAR detected before polling SRAM");
        assert_eq!(dma.calls, 0);
    }
}

#[test]
fn mac_resolution_adt_then_regs_then_nvram() {
    for (adt, regs, flash, expected, reads) in [
        (Some(OVERRIDE), true, [0; 2], Some(OVERRIDE), false),
        (Some([0xff; 6]), true, [0; 2], Some(FACTORY), false),
        (None, false, [0x0211, 0x2233_4455], Some(FACTORY), true),
        (None, false, [0, 0], None, true),
        (Some([0; 6]), false, [0x0111, 0x2233_4455], None, true),
    ] {
        let (chip, mut dma, clock) = rig();
        if regs {
            chip.put(0x410, 0x0211);
            chip.put(0x414, 0x2233_4455);
        }
        chip.nvram.set(flash);
        let got = Bcm57762::start(&chip, &mut dma, &clock, adt).map(|nic| nic.mac());
        assert_eq!(got, expected.ok_or(HalError::Corrupt));
        let arb: Vec<_> = chip.writes.borrow().iter().filter(|w| w.0 == 0x7020).map(|w| w.1).collect();
        assert_eq!(arb, if reads { &[2, 32][..] } else { &[][..] });
        if let Some([a, b, c, d, e, f]) = expected {
            for i in 0..4 {
                assert_eq!(chip.r32(0x410 + i * 8), u32::from(u16::from_be_bytes([a, b])));
                assert_eq!(chip.r32(0x414 + i * 8), u32::from_be_bytes([c, d, e, f]));
                assert_eq!(chip.r32(0x470 + i * 4), u32::MAX);
            }
            let seed = [a, b, c, d, e, f].into_iter().map(u32::from).sum::<u32>() & 0x3ff;
            assert_eq!(chip.r32(0x438), seed);
            assert_eq!(chip.r32(0x43c), 1522);
        } else {
            assert!(dma.bus.borrow().is_empty());
        }
    }
    for grant in [false, true] {
        let (chip, mut dma, clock) = rig();
        chip.grant.set(grant);
        chip.nv_complete.set(false);
        assert_eq!(Bcm57762::start(&chip, &mut dma, &clock, None).err(), Some(HalError::Io));
        assert!(chip.writes.borrow().contains(&(0x7020, 32)), "release pending and granted requests");
        assert_eq!(chip.r32(0x7024), 0);
        assert_eq!(dma.calls, 0);
    }
}

#[test]
fn phy_autoneg_and_mac_mode_gmii_mii_sync() {
    let (chip, mut dma, clock) = rig();
    chip.mdio_transfer_ns.set(2_000_000);
    let mut nic = Bcm57762::start(&chip, &mut dma, &clock, Some(FACTORY)).expect("PHY startup with 2 ms MDIO transactions");
    assert_eq!(nic.link(), NetLink::default());
    assert_eq!(chip.phy.borrow()[4] & 0x1e1, 0x1e1);
    assert_ne!(chip.phy.borrow()[9] & 0x200, 0);
    assert_eq!(chip.phy.borrow()[0] & 0x1200, 0x1200);
    for (aux, up, speed_mbps, full_duplex, bits) in
        [(5, true, 100, true, 4), (7, true, 1000, true, 8), (1, true, 10, false, 6), (0, false, 0, false, 4)]
    {
        chip.phy.borrow_mut()[1] = if up { 4 } else { 0 };
        chip.phy.borrow_mut()[0x19] = aux << 8;
        assert_eq!(nic.poll_link(&clock), NetLink { up, speed_mbps, full_duplex });
        assert_eq!(chip.r32(0x400) & 14, bits);
        assert_eq!(chip.r32(0x400) & MAC_DMA, MAC_DMA);
    }
    let (stuck, mut dma, clock) = rig();
    stuck.put(0x44c, 1 << 29);
    assert_eq!(Bcm57762::start(&stuck, &mut dma, &clock, Some(FACTORY)).err(), Some(HalError::Io));
    assert_eq!(dma.calls, 0, "a stuck MDIO port leaves DMA stopped");
}

#[test]
fn link_sampling_services_frames_while_mdio_is_busy() {
    let (chip, mut dma, clock) = rig();
    let mut nic = Bcm57762::start(&chip, &mut dma, &clock, Some(FACTORY)).unwrap();
    chip.mdio_transfer_ns.set(2_000_000);
    chip.phy.borrow_mut()[1] = 4;
    chip.phy.borrow_mut()[0x19] = 7 << 8;
    for step in 0..3 {
        let start = clock.now_ns();
        assert_eq!(nic.service_link(&clock, step == 0), NetLink::default());
        let mut frame = [0; 64];
        assert!(nic.send(&[step; 64]));
        assert_eq!(nic.recv(&mut frame), Some(64));
        assert_eq!(frame, [step; 64]);
        assert_eq!(start, clock.now_ns(), "no wait for the pending MDIO transaction");
        clock.wait(2_000_000);
    }
    assert_eq!(nic.service_link(&clock, false), NetLink { up: true, speed_mbps: 1000, full_duplex: true });
    assert_eq!(chip.r32(MAC_MODE) & MAC_PORT_MASK, MAC_PORT_GMII);
}

#[test]
fn warm_restart_waits_for_mdio_then_transfers_a_frame() {
    let (chip, mut dma, clock) = rig();
    let mut nic = Bcm57762::start(&chip, &mut dma, &clock, Some(FACTORY)).unwrap();
    let cold_start_ns = clock.now_ns();
    nic.stop(&clock).unwrap();
    drop(nic);

    let ready_ns = clock.now_ns() + cold_start_ns + 20_000_000;
    chip.mdio_ready_ns.set(ready_ns);
    let mut nic = Bcm57762::start(&chip, &mut dma, &clock, Some(FACTORY)).unwrap();
    assert_eq!(clock.now_ns(), ready_ns, "resume as soon as the PHY answers");
    let frame = [0x5a; 64];
    let mut received = [0; 64];
    assert!(nic.send(&frame));
    assert_eq!(nic.recv(&mut received), Some(frame.len()));
    assert_eq!(received, frame);
}

#[test]
fn phy_mdio_timeouts_precede_dma_allocation() {
    for (command, timeout_ns, probes) in [(0, 100_000_000, 101), (MI_BUSY, phy::MDIO_BUSY_TIMEOUT_NS, 0)] {
        let (chip, mut dma, clock) = rig();
        chip.mdio_ready_ns.set(u64::MAX);
        chip.put(MAC_MI_COM, command);
        assert_eq!(Bcm57762::start(&chip, &mut dma, &clock, Some(FACTORY)).err(), Some(HalError::Io));
        assert_eq!(dma.calls, 0);
        assert_eq!(clock.now_ns(), 1_280_000 + timeout_ns, "1 ms reset, 200 us bootcode and 80 us MDIO setup");
        let writes = chip.writes.borrow();
        let commands = writes.iter().filter(|w| w.0 == MAC_MI_COM).map(|w| w.1);
        let read_bmsr = MI_BUSY | MI_READ | (1 << 21) | (1 << 16);
        assert!(commands.eq(std::iter::repeat(read_bmsr).take(probes)), "only probe BMSR until the PHY answers");
    }
}

#[test]
fn mock_mmio_loopback_arp_icmp_and_ring_wrap() {
    let (chip, mut dma, clock) = rig();
    let mut nic = Bcm57762::start(&chip, &mut dma, &clock, Some(FACTORY)).unwrap();
    assert_eq!(chip.r32(0x26c), 511);
    let (status, _) = chip.region(chip.address(0x3c38));
    let local = Endpoint { mac: nic.mac(), ip: [192, 0, 2, 1], port: 0 };
    let peer = Endpoint { mac: OVERRIDE, ip: [192, 0, 2, 2], port: 0 };
    let (mut frame, mut wire, mut reply) = ([0; 1514], [0; 1514], [0; 1514]);
    for seq in 0..261u16 {
        let arp = seq % 2 == 0;
        let body = [0, 1, (seq >> 8) as u8, seq as u8, 0xab];
        let n = if arp {
            net::build_arp(&mut frame, net::ARP_OP_REQUEST, &peer, &local)
        } else {
            net::build_icmp(&mut frame, net::ICMP_ECHO_REQUEST, &peer, &local, seq, &body)
        }
        .unwrap();
        assert!(nic.send(&frame[..n]));
        assert_eq!(nic.recv(&mut wire), Some(n));
        assert_eq!(&wire[..n], &frame[..n]);
        let n = net::auto_reply(&local, &net::parse_frame(&wire[..n]).unwrap(), seq, &mut reply).unwrap();
        assert!(nic.send(&reply[..n]));
        assert_eq!(nic.recv(&mut wire), Some(n));
        assert_eq!(&wire[..n], &reply[..n]);
        match net::parse_frame(&wire[..n]).unwrap() {
            Packet::Arp { op, target_ip, .. } if arp => assert_eq!((op, target_ip), (net::ARP_OP_REPLY, peer.ip)),
            Packet::Icmp { kind, body: echo, .. } if !arp => assert_eq!((kind, echo), (net::ICMP_ECHO_REPLY, &body[..])),
            packet => panic!("unexpected reply {packet:?}"),
        }
        assert_eq!(chip.flushed_irq.get(), u32::from(chip.tag.get()) << 24, "read back the tagged interrupt ack");
        assert_eq!(StatusBlock::snapshot(&status).rx_std_cons, chip.std_rx.get());
    }
    assert_eq!((chip.tx.get(), chip.ret.get(), chip.r32(0x26c)), (10, 10, 9));
    assert!(nic.tx_idle());
    assert!(!nic.send(&[]) && !nic.send(&[0; 1515]));
    chip.bad_next.set(true);
    assert!(nic.send(&[0xcd; 60]));
    assert!(nic.send(&[0xab; 42]));
    wire.fill(0xff);
    assert_eq!(nic.recv(&mut wire), Some(60), "skip bad CRC and strip FCS from the next return");
    assert_eq!((&wire[..42], &wire[42..60], wire[60]), (&[0xab; 42][..], &[0; 18][..], 0xff));
    assert_eq!(nic.rx_bad(), 1);
    assert_eq!(nic.recv(&mut wire), None);
    assert_eq!(chip.r32(0x26c), 11, "both buffers recycled");
    let last_ack = chip.r32(0x204);
    assert!(nic.send(&[1; 100]) && nic.send(&[2; 100]));
    assert_eq!(nic.recv(&mut wire[..15]), Some(15));
    nic.ack_irq();
    assert_eq!(chip.r32(0x204), last_ack, "pending second return keeps its interrupt");
    assert_eq!(nic.recv(&mut wire), Some(100));
    assert_eq!(&wire[..100], &[2; 100]);
    assert_eq!(chip.r32(0x204), u32::from(chip.tag.get()) << 24);

    assert_eq!(chip.r32(MAC_RX_MTU_SIZE), 1522);
    let n = net::build_udp(&mut frame, &peer, &local, 0, &[0x5a; net::UDP_MAX_PAYLOAD]).unwrap();
    assert_eq!(n, 1514);
    assert!(nic.send(&frame[..n]));
    assert_eq!(nic.recv(&mut wire), Some(n));
    assert_eq!(wire, frame);

    chip.loopback.set(false);
    for _ in 0..511 {
        assert!(nic.send(&[0x11]));
    }
    assert!(!nic.tx_idle() && !nic.send(&[0x22]), "never overwrite an outstanding TX descriptor");
}

#[test]
fn burst_posts_one_tx_and_one_rx_mailbox_pair_and_ack() {
    let (chip, mut dma, clock) = rig();
    let mut nic = Bcm57762::start(&chip, &mut dma, &clock, Some(FACTORY)).unwrap();
    let mut frame = [0; 64];
    chip.writes.borrow_mut().clear();
    {
        let mut batch = nic.batch();
        for seq in 0..64 {
            assert!(batch.send(&[seq; 64]));
        }
        assert!(chip.writes.borrow().is_empty());
    }
    assert_eq!(chip.writes.borrow().as_slice(), &[(MAILBOX_SNDHOST_PROD_IDX_0, 64)]);
    chip.writes.borrow_mut().clear();
    let reads = chip.irq_reads.get();
    {
        let mut batch = nic.batch();
        for seq in 0..64 {
            assert_eq!(batch.recv(&mut frame), Some(64));
            assert_eq!(frame, [seq; 64]);
        }
        assert!(chip.writes.borrow().is_empty());
    }
    assert_eq!(chip.writes.borrow().as_slice(), &[
        (MAILBOX_RCV_STD_PROD_IDX, 63),
        (MAILBOX_RCVRET_CON_IDX_0, 64),
        (MAILBOX_INTERRUPT_0, 64 << 24),
    ]);
    assert_eq!(chip.irq_reads.get(), reads + 1);
    chip.writes.borrow_mut().clear();
    assert_eq!(nic.recv(&mut frame), None);
    assert!(chip.writes.borrow().is_empty(), "idle poll must not ring any mailbox");
}

#[test]
fn partial_burst_keeps_wrapped_tag_pending_and_idle_flushes_tx() {
    let (chip, mut dma, clock) = rig();
    let mut nic = Bcm57762::start(&chip, &mut dma, &clock, Some(FACTORY)).unwrap();
    assert_eq!(chip.r32(MSGINT_MODE), 0, "no messages before the PCI capability is on");
    chip.put(MSGINT_MODE, 1 << 5);
    nic.enable_messages();
    assert_eq!(chip.r32(MSGINT_MODE), 1 << 5 | ENABLE);
    assert!(nic.set_interrupts(true));
    assert_eq!(chip.r32(MISC_HOST_CTRL), HOST_CTRL);
    assert!(nic.set_interrupts(false));
    assert_eq!(chip.r32(MISC_HOST_CTRL), HOST_CTRL | MASK_PCI_INT);
    {
        let mut batch = nic.batch();
        for seq in 0..=u8::MAX {
            assert!(batch.send(&[seq; 64]));
        }
        assert!(batch.tx_idle());
        assert_eq!(chip.tx.get(), 256);
    }
    chip.writes.borrow_mut().clear();
    let mut frame = [0; 64];
    for burst in 0..4 {
        {
            let mut batch = nic.batch();
            for offset in 0..64 {
                assert_eq!(batch.recv(&mut frame), Some(64));
                assert_eq!(frame, [burst * 64 + offset; 64]);
            }
        }
        let writes = chip.writes.borrow();
        assert_eq!(writes.iter().filter(|w| w.0 == MAILBOX_INTERRUPT_0).count(), usize::from(burst == 3));
    }
    assert_eq!(chip.writes.borrow().last(), Some(&(MAILBOX_INTERRUPT_0, 0)));
}

#[test]
fn tagged_ack_leaves_dma_status_read_only_and_rx_filters_wire_errors() {
    let (chip, mut dma, clock) = rig();
    let mut nic = Bcm57762::start(&chip, &mut dma, &clock, Some(FACTORY)).unwrap();
    let (status, _) = chip.region(chip.address(HOSTCC_STATUS_ADDR));
    let (returns, _) = chip.region(chip.address(SRAM_RX_RET_RCB));
    let frame = [0x5a; 64];
    let mut received = [0; 64];
    for (flags, expected) in [(1 << 20, Some(64)), (1 << 16, None), (1 << 19, None)] {
        let slot = usize::from(chip.ret.get());
        assert!(nic.send(&frame));
        returns.w32(slot * 32 + 20, flags);
        // The outstanding immutable borrow traps even an unchanged write to the DMA block.
        let read_only = status.bytes.borrow();
        assert_eq!(nic.recv(&mut received), expected);
        if expected.is_some() {
            assert_eq!(received, frame);
        }
        assert_eq!(chip.flushed_irq.get(), u32::from(chip.tag.get()) << 24);
        let writes = chip.writes.borrow().len();
        nic.ack_irq();
        assert_eq!(chip.writes.borrow().len(), writes, "same tag acknowledged once despite UPDATED");
        assert_eq!(read_only[0], STATUS_UPDATED as u8);
    }
    assert_eq!(nic.rx_bad(), 2);
}

#[test]
fn m3_bcm57762_64bit_dma_descriptors_preserve_1tib_upper_bits() {
    const BASE: u64 = 0x100_0010_0000;
    let (chip, mut dma, clock) = rig();
    dma.next = BASE;
    let mut nic = Bcm57762::start(&chip, &mut dma, &clock, Some(FACTORY)).unwrap();
    assert_eq!(nic.mac(), FACTORY);

    // The mock assigns increasing bus addresses. Compare device-visible words with the
    // allocator's record of the six live regions, including the packet buffer slabs.
    let allocated: Vec<_> = dma.bus.borrow().keys().copied().collect();
    let [status, tx_ring, rx_std_ring, rx_ret_ring, tx_bufs, rx_bufs] = allocated[..] else {
        panic!("expected six live DMA regions");
    };
    for (reg, expected) in [(HOSTCC_STATUS_ADDR, status), (STD_RCB, rx_std_ring),
                            (SRAM_TX_RCB, tx_ring), (SRAM_RX_RET_RCB, rx_ret_ring)] {
        assert_eq!(chip.r32(reg), 0x100, "high word at {reg:#x}");
        assert_eq!(chip.address(reg), expected, "full bus address at {reg:#x}");
    }

    let (rx, _) = chip.region(rx_std_ring);
    let posted = chip.r32(MAILBOX_RCV_STD_PROD_IDX) as u16;
    assert_eq!(usize::from(posted), RING_LEN - 1);
    for slot in 0..posted {
        let bd = RxBd::get(&rx, slot);
        let bus = u64::from(bd.addr_hi) << 32 | u64::from(bd.addr_lo);
        assert_eq!(bd.addr_hi, 0x100, "RX slot {slot}");
        assert!((BASE..0x100_8000_0000).contains(&bus), "RX slot {slot}");
        assert_eq!(bus, rx_bufs + u64::from(slot) * BUF_LEN as u64, "RX slot {slot}");
    }

    let frame = [0x5a; 64];
    assert!(nic.send(&frame));
    let (tx, _) = chip.region(tx_ring);
    assert_eq!(tx.r32(0), 0x100, "TX descriptor high word");
    assert_eq!(u64::from(tx.r32(0)) << 32 | u64::from(tx.r32(4)), tx_bufs);
    let mut received = [0; 64];
    assert_eq!(nic.recv(&mut received), Some(frame.len()));
    assert_eq!(received, frame);
    let recycled = RxBd::get(&rx, posted);
    assert_eq!(u64::from(recycled.addr_hi) << 32 | u64::from(recycled.addr_lo), rx_bufs);
}

#[test]
fn oom_rollback_and_16k_alignment_check() {
    for fail in 1..=6 {
        let (chip, mut dma, clock) = rig();
        dma.fail = Some(fail);
        assert_eq!(Bcm57762::start(&chip, &mut dma, &clock, Some(FACTORY)).err(), Some(HalError::OutOfMemory));
        assert_eq!(dma.frees, fail - 1);
        assert!(dma.bus.borrow().is_empty());
        for reg in [0x468, 0x45c, 0x3c00, 0x4800, 0x4c00, 0x6800] {
            assert_eq!(chip.r32(reg), 0);
        }
        assert_ne!(chip.r32(0x68) & 2, 0);
    }
    let (chip, mut dma, clock) = rig();
    dma.misalign = Some(3);
    assert_eq!(Bcm57762::start(&chip, &mut dma, &clock, Some(FACTORY)).err(), Some(HalError::UnalignedAddress));
    assert_eq!(dma.frees, 3);
    assert!(dma.bus.borrow().is_empty());
}
