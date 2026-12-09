//! Host tests on mock hardware: register blocks that log every access with its virtual time
//! into one shared log (so ordering across blocks can be checked), an ECAM that routes config
//! cycles by the bus numbers the driver writes into the bridges, BARs that size like real ones,
//! and DMA memory the tests walk the DART tables in, as the hardware does.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use apple_dart::layout::{t8110, table_index, PARAMS1, PARAMS1_PAGE_SHIFT_SHIFT, PARAMS2, PARAMS2_BYPASS_SUPPORT, PARAMS3, PTE_VALID};
use apple_dart::{Dart, DartGen, DART_PAGE_SIZE};
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::hal::HalError;
use makepad_os_core::pci::*;

use crate::dma::{DartDomain, IovaPool, SharedDart};
use crate::ecam::{AppleEcam, PcieRange};
use crate::rc::*;
use crate::regs::*;

const ECAM: u8 = 0xE0;
const RC: u8 = 0xC0;
const DART: u8 = 0xD0;
const MSIX: u8 = 0xA0;
const PHYS_FREE: u8 = 0xF0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ev {
    blk: u8,
    write: bool,
    off: u32,
    val: u32,
    t: u64,
}

/// The shared access log and virtual time.
#[derive(Clone, Default)]
struct World {
    log: Rc<RefCell<Vec<Ev>>>,
    now: Rc<Cell<u64>>,
}

impl World {
    fn push(&self, blk: u8, write: bool, off: u32, val: u32) {
        self.log.borrow_mut().push(Ev { blk, write, off, val, t: self.now.get() });
    }
    fn of(&self, blk: u8) -> Vec<Ev> {
        self.log.borrow().iter().copied().filter(|e| e.blk == blk).collect()
    }
    fn pos(&self, f: impl Fn(&Ev) -> bool) -> Option<usize> {
        self.log.borrow().iter().position(f)
    }
    fn clock(&self) -> Clk {
        Clk(self.now.clone())
    }
}

#[derive(Clone)]
struct Clk(Rc<Cell<u64>>);

impl Clock for Clk {
    fn now_ns(&self) -> u64 {
        self.0.get()
    }
    fn wait(&self, ns: u64) {
        self.0.set(self.0.get() + ns.max(1));
    }
}

type Regs = BTreeMap<u32, u32>;
type ReadHook = Box<dyn FnMut(&mut Regs, u32)>;
type WriteHook = Box<dyn FnMut(&mut Regs, u32, u32)>;

/// A 32-bit-only register block; hooks model the hardware's reactions.
#[derive(Clone)]
struct Blk {
    id: u8,
    w: World,
    regs: Rc<RefCell<Regs>>,
    rd: Rc<RefCell<Option<ReadHook>>>,
    wr: Rc<RefCell<Option<WriteHook>>>,
}

impl Blk {
    fn new(w: &World, id: u8) -> Self {
        Self { id, w: w.clone(), regs: Rc::default(), rd: Rc::default(), wr: Rc::default() }
    }
    fn get(&self, off: u32) -> u32 {
        self.regs.borrow().get(&off).copied().unwrap_or(0)
    }
    fn set(&self, off: u32, v: u32) {
        self.regs.borrow_mut().insert(off, v);
    }
    fn on_read(&self, h: impl FnMut(&mut Regs, u32) + 'static) {
        *self.rd.borrow_mut() = Some(Box::new(h));
    }
    fn on_write(&self, h: impl FnMut(&mut Regs, u32, u32) + 'static) {
        *self.wr.borrow_mut() = Some(Box::new(h));
    }
}

impl Mmio for Blk {
    fn r8(&self, _: u32) -> u8 {
        panic!("block {:#x}: 8-bit access", self.id)
    }
    fn r16(&self, _: u32) -> u16 {
        panic!("block {:#x}: 16-bit access", self.id)
    }
    fn r32(&self, off: u32) -> u32 {
        if let Some(h) = self.rd.borrow_mut().as_mut() {
            h(&mut self.regs.borrow_mut(), off);
        }
        let v = self.get(off);
        self.w.push(self.id, false, off, v);
        v
    }
    fn w8(&self, _: u32, _: u8) {
        panic!("block {:#x}: 8-bit access", self.id)
    }
    fn w16(&self, _: u32, _: u16) {
        panic!("block {:#x}: 16-bit access", self.id)
    }
    fn w32(&self, off: u32, v: u32) {
        self.w.push(self.id, true, off, v);
        self.set(off, v);
        if let Some(h) = self.wr.borrow_mut().as_mut() {
            h(&mut self.regs.borrow_mut(), off, v);
        }
    }
}

/// One PCI function in the mock topology. `parent`: the bridge it sits behind (None: bus 0).
struct Func {
    parent: Option<usize>,
    dev: u8,
    func: u8,
    cfg: [u32; 1024],
    /// Writable bits of each BAR dword (0: not implemented).
    bar_mask: [u32; 6],
}

impl Func {
    fn new(parent: Option<usize>, dev: u8, id: u32, class: u32, header: u8) -> Self {
        let mut cfg = [0; 1024];
        cfg[0] = id;
        cfg[2] = class << 8;
        cfg[3] = u32::from(header) << 16;
        Self { parent, dev, func: 0, cfg, bar_mask: [0; 6] }
    }
    fn is_bridge(&self) -> bool {
        (self.cfg[3] >> 16) as u8 & PCI_HEADER_KIND_MASK == PCI_HEADER_KIND_BRIDGE
    }
    /// A memory BAR of `size` bytes in slot `i` (and `i + 1` when 64-bit).
    fn bar(mut self, i: usize, size: u64, is64: bool, pref: bool) -> Self {
        let mask = !(size - 1);
        self.cfg[4 + i] = if is64 { 4 } else { 0 } | if pref { 8 } else { 0 };
        self.bar_mask[i] = mask as u32 & !0xF;
        if is64 {
            self.bar_mask[i + 1] = (mask >> 32) as u32;
        }
        self
    }
    fn io_bar(mut self, i: usize, size: u32) -> Self {
        self.cfg[4 + i] = 1;
        self.bar_mask[i] = !(size - 1) & !3;
        self
    }
    /// Capabilities `(offset, first dword, second dword)`, linked in the order given.
    fn caps(mut self, caps: &[(u16, u32, u32)]) -> Self {
        self.cfg[1] |= 1 << 20; // status: capability list
        self.cfg[13] = caps.first().map_or(0, |c| u32::from(c.0));
        for (n, &(at, d0, d1)) in caps.iter().enumerate() {
            let next = caps.get(n + 1).map_or(0, |c| u32::from(c.0));
            self.cfg[usize::from(at) / 4] = d0 | next << 8;
            self.cfg[usize::from(at) / 4 + 1] = d1;
        }
        self
    }
}

/// A PCIe capability of Device/Port Type `ty`.
fn exp_cap(at: u16, ty: u32) -> (u16, u32, u32) {
    (at, u32::from(PCI_CAP_ID_EXP) | (ty << 4 | 2) << 16, 0)
}

fn bridge_fn(parent: Option<usize>, dev: u8, id: u32, ty: u32) -> Func {
    Func::new(parent, dev, id, 0x06_0400, 1).caps(&[exp_cap(0x40, ty)])
}

/// The ECAM window: routes a config cycle on bus N through the bridge whose secondary is N.
#[derive(Clone)]
struct Ecam {
    w: World,
    funcs: Rc<RefCell<Vec<Func>>>,
    narrow: Rc<Cell<u32>>,
}

impl Ecam {
    fn add(&self, f: Func) -> usize {
        self.funcs.borrow_mut().push(f);
        self.funcs.borrow().len() - 1
    }
    fn resolve(&self, off: u32) -> Option<usize> {
        let (bus, dev, func) = ((off >> 20) as u8, (off >> 15) as u8 & 31, (off >> 12) as u8 & 7);
        let funcs = self.funcs.borrow();
        let parent = if bus == 0 { None } else { Some(funcs.iter().position(|f| f.is_bridge() && (f.cfg[6] >> 8) as u8 == bus)?) };
        funcs.iter().position(|f| f.parent == parent && f.dev == dev && f.func == func)
    }
    fn cfg(&self, f: usize, reg: u16) -> u32 {
        self.funcs.borrow()[f].cfg[usize::from(reg) / 4]
    }
    fn set_cfg(&self, f: usize, reg: u16, v: u32) {
        self.funcs.borrow_mut()[f].cfg[usize::from(reg) / 4] = v;
    }
}

impl Mmio for Ecam {
    fn r8(&self, off: u32) -> u8 {
        self.narrow.set(self.narrow.get() + 1);
        (self.r32(off & !3) >> ((off & 3) * 8)) as u8
    }
    fn r16(&self, off: u32) -> u16 {
        self.narrow.set(self.narrow.get() + 1);
        (self.r32(off & !3) >> ((off & 2) * 8)) as u16
    }
    fn r32(&self, off: u32) -> u32 {
        let v = self.resolve(off).map_or(u32::MAX, |f| self.funcs.borrow()[f].cfg[(off as usize & 0xFFF) / 4]);
        self.w.push(ECAM, false, off, v);
        v
    }
    fn w8(&self, off: u32, _: u8) {
        self.narrow.set(self.narrow.get() + 1);
        self.w.push(ECAM, true, off, 0);
    }
    fn w16(&self, off: u32, _: u16) {
        self.narrow.set(self.narrow.get() + 1);
        self.w.push(ECAM, true, off, 0);
    }
    fn w32(&self, off: u32, v: u32) {
        self.w.push(ECAM, true, off, v);
        let Some(i) = self.resolve(off) else { return };
        let mut funcs = self.funcs.borrow_mut();
        let f = &mut funcs[i];
        let reg = off as usize & 0xFFF;
        let old = f.cfg[reg / 4];
        let rw1c_upper = reg == 0x04 || (reg == 0x1C && f.is_bridge());
        f.cfg[reg / 4] = if rw1c_upper {
            (old & 0xFFFF_0000 & !(v & 0xFFFF_0000)) | (v & 0xFFFF)
        } else if (0x10..0x28).contains(&reg) && !f.is_bridge() {
            let m = f.bar_mask[(reg - 0x10) / 4];
            (v & m) | (old & !m)
        } else if reg >= 0x10 && reg < 0x18 {
            old // a bridge's BARs are not implemented
        } else {
            v
        };
    }
}

/// The one MMIO type `ApplePcie` takes for its ECAM, core and port blocks.
#[derive(Clone)]
enum Hw {
    Regs(Blk),
    Cfg(Ecam),
}

macro_rules! hw_delegate {
    ($($f:ident($($a:ident: $t:ty),*) -> $r:ty;)*) => {
        impl Mmio for Hw {
            $(fn $f(&self, $($a: $t),*) -> $r {
                match self {
                    Hw::Regs(b) => b.$f($($a),*),
                    Hw::Cfg(e) => e.$f($($a),*),
                }
            })*
        }
    };
}

hw_delegate! {
    r8(off: u32) -> u8;
    r16(off: u32) -> u16;
    r32(off: u32) -> u32;
    w8(off: u32, v: u8) -> ();
    w16(off: u32, v: u16) -> ();
    w32(off: u32, v: u32) -> ();
}

/// DMA memory addressable by bus address; frees are logged.
#[derive(Clone)]
struct Mem {
    w: World,
    next: Rc<Cell<u64>>,
    live: Rc<RefCell<BTreeMap<u64, Buf>>>,
}

#[derive(Clone)]
struct Buf {
    bus: u64,
    mem: Rc<RefCell<Vec<u8>>>,
}

impl DmaMem for Buf {
    fn bus(&self) -> u64 {
        self.bus
    }
    fn len(&self) -> usize {
        self.mem.borrow().len()
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        dst.copy_from_slice(&self.mem.borrow()[off..off + dst.len()]);
    }
    fn write(&self, off: usize, src: &[u8]) {
        self.mem.borrow_mut()[off..off + src.len()].copy_from_slice(src);
    }
    fn r32(&self, off: usize) -> u32 {
        let mut b = [0; 4];
        self.read(off, &mut b);
        u32::from_le_bytes(b)
    }
    fn w32(&self, off: usize, v: u32) {
        self.write(off, &v.to_le_bytes())
    }
    fn r64(&self, off: usize) -> u64 {
        let mut b = [0; 8];
        self.read(off, &mut b);
        u64::from_le_bytes(b)
    }
    fn w64(&self, off: usize, v: u64) {
        self.write(off, &v.to_le_bytes())
    }
}

impl Mem {
    fn new(w: &World, base: u64) -> Self {
        Self { w: w.clone(), next: Rc::new(Cell::new(base)), live: Rc::default() }
    }
    /// The 8-byte word the device reads at bus address `bus`.
    fn r64(&self, bus: u64) -> u64 {
        let live = self.live.borrow();
        let (start, buf) = live.range(..=bus).next_back().expect("a live DMA buffer");
        buf.r64((bus - start) as usize)
    }
    fn r32(&self, bus: u64) -> u32 {
        self.r64(bus) as u32
    }
}

impl DmaAlloc for Mem {
    type Buf = Buf;
    fn alloc(&mut self, bytes: usize, _: bool) -> Result<Buf, HalError> {
        let len = bytes.max(1).next_multiple_of(0x4000);
        let bus = self.next.get();
        self.next.set(bus + len as u64);
        let buf = Buf { bus, mem: Rc::new(RefCell::new(vec![0; len])) };
        self.live.borrow_mut().insert(bus, buf.clone());
        Ok(buf)
    }
    fn free(&mut self, buf: Buf) {
        self.w.push(PHYS_FREE, true, 0, (buf.bus >> 14) as u32);
        self.live.borrow_mut().remove(&buf.bus);
    }
}

#[derive(Default)]
struct Plat {
    now: Rc<Cell<u64>>,
    perst: Vec<(u8, bool, u64)>,
    mac: Option<(u8, [u8; 6])>,
}

impl PciePlatform for Plat {
    fn set_perst_gpio(&mut self, port: u8, asserted: bool) -> Result<(), HalError> {
        self.perst.push((port, asserted, self.now.get()));
        Ok(())
    }
    fn adt_mac_for_port(&self, port: u8) -> Option<[u8; 6]> {
        self.mac.filter(|m| m.0 == port).map(|m| m.1)
    }
}

#[derive(Clone, Copy)]
enum Link {
    /// iBoot trained it: link up, port ready, clocks on.
    PreTrained,
    /// Comes up after `n` LINKSTS reads once LTSSM started.
    Cold(u32),
    /// Nothing attached: the link never comes up.
    Empty,
}

fn port_blk(w: &World, index: u8, link: Link) -> Blk {
    let b = Blk::new(w, index);
    if let Link::PreTrained = link {
        b.set(port::LINKSTS, port::LINKSTS_UP);
        b.set(port::STATUS, port::STATUS_READY);
        b.set(port::APPCLK, port::APPCLK_EN);
        b.set(port::REFCLK, port::REFCLK_EN);
        b.set(port::PERST, port::PERST_OFF);
        return b;
    }
    let countdown = Rc::new(Cell::new(0u32));
    let c = countdown.clone();
    b.on_write(move |regs, off, v| {
        if off == port::APPCLK && v & port::APPCLK_EN != 0 {
            regs.insert(port::STATUS, port::STATUS_READY);
        }
        if off == port::LTSSMCTL && v & port::LTSSMCTL_START != 0 {
            c.set(if let Link::Cold(n) = link { n } else { u32::MAX });
        }
    });
    b.on_read(move |regs, off| {
        if off == port::LINKSTS && countdown.get() > 0 && countdown.get() != u32::MAX {
            countdown.set(countdown.get() - 1);
            if countdown.get() == 0 {
                regs.insert(port::LINKSTS, port::LINKSTS_UP);
            }
        }
    });
    b
}

struct Rig {
    w: World,
    ecam: Ecam,
    rc: Blk,
    ports: Vec<(u8, Blk)>,
    plat: Plat,
}

impl Rig {
    /// Root ports at bus 0, device = port index; `links` in port order.
    fn new(links: &[(u8, Link)]) -> Self {
        let w = World::default();
        let ecam = Ecam { w: w.clone(), funcs: Rc::default(), narrow: Rc::default() };
        let rc = Blk::new(&w, RC);
        rc.set(core_rc::STAT, core_rc::STAT_READY);
        let mut ports = Vec::new();
        for &(index, link) in links {
            ecam.add(bridge_fn(None, index, u32::from(PCI_DEV_APCIE_BRIDGE) << 16 | u32::from(PCI_VENDOR_APPLE), 4));
            ports.push((index, port_blk(&w, index, link)));
        }
        let plat = Plat { now: w.now.clone(), ..Plat::default() };
        Self { w, ecam, rc, ports, plat }
    }
    /// The function index of root port `index`.
    fn root(&self, index: u8) -> usize {
        self.ecam.funcs.borrow().iter().position(|f| f.parent.is_none() && f.dev == index).unwrap()
    }
    fn port(&self, index: u8) -> Blk {
        self.ports.iter().find(|p| p.0 == index).unwrap().1.clone()
    }
    fn probe_with(&mut self, cfg: PcieConfig, ranges: &[PcieRange]) -> Result<ApplePcie<Hw, Clk>, HalError> {
        let ports = self.ports.iter().map(|(i, b)| (*i, Hw::Regs(b.clone()))).collect();
        ApplePcie::probe(cfg, Hw::Cfg(self.ecam.clone()), Hw::Regs(self.rc.clone()), ports, ranges, &mut self.plat, self.w.clock())
    }
    fn probe(&mut self) -> ApplePcie<Hw, Clk> {
        self.probe_with(PcieConfig { msi_aic_base: 0x2a0, ..PcieConfig::default() }, &mac_mini_ranges()).expect("probe")
    }
}

/// An M-series `ranges`: a 32-bit window and a prefetchable 64-bit one, both translated.
fn mac_mini_ranges() -> [PcieRange; 2] {
    [
        PcieRange { pci_base: 0x8000_0000, cpu_base: 0x6_8000_0000, size: 0x8000_0000, is_64bit: false, prefetchable: false },
        PcieRange { pci_base: 0x6_0000_0000, cpu_base: 0x7_0000_0000, size: 0x8000_0000, is_64bit: true, prefetchable: true },
    ]
}

fn ecam_off(bus: u8, dev: u8, reg: u16) -> u32 {
    ecam_offset(0, bus, dev, 0) as u32 + u32::from(reg)
}

/// ASMedia ASM3142 xHCI: 64-bit 32 KiB BAR0; PM, 64-bit MSI and MSI-X (8 vectors, table at 0x2000).
fn asm3142(parent: usize) -> Func {
    Func::new(Some(parent), 0, u32::from(PCI_DEV_ASM3142) << 16 | u32::from(PCI_VENDOR_ASMEDIA), 0x0C_0330, 0).bar(0, 0x8000, true, false).caps(&[
        (0x40, u32::from(PCI_CAP_ID_PM) | 3 << 16, 0),
        (0x50, u32::from(PCI_CAP_ID_MSI) | u32::from(MSI_CTRL_64BIT) << 16, 0),
        (0x70, u32::from(PCI_CAP_ID_MSIX) | 7 << 16, 0x2000),
        exp_cap(0x90, 0),
    ])
}

/// Realtek RTL8127: I/O BAR0, 64-bit 64 KiB BAR2, and (synthetic) a prefetchable 4 KiB BAR4.
fn rtl8127(parent: usize) -> Func {
    Func::new(Some(parent), 0, 0x8127 << 16 | 0x10ec, 0x02_0000, 0).io_bar(0, 256).bar(2, 0x1_0000, true, false).bar(4, 0x1000, true, true)
}

#[test]
fn ecam_32bit_aligned_and_rw1c_status_preserved() {
    let mut rig = Rig::new(&[(0, Link::PreTrained), (1, Link::Empty)]);
    let root0 = rig.root(0);
    let ep = rig.ecam.add(asm3142(root0));
    let mut pcie = rig.probe();
    assert_eq!(pcie.port_state(1), PortState::NoLink, "port 1 has nothing attached");
    let log = rig.w.of(ECAM);
    assert!(!log.is_empty() && log.iter().all(|e| e.off % 4 == 0), "every ECAM access is 32-bit aligned");
    assert_eq!(rig.ecam.narrow.get(), 0, "no 8- or 16-bit ECAM access at all");
    assert!(log.iter().all(|e| e.off >> 20 != 1 || (e.off >> 15) & 31 == 0), "devices 1..31 behind a point-to-point link are never probed (they abort)");

    // An endpoint with RW1C status bits pending: master abort (bit 13) and parity (bit 8).
    let status = (1u32 << 13 | 1 << 8 | 1 << 4) << 16;
    rig.ecam.set_cfg(ep, 0x04, status);
    let cfg = pcie.config(PciAddr::new(0, 1, 0, 0));
    cfg.write16(PCI_COMMAND, PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER);
    let last = *rig.w.of(ECAM).last().unwrap();
    assert_eq!((last.write, last.off, last.val), (true, ecam_off(1, 0, 0x04), 0x0006), "write16(COMMAND) writes zeros into the STATUS half");
    assert_eq!(rig.ecam.cfg(ep, 0x04), status | 0x6, "pending status bits survive a command write");
    cfg.write16(0x06, 1 << 13);
    assert_eq!(rig.ecam.cfg(ep, 0x04) >> 16, (1 << 8 | 1 << 4), "a deliberate STATUS write clears only the bit written");

    // The root port's Secondary Status (0x1E) shares its dword with the I/O base and limit.
    rig.ecam.set_cfg(root0, 0x1C, (1 << 13) << 16);
    let root = pcie.config(PciAddr::new(0, 0, 0, 0));
    root.write16(0x1C, 0x00F0);
    assert_eq!(rig.ecam.cfg(root0, 0x1C), (1 << 13) << 16 | 0xF0, "a write of the I/O window keeps Secondary Status pending");
    root.write16(0x1E, 1 << 13);
    assert_eq!(rig.ecam.cfg(root0, 0x1C), 0xF0, "Secondary Status clears when written itself");

    // Gating: no MMIO for a slot no port answers, an unnumbered bus, or device 1 on a link.
    let before = rig.w.of(ECAM).len();
    assert_eq!(pcie.config(PciAddr::new(0, 0, 5, 0)).read32(0), u32::MAX, "bus 0 device 5: no root port");
    assert_eq!(pcie.config(PciAddr::new(0, 0, 0, 1)).read32(0), u32::MAX, "root ports are single-function");
    assert_eq!(pcie.config(PciAddr::new(0, 2, 0, 0)).read32(0), u32::MAX, "bus 2: port 1 has no link, so no bus");
    assert_eq!(pcie.config(PciAddr::new(0, 1, 1, 0)).read32(0), u32::MAX, "device 1 behind a point-to-point link");
    pcie.config(PciAddr::new(0, 2, 0, 0)).write32(0x10, 0x1234);
    assert!(!pcie.config(PciAddr::new(0, 2, 0, 0)).is_open());
    assert_eq!(rig.w.of(ECAM).len(), before, "gated accesses never reach the ECAM window");
    assert_ne!(pcie.config(PciAddr::new(0, 0, 1, 0)).read32(0), u32::MAX, "the unlinked port's own root port still answers");

    let small = AppleEcam::new(&rig.ecam, 1 << 20, 0, 0xFF, PciAddr::new(0, 1, 0, 0), true);
    assert_eq!(small.read32(0), u32::MAX, "an offset past the ECAM window reads all ones");
    let _ = pcie.endpoints();
    pcie.detach_endpoint(99);
}

#[test]
fn port_cold_train_and_iboot_pretrained_fast_path() {
    let mut rig = Rig::new(&[(0, Link::PreTrained), (1, Link::Empty), (2, Link::Cold(3))]);
    // The root complex itself is cold: CTL.RUN brings STAT.READY.
    rig.rc.set(core_rc::STAT, 0);
    rig.rc.on_write(|regs, off, v| {
        if off == core_rc::CTL && v & core_rc::CTL_RUN != 0 {
            regs.insert(core_rc::STAT, core_rc::STAT_READY);
        }
    });
    let (r0, r2) = (rig.root(0), rig.root(2));
    rig.ecam.add(rtl8127(r0));
    rig.ecam.add(asm3142(r2));
    let pcie = rig.probe();
    assert_eq!(rig.rc.get(core_rc::CTL), core_rc::CTL_RUN, "the root complex was started");

    // Port 0: iBoot's link is kept: PERST# untouched, no waiting.
    assert_eq!(pcie.port_state(0), PortState::LinkUp { secondary_bus: 1, subordinate_bus: 1, pre_trained: true });
    let p0 = rig.w.of(0);
    assert!(p0.iter().all(|e| !(e.write && e.off == port::PERST)), "a pre-trained port's PERST# is never touched");
    assert!(p0.iter().all(|e| e.t == 0), "a pre-trained port costs no virtual time");
    assert!(rig.plat.perst.iter().all(|p| p.0 != 0), "nor its PERST# GPIO");
    assert_eq!(rig.port(0).get(port::INTSTAT), u32::MAX, "its stale interrupt status was written back to clear");

    // Port 2: the full cold sequence.
    assert_eq!(pcie.port_state(2), PortState::LinkUp { secondary_bus: 2, subordinate_bus: 2, pre_trained: false });
    let p2 = rig.w.of(2);
    let train: Vec<(u32, u32)> = p2.iter().filter(|e| e.write && [port::APPCLK, port::REFCLK, port::PERST, port::LTSSMCTL].contains(&e.off)).map(|e| (e.off, e.val)).collect();
    let (app, rf) = (port::APPCLK_EN | port::APPCLK_CGDIS, port::REFCLK_EN | port::REFCLK_CGDIS);
    let expect = [(port::APPCLK, app), (port::REFCLK, rf), (port::PERST, 0), (port::PERST, port::PERST_OFF), (port::LTSSMCTL, port::LTSSMCTL_START), (port::APPCLK, port::APPCLK_EN), (port::REFCLK, port::REFCLK_EN)];
    assert_eq!(train, expect, "APPCLK, REFCLK (clock gating off), PERST# low, PERST# high, LTSSM start, clock gating back on");
    assert_eq!(rig.port(2).get(port::INTSTAT), u32::MAX, "a cold-trained port's training events are cleared too");
    let at = |off: u32, val: u32| p2.iter().find(|e| e.write && e.off == off && e.val == val).unwrap().t;
    let status_read = p2.iter().position(|e| !e.write && e.off == port::STATUS).unwrap();
    let refclk = p2.iter().position(|e| e.write && e.off == port::REFCLK).unwrap();
    assert!(status_read < refclk, "STATUS.READY is waited for before REFCLK");
    assert_eq!(at(port::PERST, port::PERST_OFF) - at(port::PERST, 0), T_PVPERL_NS, "PERST# held 100 ms");
    assert_eq!(at(port::LTSSMCTL, port::LTSSMCTL_START) - at(port::PERST, port::PERST_OFF), PERST_SETTLE_NS);
    let link_up = p2.iter().filter(|e| !e.write && e.off == port::LINKSTS).last().unwrap();
    assert_eq!(link_up.val & port::LINKSTS_UP, port::LINKSTS_UP);
    assert_eq!(at(port::MSIADDR, MSI_DOORBELL_BUS_ADDR as u32) - link_up.t, T_RRS_NS, "100 ms after link up before anything else");
    let t_perst = rig.plat.perst.iter().filter(|p| p.0 == 2).map(|p| (p.1, p.2 - at(port::PERST, 0))).collect::<Vec<_>>();
    assert_eq!(t_perst, [(true, 0), (false, T_PVPERL_NS)], "the PERST# GPIO follows the port register");
    let first_cfg = rig.w.pos(|e| e.blk == ECAM && e.off >> 20 == 2).unwrap();
    assert!(rig.w.log.borrow()[first_cfg].t >= link_up.t + T_RRS_NS, "bus 2 is first touched after T_RRS");

    // Port 1: empty, times out at 200 ms, REFCLK off; the others still come up.
    assert_eq!(pcie.port_state(1), PortState::NoLink);
    let p1 = rig.w.of(1);
    let start = p1.iter().find(|e| e.write && e.off == port::LTSSMCTL).unwrap().t;
    let off = p1.iter().find(|e| e.write && e.off == port::REFCLK && e.val & port::REFCLK_EN == 0).expect("REFCLK switched off");
    assert_eq!(off.t - start, LINK_UP_TIMEOUT_NS, "the link wait is bounded at 200 ms");
    assert!(p1.iter().all(|e| !(e.write && e.off == port::MSICFG)), "no MSI set-up on a port without link");
    assert_eq!(pcie.endpoints().len(), 2, "both linked ports' endpoints were found");
    assert_eq!(pcie.port_state(7), PortState::Disabled, "an unknown port");
}

#[test]
fn ranges_translation_bar_assignment_and_asm3142_discovery() {
    // `ranges`: an I/O window (skipped), the 32-bit window and the prefetchable 64-bit window.
    let raw: [[u32; 7]; 3] = [
        [0x0100_0000, 0, 0, 0x6, 0x0000_0000, 0, 0x1_0000],
        [0x0200_0000, 0, 0x8000_0000, 0x6, 0x8000_0000, 0, 0x8000_0000],
        [0x4300_0000, 0x6, 0, 0x7, 0, 0, 0x8000_0000],
    ];
    let be: Vec<u8> = raw.iter().flatten().flat_map(|c| c.to_be_bytes()).collect();
    // ADT: LE cells, each two-cell number a LE u64 (low cell first).
    let le: Vec<u8> = raw.iter().flat_map(|e| [&e[0].to_le_bytes()[..], &(u64::from(e[1]) << 32 | u64::from(e[2])).to_le_bytes(), &(u64::from(e[3]) << 32 | u64::from(e[4])).to_le_bytes(), &(u64::from(e[5]) << 32 | u64::from(e[6])).to_le_bytes()].concat()).collect();
    let (mut fdt, mut adt) = ([None; 4], [None; 4]);
    assert_eq!(PcieRange::parse_fdt_ranges(&be, &mut fdt), 2, "two memory windows; the I/O range is skipped");
    assert_eq!(PcieRange::parse_adt_ranges(&le, &mut adt), 2);
    assert_eq!(fdt, adt, "FDT (big-endian cells, high first) and ADT (LE u64 numbers) parse alike");
    let ranges = [fdt[0].unwrap(), fdt[1].unwrap()];
    assert_eq!(ranges, mac_mini_ranges());
    assert_eq!(ranges[0].pci_to_cpu(0x8010_0000, 0x4000), Some(0x6_8010_0000), "pci_to_cpu adds the window offset");
    assert_eq!(ranges[0].pci_to_cpu(0xFFFF_F000, 0x2000), None, "a span leaving the window");

    // A t6051-like topology: a switch behind port 1 (an SD reader on its second downstream
    // port), RTL8127 behind pci-bridge2@2, ASM3142 behind pci-bridge3@3.
    let mut rig = Rig::new(&[(1, Link::PreTrained), (2, Link::PreTrained), (3, Link::PreTrained)]);
    let (r1, r2, r3) = (rig.root(1), rig.root(2), rig.root(3));
    let up = rig.ecam.add(bridge_fn(Some(r1), 0, 0x1234_5678, 5));
    let down0 = rig.ecam.add(bridge_fn(Some(up), 0, 0x1234_5679, 6));
    let down1 = rig.ecam.add(bridge_fn(Some(up), 1, 0x1234_5679, 6));
    rig.ecam.add(Func::new(Some(down1), 0, 0x9755 << 16 | 0x17a0, 0x08_0501, 0).bar(0, 0x1000, false, false));
    rig.ecam.add(rtl8127(r2));
    rig.ecam.add(asm3142(r3));
    rig.plat.mac = Some((2, [0x02, 0, 0, 0, 0x81, 0x27]));
    let pcie = rig.probe_with(PcieConfig::default(), &ranges).unwrap();

    assert_eq!(pcie.port_state(1), PortState::LinkUp { secondary_bus: 1, subordinate_bus: 4, pre_trained: true }, "the switch takes buses 2..=4");
    assert_eq!(pcie.port_state(2), PortState::LinkUp { secondary_bus: 5, subordinate_bus: 5, pre_trained: true });
    assert_eq!(pcie.port_state(3), PortState::LinkUp { secondary_bus: 6, subordinate_bus: 6, pre_trained: true });
    assert_eq!(rig.ecam.cfg(r1, PCI_BRIDGE_BUSES), 4 << 16 | 1 << 8, "root port 1: primary 0, secondary 1, subordinate tightened to 4");

    let sd = pcie.find_by_id(0x17a0, 0x9755).expect("the SD reader behind the switch");
    let rtl = pcie.find_by_id(0x10ec, 0x8127).expect("RTL8127");
    let asm = pcie.find_by_id(PCI_VENDOR_ASMEDIA, PCI_DEV_ASM3142).expect("ASM3142");
    let eps = pcie.endpoints();
    assert_eq!((eps[sd].rid, eps[rtl].rid, eps[asm].rid), (0x0400, 0x0500, 0x0600), "requester ids are bus << 8 | devfn");
    assert_eq!((eps[rtl].port_index, eps[rtl].adt_mac), (2, Some([0x02, 0, 0, 0, 0x81, 0x27])), "the ADT MAC rides along for port 2's endpoint");
    assert_eq!(eps[asm].adt_mac, None);
    assert_eq!(pcie.xhci_endpoints(), [asm], "the PCIe xHCI is found by class 0C:03:30");
    assert_eq!(pcie.find_by_class(0x0C, 0x03, None), [asm]);

    for (i, ep) in eps.iter().enumerate() {
        for (b, bar) in ep.bars.iter().enumerate().filter(|(_, b)| b.size != 0 && b.flags & PCI_BAR_IO == 0) {
            let range = ranges.iter().find(|r| r.pci_to_cpu(bar.pci_bus, bar.size).is_some()).expect("each BAR lies in a window");
            assert_eq!(bar.pci_bus % 0x4000, 0, "endpoint {i} BAR{b}: 16 KiB aligned");
            assert_eq!(bar.cpu_phys, range.cpu_base + (bar.pci_bus - range.pci_base), "endpoint {i} BAR{b}: CPU address through the window");
            assert_eq!(range.prefetchable, bar.flags & PCI_BAR_PREFETCH != 0, "endpoint {i} BAR{b}: the window of its kind");
            assert_eq!(ep.desc.bars[b].phys, bar.cpu_phys, "the descriptor carries the CPU address");
        }
    }
    assert_eq!(eps[rtl].bars[0].flags & PCI_BAR_IO, PCI_BAR_IO, "the I/O BAR is left alone");
    assert_eq!(eps[asm].bars[0].size, 0x8000);
    let asm_fn = rig.ecam.funcs.borrow().len() - 1;
    let pci = eps[asm].bars[0].pci_bus;
    assert_eq!((rig.ecam.cfg(asm_fn, 0x10) & !0xF, rig.ecam.cfg(asm_fn, 0x14)), (pci as u32, (pci >> 32) as u32), "the BAR register holds the bus address");
    assert_eq!(rig.ecam.cfg(asm_fn, 0x04) & 0x7, 0, "endpoints are left with decoding and bus mastering off");

    // Bridge windows: 1 MiB grained, covering what lies behind them, disjoint across ports.
    let window = |f: usize| {
        let b = pcie.config(rig.ecam_addr(f)).read_window();
        (b.mem, b.pref)
    };
    let covers = |w: PciWindow, bar: &ApplePciBar| w.holds(bar.pci_bus, bar.size);
    let (m2, p2) = window(r2);
    let (m3, p3) = window(r3);
    for w in [m2, p2, m3] {
        assert_eq!((w.base % (1 << 20), w.end % (1 << 20)), (0, 0), "windows on 1 MiB boundaries");
    }
    assert!(covers(m2, &eps[rtl].bars[2]) && covers(p2, &eps[rtl].bars[4]), "port 2's windows cover RTL8127's BARs");
    assert!(covers(m3, &eps[asm].bars[0]), "port 3's window covers the ASM3142 BAR");
    assert_eq!(p3, PciWindow::CLOSED, "nothing prefetchable behind port 3: closed");
    assert!(m2.end <= m3.base || m3.end <= m2.base, "ports' windows do not overlap");
    let (m1, _) = window(r1);
    let (mu, _) = window(up);
    let (md1, _) = window(down1);
    assert!(covers(m1, &eps[sd].bars[0]) && covers(mu, &eps[sd].bars[0]) && covers(md1, &eps[sd].bars[0]), "every bridge on the way covers the SD BAR");
    assert_eq!(window(down0), (PciWindow::CLOSED, PciWindow::CLOSED), "an empty downstream port stays closed");
    assert_eq!(rig.ecam.cfg(r2, 0x04) & 0x6, 0x6, "root ports decode and forward");

    // Gating after enumeration: the switch's internal bus has several devices; links do not.
    assert_ne!(pcie.config(PciAddr::new(0, 2, 1, 0)).read32(0), u32::MAX, "the switch's internal bus is not point-to-point");
    assert_eq!(pcie.config(PciAddr::new(0, 5, 1, 0)).read32(0), u32::MAX);
}

impl Rig {
    fn ecam_addr(&self, f: usize) -> PciAddr {
        let funcs = self.ecam.funcs.borrow();
        let bus = funcs[f].parent.map_or(0, |p| (funcs[p].cfg[6] >> 8) as u8);
        PciAddr::new(0, bus, funcs[f].dev, funcs[f].func)
    }
}

trait ReadWindow {
    fn read_window(&self) -> PciBridge;
}

impl<C: ConfigAccess> ReadWindow for C {
    fn read_window(&self) -> PciBridge {
        read_bridge(self).expect("a bridge")
    }
}

/// A T8110 DART block reporting 42-bit PAs and `va_bits` IOVAs, 16 streams, never busy.
fn t8110(w: &World, va_bits: u32) -> Blk {
    let b = Blk::new(w, DART);
    b.set(PARAMS1, 14 << PARAMS1_PAGE_SHIFT_SHIFT);
    b.set(PARAMS2, PARAMS2_BYPASS_SUPPORT);
    b.set(PARAMS3, 42 << 24 | va_bits << 16);
    b.set(t8110::PARAMS4, 16);
    b
}

/// The DART's own walk: from the TTBR of `sid` through the tables in `tables`.
fn hw_walk(dart: &Blk, tables: &Mem, levels: u32, sid: u16, iova: u64) -> Option<u64> {
    let ttbr = dart.get(DartGen::T8110.ttbr(sid));
    if ttbr & t8110::TTBR_VALID == 0 {
        return None;
    }
    let mut table = u64::from(ttbr >> t8110::TTBR_ADDR_FIELD_SHIFT) << t8110::TTBR_ADDR_SHIFT;
    for level in 0..levels {
        let pte = tables.r64(table + 8 * table_index(levels, iova, level) as u64);
        if pte & PTE_VALID == 0 {
            return None;
        }
        table = DartGen::T8110.pte_format().paddr(pte);
    }
    Some(table | (iova & (DART_PAGE_SIZE - 1)))
}

#[test]
fn rid2sid_programming_iova_msi_guard_and_dart_hw_walk() {
    let mut rig = Rig::new(&[(0, Link::PreTrained), (1, Link::PreTrained)]);
    let (r0, r1) = (rig.root(0), rig.root(1));
    rig.ecam.add(rtl8127(r0));
    // The xHCI on bus 2 (requester id 0x0200), left in D3hot by the firmware.
    let xhci = rig.ecam.add(asm3142(r1));
    rig.ecam.set_cfg(xhci, 0x44, 3);
    // iBoot left a RID2SID entry behind on port 1.
    rig.port(1).set(port::rid2sid_reg(0), port::rid2sid_entry(0x0100, 1));
    let mut pcie = rig.probe();
    assert_eq!(rig.port(1).get(port::rid2sid_reg(0)), 0, "a stale RID2SID entry is cleared at probe");
    let ep = pcie.find_by_id(PCI_VENDOR_ASMEDIA, PCI_DEV_ASM3142).unwrap();
    assert_eq!(pcie.endpoints()[ep].rid, 0x0200);

    let dart_blk = t8110(&rig.w, 36);
    let tables = Mem::new(&rig.w, 0x8_0000_0000);
    let dart = Dart::new(dart_blk.clone(), tables.clone(), rig.w.clock(), DartGen::T8110).unwrap();
    assert_eq!(dart.levels(), 2, "a 36-bit DART walks two tables");
    let shared = SharedDart::new(dart);
    let phys = Mem::new(&rig.w, 0x9_0000_0000);
    let writes_before = rig.w.log.borrow().len();
    assert_eq!(pcie.attach_dma(ep, shared.clone(), phys.clone(), 0).err(), Some(HalError::InvalidArg), "stream 0 is never handed to an endpoint");
    assert_eq!(pcie.attach_dma(ep, shared.clone(), phys.clone(), 16).err(), Some(HalError::InvalidArg), "past the DART's stream count");
    assert!(rig.w.log.borrow()[writes_before..].iter().all(|e| !e.write), "a refused attach writes nothing");

    let t0 = rig.w.now.get();
    let mut dma = pcie.attach_dma(ep, shared.clone(), phys.clone(), 3).expect("attach");
    assert_eq!(rig.ecam.cfg(xhci, 0x44) & 3, 0, "the endpoint was woken to D0");
    assert_eq!(rig.w.now.get() - t0, PCI_PM_D3_DELAY_US * 1000, "after the D3hot recovery delay");
    assert_eq!(rig.port(1).get(port::rid2sid_reg(0)), 0x8003_0200, "RID2SID(0) = VALID | sid 3 << 16 | rid 0x0200");
    let rid2sid_at = rig.w.pos(|e| e.blk == 1 && e.write && e.off == port::rid2sid_reg(0) && e.val == 0x8003_0200).unwrap();
    let cmd_reg = ecam_off(2, 0, 0x04);
    let master_at = rig.w.pos(|e| e.blk == ECAM && e.write && e.off == cmd_reg && e.val & u32::from(PCI_CMD_BUS_MASTER) != 0).expect("bus mastering enabled");
    assert!(rid2sid_at < master_at, "RID2SID is programmed before the endpoint may master the bus");
    assert_eq!(rig.ecam.cfg(xhci, 0x04) & 0x6, 0x6, "memory decoding and bus mastering on");
    assert_eq!(dart_blk.get(DartGen::T8110.tcr(3)), t8110::TCR_TRANSLATE_ENABLE, "stream 3 translates");

    let buf = dma.alloc(4096, true).unwrap();
    let iova = buf.bus();
    assert_eq!((iova % DART_PAGE_SIZE, buf.len()), (0, 0x4000), "16 KiB-aligned IOVA, a whole page");
    assert!((IOVA_NULL_GUARD_END..MSI_GUARD_START).contains(&iova), "below 4 GiB, above the null guard: {iova:#x}");
    buf.w32(0x123c, 0x5eed_f00d);
    let pa = hw_walk(&dart_blk, &tables, 2, 3, iova + 0x123c).expect("the DART maps the IOVA");
    assert_eq!(pa, buf.phys() + 0x123c, "the hardware walk lands on the buffer's physical page");
    assert_eq!(phys.r32(pa), 0x5eed_f00d, "and the device sees what the CPU wrote");
    let high = dma.alloc(0x8000, false).unwrap();
    assert!(high.bus() >= MSI_GUARD_END, "a buffer without the 4 GiB limit goes above it");
    assert_eq!(hw_walk(&dart_blk, &tables, 2, 3, high.bus() + 0x4000), Some(high.phys() + 0x4000));

    let phys_page = (buf.phys() >> 14) as u32;
    dma.free(buf);
    let tlb_at = rig.w.log.borrow().iter().rposition(|e| e.blk == DART && e.write && e.off == t8110::TLB_CMD).unwrap();
    let freed_at = rig.w.pos(|e| e.blk == PHYS_FREE && e.val == phys_page).expect("the page went back");
    assert!(tlb_at < freed_at, "the DART TLB is invalidated before the page is freed");
    assert_eq!(hw_walk(&dart_blk, &tables, 2, 3, iova), None, "the IOVA no longer reaches memory");
    assert_eq!(dma.pool().free_ranges(), [(iova, DART_PAGE_SIZE)], "its IOVA is free for reuse");
    assert_eq!(dma.alloc(1, true).unwrap().bus(), iova, "and is reused first");
    assert_eq!(dma.take_fault(), None);

    // The guards: [0, 64 KiB) and the MSI doorbell page are never handed out.
    let mut pool = IovaPool::new(36);
    let (first, _) = pool.alloc(1, true).unwrap();
    assert_eq!(first, IOVA_NULL_GUARD_END, "the first IOVA is past the null guard");
    let (_, len) = pool.alloc((MSI_GUARD_START - first - 0xC000) as usize, true).unwrap();
    assert_eq!(first + 0x4000 + len as u64, MSI_GUARD_START - 0x8000);
    assert_eq!(pool.alloc(0xC000, true), Err(HalError::OutOfMemory), "a below-4G range never reaches into the MSI guard");
    assert_eq!(pool.alloc(0x8000, true), Ok((MSI_GUARD_START - 0x8000, 0x8000)), "but may end right at it");
    assert_eq!(pool.alloc(0x4000, false), Ok((MSI_GUARD_END, 0x4000)), "above 4 GiB starts past the guard");
    pool.free(first, 0x4000);
    pool.free(first + 0x8000, 0x4000);
    pool.free(first + 0x4000, 0x4000);
    pool.free(MSI_GUARD_START, 0x4000);
    pool.free(0, 0x4000);
    assert_eq!(pool.free_ranges(), [(first, 0xC000)], "adjacent frees coalesce; guard ranges are refused");
    pool.free(MSI_GUARD_END, 0x10000);
    assert_eq!(pool.alloc(0x10000, true), Err(HalError::OutOfMemory), "a freed range above 4 GiB never serves a below-4G request");
    assert_eq!(pool.alloc(0x10000, false), Ok((MSI_GUARD_END, 0x10000)), "but serves an unrestricted one");
    let mut narrow = IovaPool::new(32);
    assert!(narrow.alloc(0x4000, false).unwrap().0 < MSI_GUARD_START, "a 32-bit DART hands out low IOVAs only");

    pcie.detach_endpoint(ep);
    assert_eq!(rig.port(1).get(port::rid2sid_reg(0)), 0, "detach clears the RID2SID entry");
    assert_eq!(rig.ecam.cfg(xhci, 0x04) & u32::from(PCI_CMD_BUS_MASTER), 0, "and bus mastering");
    assert!(shared.va_bits() == 36 && shared.num_sids() == 16);
}

#[test]
fn msi_routing_programs_port_and_endpoint_cap() {
    let mut rig = Rig::new(&[(0, Link::PreTrained), (1, Link::Cold(1))]);
    let (r0, r1) = (rig.root(0), rig.root(1));
    let xhci = rig.ecam.add(asm3142(r0));
    // A function with only a 32-bit MSI capability.
    let plain = rig.ecam.add(Func::new(Some(r1), 0, 0x5f72 << 16 | 0x14e4, 0x0D_1100, 0).bar(0, 0x8000, true, false).caps(&[(0x48, u32::from(PCI_CAP_ID_MSI), 0)]));
    let mut pcie = rig.probe();
    for p in [0, 1] {
        let b = rig.port(p);
        assert_eq!((b.get(port::MSIADDR), b.get(port::MSIBASE), b.get(port::MSICFG)), (0xFFFF_F000, 0, 0x51), "port {p}: doorbell, base 0, 32 vectors enabled");
    }

    let msix = Blk::new(&rig.w, MSIX);
    msix.set(0x2000 + MSIX_ENTRY_VECTOR_CTRL, MSIX_ENTRY_CTRL_MASKED);
    let ep_x = pcie.find_by_id(PCI_VENDOR_ASMEDIA, PCI_DEV_ASM3142).unwrap();
    assert_eq!(pcie.enable_msi(ep_x, Some(&msix)), Ok((0, 0x2a0)), "vector 0, AIC interrupt msi_aic_base + 0");
    assert_eq!((msix.get(0x2000), msix.get(0x2004), msix.get(0x2008)), (0xFFFF_F000, 0, 0), "MSI-X entry 0: doorbell, vector 0");
    assert_eq!(msix.get(0x2000 + MSIX_ENTRY_VECTOR_CTRL) & MSIX_ENTRY_CTRL_MASKED, 0, "entry unmasked");
    let ctrl = rig.ecam.cfg(xhci, 0x70) >> 16;
    assert_eq!(ctrl & u32::from(MSIX_CTRL_ENABLE | MSIX_CTRL_FUNCTION_MASK), u32::from(MSIX_CTRL_ENABLE), "MSI-X enabled, function unmasked");
    assert_eq!(rig.ecam.cfg(xhci, 0x04) & u32::from(PCI_CMD_INTX_DISABLE), u32::from(PCI_CMD_INTX_DISABLE), "INTx off");

    let ep_m = pcie.find_by_id(0x14e4, 0x5f72).unwrap();
    assert_eq!(pcie.enable_msi(ep_m, None::<&Blk>), Ok((1, 0x2a1)), "the next vector");
    assert_eq!((rig.ecam.cfg(plain, 0x48) >> 16) & 0x71, u32::from(MSI_CTRL_ENABLE), "MSI enabled with one message");
    assert_eq!((rig.ecam.cfg(plain, 0x4C), rig.ecam.cfg(plain, 0x50) & 0xFFFF), (0xFFFF_F000, 1), "32-bit MSI: doorbell, then data = vector");
    assert_eq!(rig.ecam.cfg(plain, 0x04) & u32::from(PCI_CMD_INTX_DISABLE), u32::from(PCI_CMD_INTX_DISABLE));

    pcie.detach_endpoint(ep_x);
    assert_eq!((rig.ecam.cfg(xhci, 0x70) >> 16) & u32::from(MSIX_CTRL_ENABLE), 0, "detach switches MSI-X off");
    assert_eq!(pcie.enable_msi(ep_x, None::<&Blk>), Ok((0, 0x2a0)), "and frees the vector: the 64-bit MSI capability gets it again");
    assert_eq!((rig.ecam.cfg(xhci, 0x54), rig.ecam.cfg(xhci, 0x58), rig.ecam.cfg(xhci, 0x5C) & 0xFFFF), (0xFFFF_F000, 0, 0), "64-bit MSI: address low, high, data");

    // No MSI range: the ports get no MSI set-up and drivers poll.
    let mut polled = Rig::new(&[(0, Link::PreTrained)]);
    let r = polled.root(0);
    polled.ecam.add(asm3142(r));
    let mut pcie = polled.probe_with(PcieConfig { msi_count: 0, ..PcieConfig::default() }, &mac_mini_ranges()).unwrap();
    assert!(polled.w.of(0).iter().all(|e| !(e.write && e.off == port::MSICFG)), "msi_count 0: MSICFG untouched");
    assert_eq!(pcie.enable_msi(0, None::<&Blk>), Err(HalError::Unsupported));
    assert_eq!(polled.probe_with(PcieConfig { msi_count: 24, ..PcieConfig::default() }, &[]).err(), Some(HalError::InvalidArg), "vector counts are powers of two");
}

mod hw_fixes;
